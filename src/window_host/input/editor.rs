use commands41::CommandLineView;
use commands41::EditOutcome;
use commands41::EditorInput;
use commands41::EditorSettings;
use commands41::VimKey;
use commands41::apply_input;
use config41::CommandEditorConfig;
use smol_str::SmolStr;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::is_standalone_modifier;
use crate::window_host::InputEndpoint;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::command_editor_input;
use crate::window_host::command_editor_view;
use crate::window_host::command_runtime::command_editor_config;
use crate::window_host::command_runtime::prepare_command_editor_settings;
use crate::window_host::command_runtime::set_command_editor_view;
use crate::window_host::enqueue_persistent_command_history;
use crate::window_host::ignored_command_editor_input_falls_through;
use crate::window_host::keyboard::discard_unforwarded_input;
use crate::window_host::paste::DeferredEditorAction;
use crate::window_host::paste::LocalPasteDestination;
use crate::window_host::paste::pending_editor_actions;
use crate::window_host::plain_control_character_key;
use crate::window_host::selection::clear_terminal_selection_for_tab;
use crate::window_host::shell_editing;
use crate::window_host::shell_editing::ShellEditPolicy;
use crate::window_host::terminal_state::PasteTerminalState;

#[derive(Clone, Copy)]
pub(in crate::window_host) enum EditorInputOrigin {
    Keyboard,
    Ime,
    ReplayedKeyboard,
    ReplayedIme,
}

pub(in crate::window_host) fn editor_owns_input_for_mirror(
    target: &InputEndpoint,
    mirror: &terminal41::InputMirror,
    enabled: bool,
) -> bool {
    // An in-flight editor paste keeps later input in order even if editing was
    // disabled or the prompt stopped accepting edits before the reply arrived.
    target
        .pending_local_paste
        .as_ref()
        .is_some_and(|paste| paste.destination() == LocalPasteDestination::Editor)
        || (enabled
            && crate::window_host::command_editor::command_editor_input_allowed_for_mirror(mirror)
            && shell_editing::shell_editing_available_for_mirror(target, mirror))
}

impl EditorInputOrigin {
    pub(in crate::window_host) fn replayed(self) -> Self {
        match self {
            Self::Keyboard | Self::ReplayedKeyboard => Self::ReplayedKeyboard,
            Self::Ime | Self::ReplayedIme => Self::ReplayedIme,
        }
    }

    fn allows_native_key(self) -> bool {
        // Only a live keyboard event still has a press to forward.
        matches!(self, Self::Keyboard)
    }
}

fn resolve_editor_input(
    key: &Key,
    modifiers: ModifiersState,
    produced_text: Option<&str>,
    origin: EditorInputOrigin,
    vim_mode: bool,
    vim_insert_mode: bool,
) -> Option<EditorInput> {
    match (origin, key, produced_text) {
        (EditorInputOrigin::Ime | EditorInputOrigin::ReplayedIme, Key::Character(text), _) => {
            Some(EditorInput::Insert(text.to_string()))
        }
        (_, _, Some(text)) if !vim_mode => Some(EditorInput::Insert(text.to_string())),
        (_, _, Some(text)) if vim_insert_mode => {
            Some(EditorInput::Vim(VimKey::Text(text.to_string())))
        }
        _ => command_editor_input(key, modifiers, vim_mode),
    }
}

pub(in crate::window_host) fn handle_command_editor_input(
    host: &mut WindowHost,
    tab_id: ViewId,
    key: &Key,
    modifiers: ModifiersState,
    produced_text: Option<&SmolStr>,
    origin: EditorInputOrigin,
    expected: Option<PasteTerminalState>,
) -> Result<bool, &'static str> {
    let config = command_editor_config(&host.render);
    handle_command_editor_input_with_config(
        host,
        tab_id,
        &config,
        key,
        modifiers,
        produced_text,
        origin,
        expected,
    )
}

