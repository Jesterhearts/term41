use std::path::PathBuf;

use clip41::ClipboardKind;
use commands41::CommandEditor;
use commands41::CommandEditorCursorStyle;
use commands41::CommandLineView;
use commands41::EditorInput;
use commands41::EditorSettings;
use commands41::VimKey;
use terminal41::Terminal;
use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::InputState;
use super::TabId;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CommandEditorContext {
    pub(super) current_dir: Option<PathBuf>,
    pub(super) physical_dir: Option<PathBuf>,
    pub(super) shell_history_file: Option<terminal41::ShellHistoryFile>,
    pub(crate) bracketed_paste: bool,
    pub(crate) bash_multiline_replay: bool,
}

impl CommandEditorContext {
    pub(super) fn filesystem_dir(&self) -> Option<&std::path::Path> {
        self.physical_dir.as_deref().or(self.current_dir.as_deref())
    }

    pub(super) fn can_replay_multiline(
        &self,
        shell: Option<hooks41::Shell>,
    ) -> bool {
        shell == Some(hooks41::Shell::Bash) && self.bracketed_paste && self.bash_multiline_replay
    }
}

pub(crate) fn command_editor_view_context(terminal: &Terminal) -> Option<CommandEditorContext> {
    if terminal.on_alt_screen()
        || !matches!(
            terminal.metadata.shell_integration_phase,
            terminal41::ShellIntegrationPhase::Command | terminal41::ShellIntegrationPhase::Prompt
        )
    {
        return None;
    }
    let (current_dir, physical_dir) = match terminal.shell_prompt_directory() {
        Some((logical, physical)) => (Some(logical.to_owned()), Some(physical.to_owned())),
        None => (
            terminal
                .local_reported_directory()
                .map(std::path::Path::to_owned),
            None,
        ),
    };
    Some(CommandEditorContext {
        current_dir,
        physical_dir,
        shell_history_file: terminal.shell_prompt_history_file().cloned(),
        bracketed_paste: terminal.modes.bracketed_paste,
        bash_multiline_replay: terminal.bash_multiline_replay(),
    })
}

pub(crate) fn command_editor_view_for_input_tab(
    input_state: &InputState,
    tab_id: TabId,
) -> Option<&CommandLineView> {
    if !input_state.command_editor_config.enabled {
        return None;
    }
    input_state.command_editor_views.get(&tab_id)
}

pub(crate) fn command_editor_view_open_for_input_tab(
    input_state: &InputState,
    tab_id: Option<TabId>,
) -> bool {
    tab_id
        .and_then(|tab_id| command_editor_view_for_input_tab(input_state, tab_id))
        .is_some()
}

pub(crate) fn command_editor_input_context(terminal: &Terminal) -> Option<CommandEditorContext> {
    terminal
        .trusted_shell_prompt()
        .then(|| command_editor_view_context(terminal))
        .flatten()
}

pub(crate) fn command_editor_mouse_paste_kind(
    command_editor_open: bool,
    pressed: bool,
    button: MouseButton,
) -> Option<ClipboardKind> {
    if !command_editor_open || !pressed {
        return None;
    }
    match button {
        MouseButton::Right => Some(ClipboardKind::Clipboard),
        MouseButton::Middle => Some(ClipboardKind::Primary),
        _ => None,
    }
}

pub(super) fn editor_paste_input(text: String) -> EditorInput {
    let text = if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text
    };
    EditorInput::Paste(text)
}

pub(crate) fn dec_udk_selector(
    key: &Key,
    mods: ModifiersState,
) -> Option<u16> {
    if !mods.shift_key() {
        return None;
    }
    match key {
        Key::Named(named) => input_encoding41::function_key_tilde_code(*named),
        _ => None,
    }
}