pub(in crate::window_host) fn handle_command_editor_input_with_config(
    host: &mut WindowHost,
    tab_id: ViewId,
    config: &CommandEditorConfig,
    key: &Key,
    modifiers: ModifiersState,
    produced_text: Option<&SmolStr>,
    origin: EditorInputOrigin,
    expected: Option<PasteTerminalState>,
) -> Result<bool, &'static str> {
    if let Some((request, key)) = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .and_then(shell_editing::confirm_shell_submission)
    {
        enqueue_persistent_command_history(host, request, key);
    }
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return Ok(false);
    };
    let event = EditorKey {
        key,
        modifiers,
        produced_text,
        origin,
        expected,
    };
    let control_c = plain_control_character_key(key, modifiers, "c");
    if control_c && editor_has_copy_selection(target) {
        return Ok(false);
    }
    if defer_editor_key(target, &event) {
        return Ok(true);
    }
    if !config.enabled {
        return Ok(false);
    }
    let Some(input) = resolve_editor_input(
        key,
        modifiers,
        produced_text.map(SmolStr::as_str),
        origin,
        config.vim_mode,
        target.shell_editor.editor.is_vim_insert_mode(),
    ) else {
        return Ok(false);
    };
    let (context, prompt) = if let Some(expected) = expected {
        let Some((state, context)) = shell_editing::prepare_editor_paste(target, Some(expected))?
        else {
            return Ok(false);
        };
        (Some(context), state.prompt())
    } else {
        let snapshot =
            shell_editing::prompt_editor_snapshot(target, shell_editing::PromptEditorAccess::Input);
        (snapshot.context, snapshot.prompt)
    };
    if !shell_editing::shell_editing_active(target) {
        return if matches!(input, EditorInput::Cancel) && !control_c {
            shell_editing::cancel_fish_abbreviation_handoff(target)
        } else {
            Ok(false)
        };
    }
    let history_arrow = matches!(
        input,
        EditorInput::HistoryPrevious
            | EditorInput::HistoryNext
            | EditorInput::Vim(VimKey::ArrowUp | VimKey::ArrowDown)
    );
    let multiline_arrow = history_arrow && shell_editing::has_multiline_draft(target);
    let Some(context) = context else {
        return if multiline_arrow {
            Err("The shell prompt is not ready for Up/Down movement")
        } else {
            Ok(false)
        };
    };
    let retry_path_completion = matches!(key, Key::Named(NamedKey::Tab));
    let Some(settings) =
        prepare_command_editor_settings(host, tab_id, config, context, retry_path_completion)
    else {
        return Ok(false);
    };
    let edit = EditorEdit {
        input,
        prompt,
        control_c,
        history_arrow,
    };
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return Ok(false);
    };
    let (view, write_error) = match apply_editor_key(
        target,
        (&mut host.keyboard, &mut host.mouse),
        tab_id,
        &event,
        &edit,
        config,
        &settings,
    ) {
        AppliedEditorKey::Continue { view, write_error } => (view, write_error),
        AppliedEditorKey::Handled => return Ok(true),
        AppliedEditorKey::Forward => return Ok(false),
    };
    clear_terminal_selection_for_tab(host, tab_id);
    let allow_handoff = shell_handoff_allowed(origin, key, modifiers, multiline_arrow);
    let policy = editor_shell_policy(&edit.input, control_c, history_arrow, allow_handoff);
    let has_edit = view.is_some();
    if !set_command_editor_view(host, tab_id, view, Some(&settings), policy, expected)?
        && has_edit
        && allow_handoff
    {
        return Ok(false);
    }
    write_error.map_or(Ok(true), Err)
}

struct EditorKey<'a> {
    key: &'a Key,
    modifiers: ModifiersState,
    produced_text: Option<&'a SmolStr>,
    origin: EditorInputOrigin,
    expected: Option<PasteTerminalState>,
}

struct EditorEdit {
    input: EditorInput,
    prompt: Option<u64>,
    control_c: bool,
    history_arrow: bool,
}