pub(crate) fn command_editor_input(
    key: &Key,
    mods: ModifiersState,
    vim_mode: bool,
) -> Option<EditorInput> {
    if plain_control_character_key(key, mods, "m") {
        return Some(if vim_mode {
            EditorInput::Vim(VimKey::Enter)
        } else {
            EditorInput::Enter
        });
    }
    if vim_mode {
        return vim_command_editor_input(key, mods);
    }
    if mods.super_key() {
        return None;
    }
    if let Some(input) = modified_command_editor_input(key, mods) {
        return Some(input);
    }
    if mods.control_key() || mods.alt_key() {
        return None;
    }
    match key {
        Key::Character(text) => Some(EditorInput::Insert(text.to_string())),
        Key::Named(NamedKey::Space) => Some(EditorInput::Insert(" ".to_owned())),
        Key::Named(NamedKey::Enter) if mods.shift_key() => Some(EditorInput::Insert("\n".into())),
        Key::Named(NamedKey::Enter) if !mods.shift_key() => Some(EditorInput::Enter),
        Key::Named(NamedKey::Backspace) if !mods.shift_key() => Some(EditorInput::Backspace),
        Key::Named(NamedKey::Delete) if !mods.shift_key() => Some(EditorInput::Delete),
        Key::Named(NamedKey::ArrowLeft) if !mods.shift_key() => Some(EditorInput::MoveLeft),
        Key::Named(NamedKey::ArrowRight) if !mods.shift_key() => Some(EditorInput::MoveRight),
        Key::Named(NamedKey::Home) if !mods.shift_key() => Some(EditorInput::MoveHome),
        Key::Named(NamedKey::End) if !mods.shift_key() => Some(EditorInput::MoveEnd),
        Key::Named(NamedKey::ArrowUp) if !mods.shift_key() => Some(EditorInput::HistoryPrevious),
        Key::Named(NamedKey::ArrowDown) if !mods.shift_key() => Some(EditorInput::HistoryNext),
        Key::Named(NamedKey::Tab) if !mods.shift_key() => Some(EditorInput::Complete),
        Key::Named(NamedKey::Escape) if !mods.shift_key() => Some(EditorInput::Cancel),
        _ => None,
    }
}

fn vim_command_editor_input(
    key: &Key,
    mods: ModifiersState,
) -> Option<EditorInput> {
    if !mods.shift_key()
        && mods.control_key()
        && !mods.alt_key()
        && !mods.super_key()
        && matches!(key, Key::Character(text) if text.eq_ignore_ascii_case("r"))
    {
        return Some(EditorInput::Redo);
    }
    if plain_control_character_key(key, mods, "c") {
        return Some(EditorInput::Cancel);
    }
    if mods.super_key() || mods.control_key() || mods.alt_key() {
        return None;
    }
    let key = match key {
        Key::Character(text) if !mods.shift_key() || text.chars().count() == 1 => {
            VimKey::Text(text.to_string())
        }
        Key::Named(NamedKey::Space) => VimKey::Text(" ".to_owned()),
        Key::Named(NamedKey::Escape) => VimKey::Escape,
        Key::Named(NamedKey::Enter) if mods.shift_key() => VimKey::ShiftEnter,
        Key::Named(NamedKey::Enter) if !mods.shift_key() => VimKey::Enter,
        Key::Named(NamedKey::Backspace) if !mods.shift_key() => VimKey::Backspace,
        Key::Named(NamedKey::Delete) if !mods.shift_key() => VimKey::Delete,
        Key::Named(NamedKey::ArrowLeft) if !mods.shift_key() => VimKey::ArrowLeft,
        Key::Named(NamedKey::ArrowRight) if !mods.shift_key() => VimKey::ArrowRight,
        Key::Named(NamedKey::ArrowUp) if !mods.shift_key() => VimKey::ArrowUp,
        Key::Named(NamedKey::ArrowDown) if !mods.shift_key() => VimKey::ArrowDown,
        Key::Named(NamedKey::Home) if !mods.shift_key() => VimKey::Home,
        Key::Named(NamedKey::End) if !mods.shift_key() => VimKey::End,
        Key::Named(NamedKey::Tab) if !mods.shift_key() => VimKey::Tab,
        _ => return None,
    };
    Some(EditorInput::Vim(key))
}

fn modified_command_editor_input(
    key: &Key,
    mods: ModifiersState,
) -> Option<EditorInput> {
    if mods.control_key() && !mods.alt_key() && matches!(key, Key::Character(text) if text == "_") {
        return Some(EditorInput::Undo);
    }
    if mods.control_key()
        && mods.shift_key()
        && !mods.alt_key()
        && matches!(key, Key::Character(text) if text.eq_ignore_ascii_case("z"))
    {
        return Some(EditorInput::Redo);
    }
    if mods.shift_key() {
        return None;
    }
    match key {
        Key::Character(text) if mods.control_key() && !mods.alt_key() => {
            control_command_editor_input(text)
        }
        Key::Character(text) if mods.alt_key() && !mods.control_key() => {
            alt_command_editor_input(text)
        }
        Key::Named(NamedKey::ArrowLeft) if mods.control_key() && !mods.alt_key() => {
            Some(EditorInput::MoveWordLeft)
        }
        Key::Named(NamedKey::ArrowRight) if mods.control_key() && !mods.alt_key() => {
            Some(EditorInput::MoveWordRight)
        }
        Key::Named(NamedKey::Backspace) if mods.control_key() && !mods.alt_key() => {
            Some(EditorInput::DeleteWordLeft)
        }
        Key::Named(NamedKey::Delete) if mods.control_key() && !mods.alt_key() => {
            Some(EditorInput::DeleteWordRight)
        }
        Key::Named(NamedKey::ArrowLeft) if mods.alt_key() && !mods.control_key() => {
            Some(EditorInput::MoveWordLeft)
        }
        Key::Named(NamedKey::ArrowRight) if mods.alt_key() && !mods.control_key() => {
            Some(EditorInput::MoveWordRight)
        }
        Key::Named(NamedKey::Backspace) if mods.alt_key() && !mods.control_key() => {
            Some(EditorInput::DeleteWordLeft)
        }
        _ => None,
    }
}

fn control_command_editor_input(text: &str) -> Option<EditorInput> {
    match text {
        "a" | "A" => Some(EditorInput::MoveLineStart),
        "c" | "C" => Some(EditorInput::Cancel),
        "d" | "D" => Some(EditorInput::Delete),
        "e" | "E" => Some(EditorInput::MoveLineEnd),
        "k" | "K" => Some(EditorInput::KillToEnd),
        "u" | "U" => Some(EditorInput::KillToStart),
        "w" | "W" => Some(EditorInput::DeleteWordLeft),
        "y" | "Y" => Some(EditorInput::Yank),
        _ => None,
    }
}

pub(crate) fn ignored_command_editor_input_falls_through(
    input: &EditorInput,
    key: &Key,
    mods: ModifiersState,
    editor_was_empty: bool,
) -> bool {
    (*input == EditorInput::Cancel && plain_control_character_key(key, mods, "c"))
        || (editor_was_empty
            && *input == EditorInput::Delete
            && plain_control_character_key(key, mods, "d"))
}

pub(crate) fn plain_control_character_key(
    key: &Key,
    mods: ModifiersState,
    text: &str,
) -> bool {
    !mods.shift_key()
        && mods.control_key()
        && !mods.alt_key()
        && !mods.super_key()
        && matches!(key, Key::Character(actual) if actual.eq_ignore_ascii_case(text))
}

fn alt_command_editor_input(text: &str) -> Option<EditorInput> {
    match text {
        "b" | "B" => Some(EditorInput::MoveWordLeft),
        "f" | "F" => Some(EditorInput::MoveWordRight),
        "d" | "D" => Some(EditorInput::DeleteWordRight),
        _ => None,
    }
}

pub(crate) fn command_editor_view(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
    vim_mode: bool,
) -> Option<CommandLineView> {
    let mut view = editor.displayed_view(settings);
    if !vim_mode {
        view.cursor_style = CommandEditorCursorStyle::Beam;
    }
    Some(view)
}