enum AppliedEditorKey {
    Continue {
        view: Option<CommandLineView>,
        write_error: Option<&'static str>,
    },
    Handled,
    Forward,
}

fn editor_has_copy_selection(target: &InputEndpoint) -> bool {
    target.input_mirror().has_selection
        || target
            .route
            .captured_selection()
            .as_ref()
            .is_some_and(|selection| selection.text().is_some())
}

fn defer_editor_key(
    target: &mut InputEndpoint,
    event: &EditorKey<'_>,
) -> bool {
    // Even a key the editor does not recognize could submit to the shell.
    if is_standalone_modifier(event.key) {
        return false;
    }
    let Some(actions) = pending_editor_actions(target) else {
        return false;
    };
    actions.push(DeferredEditorAction::Key {
        key: event.key.clone(),
        produced_text: event.produced_text.cloned(),
        modifiers: event.modifiers,
        origin: event.origin,
    });
    true
}

fn apply_editor_key(
    target: &mut InputEndpoint,
    devices: (
        &mut super::KeyboardRuntime,
        &mut crate::window_host::state::MouseRuntime,
    ),
    tab_id: ViewId,
    event: &EditorKey<'_>,
    edit: &EditorEdit,
    config: &CommandEditorConfig,
    settings: &EditorSettings,
) -> AppliedEditorKey {
    let editor_was_empty = target.shell_editor.editor.is_empty();
    let outcome = if matches!(
        edit.input,
        EditorInput::Enter | EditorInput::Vim(VimKey::Enter)
    ) {
        EditOutcome::Submitted(target.shell_editor.editor.take_submission())
    } else {
        apply_input(
            &mut target.shell_editor.editor,
            edit.input.clone(),
            settings,
        )
    };
    let write = match outcome {
        EditOutcome::Submitted(command) => Some(shell_editing::submit_shell_input(
            target,
            edit.prompt,
            command,
            config,
            event.expected,
        )),
        EditOutcome::Canceled if edit.control_c => {
            let result = shell_editing::interrupt_shell_editor(target, edit.prompt, event.expected);
            discard_unforwarded_input(devices, tab_id);
            if result.is_ok() {
                target.terminal_thread.notify();
            }
            Some(result)
        }
        EditOutcome::NoCompletion => return AppliedEditorKey::Forward,
        EditOutcome::Ignored => {
            if edit.control_c
                && editor_was_empty
                && shell_editing::owns_empty_fish_prompt(target, edit.prompt)
                && !target.writer.has_pending_paste()
            {
                return AppliedEditorKey::Handled;
            }
            if editor_input_falls_through(target, event, edit, editor_was_empty) {
                return AppliedEditorKey::Forward;
            }
            None
        }
        EditOutcome::Updated | EditOutcome::CompletionPending | EditOutcome::Canceled => None,
    };
    if matches!(write, Some(Ok(()))) {
        return AppliedEditorKey::Continue {
            view: None,
            write_error: None,
        };
    }
    let write_error = write.and_then(Result::err);
    if write_error.is_some() {
        shell_editing::restore_shell_editor(target);
    }
    AppliedEditorKey::Continue {
        view: Some(command_editor_view(
            &mut target.shell_editor.editor,
            settings,
            config.vim_mode,
        )),
        write_error,
    }
}

fn editor_input_falls_through(
    target: &InputEndpoint,
    event: &EditorKey<'_>,
    edit: &EditorEdit,
    editor_was_empty: bool,
) -> bool {
    ignored_command_editor_input_falls_through(
        &edit.input,
        event.key,
        event.modifiers,
        editor_was_empty,
    ) || (event.origin.allows_native_key()
        && editor_was_empty
        && edit.history_arrow
        && event.modifiers.is_empty()
        && matches!(event.key, Key::Named(NamedKey::ArrowUp))
        && (target.shell_editor.shell == Some(hooks41::Shell::PowerShell)
            || target.input_mirror().prompt.shell_prompt_history_file()
                == Some(&terminal41::ShellHistoryFile::Disabled)))
}