pub(crate) fn dec_local_function_key_selector(
    key: &Key,
    mods: ModifiersState,
) -> Option<u16> {
    if mods.shift_key() || mods.control_key() || mods.alt_key() || mods.super_key() {
        return None;
    }
    match key {
        Key::Named(NamedKey::F1) => Some(1),
        Key::Named(NamedKey::F2) => Some(2),
        Key::Named(NamedKey::F3) => Some(3),
        Key::Named(NamedKey::F4) => Some(4),
        _ => None,
    }
}

#[cfg(test)]
mod command_editor_input_tests {
    use super::*;

    #[test]
    fn dec_udk_selectors_require_shift_and_exclude_f5() {
        for (named, selector) in [
            (NamedKey::F5, None),
            (NamedKey::F6, Some(17)),
            (NamedKey::F12, Some(24)),
            (NamedKey::F13, Some(25)),
            (NamedKey::F20, Some(34)),
            (NamedKey::F21, None),
        ] {
            let key = Key::Named(named);
            assert_eq!(dec_udk_selector(&key, ModifiersState::empty()), None);
            assert_eq!(dec_udk_selector(&key, ModifiersState::SHIFT), selector);
        }
    }

    #[test]
    fn command_editor_view_requires_enabled_editor_for_the_selected_tab() {
        let (host, _events) = crate::window_host::test_support::headless_host();
        let mut state = host.render.input_state.lock();
        let first_tab = TabId(7);
        let second_tab = TabId(8);
        let settings = EditorSettings::default();
        for (tab, command) in [(first_tab, "cargo test"), (second_tab, "cargo check")] {
            let mut editor = CommandEditor::new();
            commands41::apply_input(&mut editor, EditorInput::Insert(command.into()), &settings);
            let view = command_editor_view(&mut editor, &settings, false).unwrap();
            state.command_editor_views.insert(tab, view);
        }

        state.command_editor_config.enabled = false;
        assert!(command_editor_view_for_input_tab(&state, first_tab).is_none());
        assert!(!command_editor_view_open_for_input_tab(
            &state,
            Some(first_tab)
        ));

        state.command_editor_config.enabled = true;
        assert_eq!(
            command_editor_view_for_input_tab(&state, first_tab).map(|view| view.text.as_str()),
            Some("cargo test")
        );
        assert_eq!(
            command_editor_view_for_input_tab(&state, second_tab).map(|view| view.text.as_str()),
            Some("cargo check")
        );
        assert!(!command_editor_view_open_for_input_tab(&state, None));
        assert!(!command_editor_view_open_for_input_tab(
            &state,
            Some(TabId(9))
        ));
        assert!(command_editor_view_open_for_input_tab(
            &state,
            Some(second_tab)
        ));
    }

    #[test]
    fn command_editor_mouse_paste_takes_over_when_open() {
        assert_eq!(
            command_editor_mouse_paste_kind(true, true, MouseButton::Right),
            Some(ClipboardKind::Clipboard)
        );
        assert_eq!(
            command_editor_mouse_paste_kind(true, true, MouseButton::Middle),
            Some(ClipboardKind::Primary)
        );
        assert_eq!(
            command_editor_mouse_paste_kind(false, true, MouseButton::Right),
            None
        );
        assert_eq!(
            command_editor_mouse_paste_kind(true, false, MouseButton::Right),
            None
        );
    }

    #[test]
    fn control_keys_map_to_line_editor_inputs() {
        assert_eq!(
            command_editor_input(&Key::Character("a".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::MoveLineStart)
        );
        assert_eq!(
            command_editor_input(&Key::Character("c".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Cancel)
        );
        assert_eq!(
            command_editor_input(&Key::Character("d".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Delete)
        );
        assert_eq!(
            command_editor_input(&Key::Character("e".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::MoveLineEnd)
        );
        assert_eq!(
            command_editor_input(&Key::Character("k".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::KillToEnd)
        );
        assert_eq!(
            command_editor_input(&Key::Character("u".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::KillToStart)
        );
        assert_eq!(
            command_editor_input(&Key::Character("w".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::DeleteWordLeft)
        );
        assert_eq!(
            command_editor_input(&Key::Character("y".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Yank)
        );
        assert_eq!(
            command_editor_input(&Key::Character("r".into()), ModifiersState::CONTROL, false),
            None
        );
        assert_eq!(
            command_editor_input(&Key::Character("_".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Undo)
        );
        assert_eq!(
            command_editor_input(
                &Key::Character("z".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                false,
            ),
            Some(EditorInput::Redo)
        );
    }

    #[test]
    fn alt_keys_map_to_word_editor_inputs() {
        assert_eq!(
            command_editor_input(&Key::Character("b".into()), ModifiersState::ALT, false),
            Some(EditorInput::MoveWordLeft)
        );
        assert_eq!(
            command_editor_input(&Key::Character("f".into()), ModifiersState::ALT, false),
            Some(EditorInput::MoveWordRight)
        );
        assert_eq!(
            command_editor_input(&Key::Character("d".into()), ModifiersState::ALT, false),
            Some(EditorInput::DeleteWordRight)
        );
    }

    #[test]
    fn control_shift_keys_still_fall_through_to_keybindings() {
        assert_eq!(
            command_editor_input(
                &Key::Character("D".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                false,
            ),
            None
        );
    }

    #[test]
    fn shift_enter_inserts_newline() {
        assert_eq!(
            command_editor_input(&Key::Named(NamedKey::Enter), ModifiersState::SHIFT, false),
            Some(EditorInput::Insert("\n".into()))
        );
    }

    #[test]
    fn vim_mode_maps_plain_keys_to_vim_inputs() {
        assert_eq!(
            command_editor_input(&Key::Character("i".into()), ModifiersState::empty(), true),
            Some(EditorInput::Vim(VimKey::Text("i".into())))
        );
        assert_eq!(
            command_editor_input(&Key::Named(NamedKey::Escape), ModifiersState::empty(), true),
            Some(EditorInput::Vim(VimKey::Escape))
        );
        assert_eq!(
            command_editor_input(&Key::Named(NamedKey::Enter), ModifiersState::SHIFT, true),
            Some(EditorInput::Vim(VimKey::ShiftEnter))
        );
        assert_eq!(
            command_editor_input(&Key::Character("r".into()), ModifiersState::CONTROL, true),
            Some(EditorInput::Redo)
        );
        assert_eq!(
            command_editor_input(&Key::Character("c".into()), ModifiersState::CONTROL, true),
            Some(EditorInput::Cancel)
        );
    }

    #[test]
    fn vim_mode_preserves_control_shift_keybindings() {
        assert_eq!(
            command_editor_input(
                &Key::Character("V".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                true,
            ),
            None
        );
    }

    #[test]
    fn ignored_empty_editor_control_inputs_fall_through_to_pty() {
        assert!(ignored_command_editor_input_falls_through(
            &EditorInput::Cancel,
            &Key::Character("c".into()),
            ModifiersState::CONTROL,
            true,
        ));
        assert!(ignored_command_editor_input_falls_through(
            &EditorInput::Delete,
            &Key::Character("d".into()),
            ModifiersState::CONTROL,
            true,
        ));
        assert!(!ignored_command_editor_input_falls_through(
            &EditorInput::Delete,
            &Key::Character("d".into()),
            ModifiersState::CONTROL,
            false,
        ));
        assert!(!ignored_command_editor_input_falls_through(
            &EditorInput::Delete,
            &Key::Named(NamedKey::Delete),
            ModifiersState::empty(),
            true,
        ));
    }

    #[test]
    fn escape_in_empty_non_vim_editor_does_not_fall_through_to_pty() {
        let key = Key::Named(NamedKey::Escape);
        let mods = ModifiersState::empty();
        let input = command_editor_input(&key, mods, false).expect("editor input");
        let mut editor = CommandEditor::new();
        let editor_was_empty = editor.is_empty();
        assert!(matches!(
            commands41::apply_input(&mut editor, input.clone(), &EditorSettings::default()),
            commands41::EditOutcome::Ignored
        ));
        assert!(!ignored_command_editor_input_falls_through(
            &input,
            &key,
            mods,
            editor_was_empty,
        ));
    }

    #[test]
    fn plain_control_character_excludes_shift_alt_and_super() {
        let key = Key::Character("c".into());
        assert!(plain_control_character_key(
            &key,
            ModifiersState::CONTROL,
            "c"
        ));
        assert!(!plain_control_character_key(
            &key,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
            "c"
        ));
        assert!(!plain_control_character_key(
            &key,
            ModifiersState::CONTROL | ModifiersState::ALT,
            "c"
        ));
        assert!(!plain_control_character_key(
            &key,
            ModifiersState::CONTROL | ModifiersState::SUPER,
            "c"
        ));
    }

    #[test]
    fn non_vim_command_editor_view_forces_beam_cursor() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();

        assert_eq!(
            command_editor_view(&mut editor, &settings, false)
                .expect("view")
                .cursor_style,
            CommandEditorCursorStyle::Beam
        );
        assert_eq!(
            command_editor_view(&mut editor, &settings, true)
                .expect("view")
                .cursor_style,
            CommandEditorCursorStyle::Block
        );
    }

    #[test]
    fn command_editor_view_publishes_the_offer_consumed_by_right_arrow() {
        let mut editor = CommandEditor::new();
        let before = EditorSettings {
            command_words: vec!["cargo".to_owned()].into(),
            ..EditorSettings::default()
        };
        let after = EditorSettings {
            command_words: vec!["cart".to_owned()].into(),
            ..EditorSettings::default()
        };
        commands41::apply_input(&mut editor, EditorInput::Insert("car".to_owned()), &before);
        let view = command_editor_view(&mut editor, &before, false).unwrap();
        assert_eq!(view.completion.as_deref(), Some("go"));
        commands41::apply_input(&mut editor, EditorInput::MoveRight, &after);
        assert_eq!(editor.view(&after).text, "cargo");
    }
}

#[cfg(test)]
mod command_editor_context_tests {
    use terminal41::ShellIntegrationPhase;
    use terminal41::host;
    use terminal41::test_support::TestTerm;
    use terminal41::view;

    use super::*;

    #[test]
    fn command_editor_context_requires_command_phase() {
        let mut term = TestTerm::new_80x24();

        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);

        term.process(b"\x1b]133;B\x07");

        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );
        assert_eq!(command_editor_input_context(&term), None);
    }

    #[test]
    fn command_editor_context_hides_while_command_is_running() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]133;B\x07");
        term.process(b"\x1b]133;C\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Output
        );
        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);
    }

    #[test]
    fn command_editor_view_context_returns_after_command_phase_resumes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1000h");

        assert!(host::mouse_tracking_enabled(term.modes.mouse_tracking));
        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);

        term.process(b"\x1b[?1000l\x1b]133;C\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Output
        );
        assert_eq!(command_editor_view_context(&term), None);

        term.process(b"\x1b]133;B\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );
    }

    #[test]
    fn command_editor_view_context_keeps_prompt_editor_despite_prompt_keypad_modes() {
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07\x1b]133;B;term41=test-token\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );

        term.process(b"\x1b[?1h\x1b=");

        assert!(view::app_cursor_keys(term.active()));
        assert!(view::app_keypad(term.active()));
        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );
        assert_eq!(
            command_editor_input_context(&term),
            Some(CommandEditorContext::default())
        );
    }

    #[test]
    fn command_editor_contexts_are_disabled_on_alt_screen() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]133;B\x07");
        term.process(b"\x1b[?1049h");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert!(term.on_alt_screen());
        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);
    }
}