fn editor_shell_policy(
    input: &EditorInput,
    control_c: bool,
    history_arrow: bool,
    allow_handoff: bool,
) -> ShellEditPolicy {
    match input {
        EditorInput::Vim(VimKey::Escape) => ShellEditPolicy::KeepVimMode,
        EditorInput::Cancel if !control_c => ShellEditPolicy::ClearDraft,
        _ if history_arrow => ShellEditPolicy::HistoryArrow { allow_handoff },
        _ if allow_handoff => ShellEditPolicy::Handoff,
        _ => ShellEditPolicy::Local,
    }
}

fn shell_handoff_allowed(
    origin: EditorInputOrigin,
    key: &Key,
    modifiers: ModifiersState,
    multiline_arrow: bool,
) -> bool {
    if multiline_arrow || !origin.allows_native_key() {
        return false;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn rejected_editor_interrupt_restores_the_draft() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use crate::window_host::paste::insert_command_editor_text;
        use crate::window_host::test_support::headless_host;
        use crate::window_host::test_support::read_pty_until;
        use crate::window_host::test_support::ready_echo_pty;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        let timeout = Duration::from_secs(5);
        assert_eq!(
            insert_command_editor_text(&mut host, tab, "draft".into()),
            Ok(crate::window_host::paste::EditorPasteOutcome::Applied)
        );
        assert_eq!(read_pty_until(&mut reader, b"draft", timeout), b"draft");
        host.input.endpoints[&tab].writer.shutdown();
        assert_eq!(
            handle_command_editor_input(
                &mut host,
                tab,
                &Key::Character("c".into()),
                ModifiersState::CONTROL,
                None,
                EditorInputOrigin::Keyboard,
                None,
            ),
            Err("Could not cancel: terminal input is full or closed")
        );
        assert!(shell_editing::shell_editing_active(
            &host.input.endpoints[&tab]
        ));
        let settings = commands41::EditorSettings::default();
        assert_eq!(
            host.input.endpoints[&tab]
                .shell_editor
                .editor
                .view(&settings)
                .text,
            "draft"
        );
    }

    #[test]
    fn replay_preserves_the_difference_between_keyboard_and_ime_text_in_vim() {
        let key = Key::Character("x".into());
        let modifiers = ModifiersState::empty();
        let keyboard = EditorInputOrigin::Keyboard;
        for origin in [keyboard, keyboard.replayed()] {
            assert_eq!(
                resolve_editor_input(&key, modifiers, Some("xy"), origin, true, false),
                Some(EditorInput::Vim(VimKey::Text("x".into())))
            );
            assert_eq!(
                resolve_editor_input(&key, modifiers, Some("xy"), origin, true, true),
                Some(EditorInput::Vim(VimKey::Text("xy".into())))
            );
            assert_eq!(
                resolve_editor_input(&key, modifiers, Some("xy"), origin, false, false),
                Some(EditorInput::Insert("xy".into()))
            );
        }
        let ime = EditorInputOrigin::Ime;
        for origin in [ime, ime.replayed()] {
            assert_eq!(
                resolve_editor_input(&key, modifiers, None, origin, true, false),
                Some(EditorInput::Insert("x".into()))
            );
        }
    }

    #[test]
    fn shell_handoff_requires_a_live_keyboard_key_the_shell_can_interpret() {
        let keyboard = EditorInputOrigin::Keyboard;
        let ime = EditorInputOrigin::Ime;
        let up = Key::Named(NamedKey::ArrowUp);
        let modifiers = ModifiersState::empty();
        assert!(shell_handoff_allowed(keyboard, &up, modifiers, false));
        assert!(!shell_handoff_allowed(keyboard, &up, modifiers, true));
        for origin in [keyboard.replayed(), ime, ime.replayed()] {
            assert!(!shell_handoff_allowed(origin, &up, modifiers, false));
        }
        assert!(!shell_handoff_allowed(
            keyboard,
            &Key::Character("x".into()),
            modifiers,
            false
        ));
    }
}
