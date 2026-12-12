use super::*;

#[test]
fn insertion_before_a_combining_mark_leaves_the_cursor_after_the_grapheme() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    for input in [
        EditorInput::Insert("\u{301}".into()),
        EditorInput::MoveHome,
        EditorInput::Insert("e".into()),
    ] {
        apply_input(&mut editor, input, &settings);
    }
    assert_eq!(editor.buffer, "e\u{301}");
    assert_eq!(editor.cursor, editor.buffer.len());
    apply_input(&mut editor, EditorInput::Backspace, &settings);
    assert!(editor.buffer.is_empty());
    apply_input(&mut editor, EditorInput::Undo, &settings);
    assert_eq!(editor.buffer, "e\u{301}");
    assert_eq!(editor.cursor, editor.buffer.len());
}

#[test]
fn imported_history_completes_commands_but_not_arguments() {
    let settings = EditorSettings {
        history_entries: vec![HistoryEntry::external("cargo test")],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("echo car".into()),
        &settings,
    );
    assert_eq!(editor.displayed_view(&settings).completion, None);
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.buffer, "echo car");
    editor.clear();
    apply_input(&mut editor, EditorInput::Insert("car".into()), &settings);
    assert_eq!(
        editor.displayed_view(&settings).completion.as_deref(),
        Some("go test")
    );
}

fn settings(words: &[&str]) -> EditorSettings {
    EditorSettings {
        completion_words: words.iter().map(|word| (*word).to_owned()).collect(),
        command_words: Default::default(),
        command_paths: Default::default(),
        command_completions: Vec::new(),
        history_entries: Vec::new(),
        current_dir: None,
        home_dir: None,
        max_history: 20,
        allow_multiline_history: true,
        escape_character: '\\',
        path_completion_syntax: PathCompletionSyntax::default(),
        path_completion: PathCompletionSource::Inline,
    }
}

fn command_settings(words: &[&str]) -> EditorSettings {
    EditorSettings {
        completion_words: Vec::new(),
        command_words: words.iter().map(|word| (*word).to_owned()).collect(),
        command_paths: Default::default(),
        command_completions: Vec::new(),
        history_entries: Vec::new(),
        current_dir: None,
        home_dir: None,
        max_history: 20,
        allow_multiline_history: true,
        escape_character: '\\',
        path_completion_syntax: PathCompletionSyntax::default(),
        path_completion: PathCompletionSource::Inline,
    }
}

#[test]
fn a_configured_executable_completes_to_its_quoted_path() {
    let mut settings = command_settings(&["outside"]);
    settings.command_paths =
        std::sync::Arc::new([("outside".into(), "/opt/tools and utilities/outside".into())].into());
    let mut editor = CommandEditor::new();
    apply_input(&mut editor, EditorInput::Insert("out".into()), &settings);
    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.buffer, "\\/opt\\/tools\\ and\\ utilities\\/outside");
}

#[test]
fn an_exact_command_completes_only_if_the_insertion_changes() {
    let mut settings = command_settings(&["x", "plain"]);
    settings.command_paths = std::sync::Arc::new([("x".into(), "/tools/x".into())].into());
    for (input, expected) in [("x", "\\/tools\\/x"), ("plain", "plain")] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(input.into()), &settings);
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.buffer, expected);
    }
}

#[test]
fn history_navigation_skips_multiline_commands_when_paste_is_off() {
    let settings = EditorSettings {
        history_entries: ["old command", "two\nlines", "contains\ta tab"]
            .map(HistoryEntry::external)
            .into(),
        allow_multiline_history: false,
        ..Default::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(&mut editor, EditorInput::Insert("draft".into()), &settings);
    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
    assert_eq!(editor.buffer, "old command");
    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    assert_eq!(editor.buffer, "draft");
}

#[test]
fn metadata_for_a_configured_executable_keeps_the_path_and_subcommands() {
    let mut settings = command_settings(&["cargo"]);
    settings.command_paths = std::sync::Arc::new([("cargo".into(), "/tools/cargo".into())].into());
    settings.command_completions = vec![CommandCompletion {
        command: "cargo".into(),
        subcommands: vec![SubcommandCompletion {
            name: "build".into(),
            arguments: vec![],
        }],
    }];
    for (syntax, path) in [
        (crate::PathCompletionSyntax::default(), "\\/tools\\/cargo"),
        (crate::PathCompletionSyntax::Nushell, "^\"/tools/cargo\""),
    ] {
        settings.path_completion_syntax = syntax;
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("car".into()), &settings);
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.buffer, path);
        apply_input(&mut editor, EditorInput::Insert(" bu".into()), &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("ild"));
    }
}

#[test]
fn history_completion_filters_unpasteable_entries_before_ranking() {
    let mut settings = EditorSettings {
        history_entries: ["echo safe", "echo unsafe\nnext line"]
            .map(HistoryEntry::external)
            .into(),
        allow_multiline_history: false,
        ..Default::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(&mut editor, EditorInput::Insert("echo ".into()), &settings);
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("safe"));
    settings.allow_multiline_history = true;
    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("unsafe\nnext line")
    );
    let _ = editor.displayed_view(&settings);
    settings.allow_multiline_history = false;
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "echo safe");

    editor.clear();
    settings.allow_multiline_history = true;
    apply_input(&mut editor, EditorInput::Insert("echo ".into()), &settings);
    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("unsafe\nnext line")
    );
    settings.allow_multiline_history = false;
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("safe"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "echo safe");
}

#[test]
fn powershell_executable_completion_escapes_smart_single_quotes() {
    let mut settings = command_settings(&["tool"]);
    settings.escape_character = '`';
    settings.command_paths =
        std::sync::Arc::new([("tool".into(), "/O\u{2019}Brien/tool".into())].into());
    let mut editor = CommandEditor::new();
    apply_input(&mut editor, EditorInput::Insert("too".into()), &settings);
    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.buffer, "& '/O\u{2019}\u{2019}Brien/tool'");
}

fn path_settings(current_dir: PathBuf) -> EditorSettings {
    EditorSettings {
        completion_words: Vec::new(),
        command_words: Default::default(),
        command_paths: Default::default(),
        command_completions: Vec::new(),
        history_entries: Vec::new(),
        current_dir: Some(current_dir),
        home_dir: None,
        max_history: 20,
        allow_multiline_history: true,
        escape_character: '\\',
        path_completion_syntax: PathCompletionSyntax::default(),
        path_completion: PathCompletionSource::Inline,
    }
}

fn powershell_path_settings(current_dir: PathBuf) -> EditorSettings {
    EditorSettings {
        escape_character: '`',
        ..path_settings(current_dir)
    }
}

#[test]
fn tilde_completion_uses_the_supplied_home() {
    let root = unique_test_dir("session-home");
    for (name, completion) in [("first", "sample"), ("second", "subject")] {
        let home = root.join(name);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(completion), []).unwrap();
        let settings = EditorSettings {
            home_dir: Some(home),
            ..powershell_path_settings(root.clone())
        };
        for word in ["cat ~/s", "cat ~//s"]
            .into_iter()
            .chain(cfg!(windows).then_some("cat ~\\s"))
        {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(word.into()), &settings);
            assert_eq!(
                editor.view(&settings).completion.as_deref(),
                completion.get(1..)
            );
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn undo_a_small_edit_after_a_paste_larger_than_the_undo_budget() {
    let settings = EditorSettings::default();
    let mut editor = CommandEditor::new();
    let pasted = "x".repeat(4 * 1024 * 1024 + 1);
    apply_input(&mut editor, EditorInput::Insert("draft".into()), &settings);
    apply_input(&mut editor, EditorInput::Insert(pasted.clone()), &settings);
    apply_input(&mut editor, EditorInput::Insert("é".into()), &settings);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.buffer.strip_prefix("draft"), Some(pasted.as_str()));
    assert_eq!(
        apply_input(&mut editor, EditorInput::Redo, &settings),
        EditOutcome::Updated
    );
    assert!(editor.buffer.ends_with('é'));
    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Updated
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.buffer, "draft");
}

#[test]
fn background_path_scan_keeps_the_best_candidates_when_full() {
    let dir = unique_test_dir("bounded-path-results");
    std::fs::create_dir_all(dir.join("a-dir")).unwrap();
    for index in (0..300).rev() {
        std::fs::write(dir.join(format!("a-{index:03}")), []).unwrap();
    }
    let mut editor = CommandEditor::new();
    let mut settings = path_settings(dir.clone());
    settings.path_completion = PathCompletionSource::Background(None);
    apply_input(
        &mut editor,
        EditorInput::Insert("cat ./a-".into()),
        &settings,
    );
    let scan = editor.path_completion_request(&settings).unwrap().scan();
    settings.path_completion = PathCompletionSource::Background(Some(scan.into()));
    assert_eq!(
        editor.view(&settings).candidates,
        ["./a-dir/", "./a-000", "./a-001", "./a-002", "./a-003"],
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inserts_and_submits_command() {
    let mut editor = CommandEditor::new();
    let outcome = apply_input(
        &mut editor,
        EditorInput::Insert("cargo test".to_owned()),
        &EditorSettings::default(),
    );
    assert_eq!(outcome, EditOutcome::Updated);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Enter, &EditorSettings::default()),
        EditOutcome::Submitted("cargo test".to_owned())
    );
    assert!(editor.is_empty());
}

#[test]
fn submit_preserves_the_shell_buffer() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo\n test\n\n--workspace  ".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::Enter, &settings),
        EditOutcome::Submitted("cargo\n test\n\n--workspace  ".to_owned())
    );
}

#[test]
fn submit_keeps_existing_line_continuations() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo \\\ntest \\\n--workspace".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::Enter, &settings),
        EditOutcome::Submitted("cargo \\\ntest \\\n--workspace".to_owned())
    );
}

#[test]
fn leading_space_submission_is_not_recalled_in_either_editor_mode() {
    let settings = EditorSettings::default();
    for enter in [EditorInput::Enter, EditorInput::Vim(VimKey::Enter)] {
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert(" secret".to_owned()),
            &settings,
        );
        assert_eq!(
            apply_input(&mut editor, enter, &settings),
            EditOutcome::Submitted(" secret".to_owned())
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Ignored
        );
    }
}

#[test]
fn submit_keeps_existing_configured_line_continuations() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        escape_character: '`',
        ..EditorSettings::default()
    };
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo `\ntest".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::Enter, &settings),
        EditOutcome::Submitted("cargo `\ntest".to_owned())
    );
}

#[test]
fn selection_replaces_on_insert_and_copies_text() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo test".to_owned()),
        &settings,
    );

    assert_eq!(select_range(&mut editor, 6, 10), EditOutcome::Updated);
    assert_eq!(selected_text(&editor).as_deref(), Some("test"));
    assert_eq!(
        editor.view(&settings).selection,
        Some(EditorSelection {
            anchor: 6,
            head: 10
        })
    );

    assert_eq!(
        apply_input(
            &mut editor,
            EditorInput::Insert("clippy".to_owned()),
            &settings,
        ),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo clippy");
    assert_eq!(editor.view(&settings).selection, None);
}

#[test]
fn selected_text_handles_reverse_selection() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one two three".to_owned()),
        &settings,
    );

    assert_eq!(select_range(&mut editor, 13, 4), EditOutcome::Updated);
    assert_eq!(selected_text(&editor).as_deref(), Some("two three"));
}

#[test]
fn delete_removes_selected_range() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo test".to_owned()),
        &settings,
    );
    select_range(&mut editor, 5, 10);

    assert_eq!(
        apply_input(&mut editor, EditorInput::Backspace, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "cargo");
    assert_eq!(view.cursor, 5);
    assert_eq!(view.selection, None);
}

#[test]
fn undo_and_redo_restore_recent_text_edits() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo".to_owned()),
        &settings,
    );
    apply_input(
        &mut editor,
        EditorInput::Insert(" test".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "cargo");
    assert_eq!(view.cursor, "cargo".len());

    assert_eq!(
        apply_input(&mut editor, EditorInput::Redo, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "cargo test");
    assert_eq!(view.cursor, "cargo test".len());
}

#[test]
fn undo_restores_selection_replacement_and_new_edit_clears_redo() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo test".to_owned()),
        &settings,
    );
    select_range(&mut editor, "cargo ".len(), "cargo test".len());
    apply_input(
        &mut editor,
        EditorInput::Insert("clippy".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "cargo test");
    assert_eq!(
        view.selection,
        Some(EditorSelection {
            anchor: "cargo ".len(),
            head: "cargo test".len()
        })
    );

    apply_input(
        &mut editor,
        EditorInput::Insert("check".to_owned()),
        &settings,
    );
    assert_eq!(editor.view(&settings).text, "cargo check");
    assert_eq!(
        apply_input(&mut editor, EditorInput::Redo, &settings),
        EditOutcome::Ignored
    );
}

#[test]
fn undo_keeps_a_bounded_number_of_steps() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();

    for _ in 0..131 {
        apply_input(&mut editor, EditorInput::Insert("xx".to_owned()), &settings);
    }

    for _ in 0..128 {
        assert_eq!(
            apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
    }
    assert_eq!(editor.view(&settings).text, "xxxxxx");
    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Ignored
    );
}

fn vim_text(
    editor: &mut CommandEditor,
    text: &str,
) -> EditOutcome {
    apply_input(
        editor,
        EditorInput::Vim(VimKey::Text(text.to_owned())),
        &EditorSettings::default(),
    )
}

fn vim_escape(editor: &mut CommandEditor) -> EditOutcome {
    apply_input(
        editor,
        EditorInput::Vim(VimKey::Escape),
        &EditorSettings::default(),
    )
}

#[test]
fn vim_i_a_and_escape_switch_between_normal_and_insert() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();

    assert_eq!(
        editor.view(&settings).cursor_style,
        CommandEditorCursorStyle::Block
    );
    assert_eq!(vim_text(&mut editor, "i"), EditOutcome::Updated);
    assert_eq!(
        editor.view(&settings).cursor_style,
        CommandEditorCursorStyle::Beam
    );
    assert_eq!(vim_text(&mut editor, "abc"), EditOutcome::Updated);
    assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
    assert_eq!(
        editor.view(&settings).cursor_style,
        CommandEditorCursorStyle::Block
    );
    assert_eq!(editor.view(&settings).cursor, "ab".len());

    assert_eq!(vim_text(&mut editor, "a"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "abcd");
}

#[test]
fn vim_insert_escape_steps_left_within_the_current_line() {
    let settings = EditorSettings::default();
    for (before_cursor, enter_insert, inserted, expected_before_cursor) in [
        ("one\n", "i", "", "one\n"),
        ("one\nt", "i", "", "one\n"),
        ("one\nt", "i", "e\u{301}", "one\nt"),
        ("one\nt", "a", "", "one\nt"),
        ("one\nt", "A", "", "one\ntw"),
        ("one\ntwo\n", "i", "", "one\ntwo\n"),
    ] {
        let mut editor = CommandEditor::new();
        let text = "one\ntwo\n\nthree";
        apply_input(&mut editor, EditorInput::Insert(text.to_owned()), &settings);
        set_cursor(&mut editor, before_cursor.len());

        assert_eq!(vim_text(&mut editor, enter_insert), EditOutcome::Updated);
        assert!(editor.is_vim_insert_mode());
        if !inserted.is_empty() {
            assert_eq!(vim_text(&mut editor, inserted), EditOutcome::Updated);
        }
        let text_before_escape = editor.view(&settings).text;

        assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
        assert!(!editor.is_vim_insert_mode());
        let view = editor.view(&settings);
        assert_eq!(view.text, text_before_escape);
        assert_eq!(
            view.cursor,
            expected_before_cursor.len(),
            "{before_cursor:?} {enter_insert} {inserted:?}"
        );
        assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, expected_before_cursor.len());
    }
}

#[test]
fn vim_a_appends_at_line_end_and_enters_insert() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\ntwo".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, 1);

    assert_eq!(vim_text(&mut editor, "A"), EditOutcome::Updated);
    let view = editor.view(&settings);
    assert_eq!(view.cursor, "one".len());
    assert_eq!(view.cursor_style, CommandEditorCursorStyle::Beam);
    assert_eq!(vim_text(&mut editor, "!"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one!\ntwo");
}

#[test]
fn vim_o_and_o_open_lines_and_enter_insert() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\ntwo".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, 1);

    assert_eq!(vim_text(&mut editor, "o"), EditOutcome::Updated);
    let view = editor.view(&settings);
    assert_eq!(view.text, "one\n\ntwo");
    assert_eq!(view.cursor, "one\n".len());
    assert_eq!(view.cursor_style, CommandEditorCursorStyle::Beam);
    assert_eq!(vim_text(&mut editor, "middle"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one\nmiddle\ntwo");

    assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
    set_cursor(&mut editor, "one\nmiddle".len());
    assert_eq!(vim_text(&mut editor, "O"), EditOutcome::Updated);
    let view = editor.view(&settings);
    assert_eq!(view.text, "one\n\nmiddle\ntwo");
    assert_eq!(view.cursor, "one\n".len());
    assert_eq!(view.cursor_style, CommandEditorCursorStyle::Beam);
    assert_eq!(vim_text(&mut editor, "above"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one\nabove\nmiddle\ntwo");
}

#[test]
fn vim_hjkl_move_around_multiline_text() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\ntwo\nthree".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "one\ntwo".len());

    assert_eq!(vim_text(&mut editor, "h"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\ntw".len());
    assert_eq!(vim_text(&mut editor, "j"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\ntwo\nth".len());
    assert_eq!(vim_text(&mut editor, "k"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\ntw".len());
    assert_eq!(vim_text(&mut editor, "l"), EditOutcome::Ignored);
    assert_eq!(editor.view(&settings).cursor, "one\ntw".len());
}

#[test]
fn vim_word_motions_distinguish_punctuation_and_whitespace_words() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("foo.bar baz".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, 0);

    assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo".len());
    assert_eq!(vim_text(&mut editor, "e"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo.ba".len());
    assert_eq!(vim_text(&mut editor, "W"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo.bar ".len());
    set_cursor(&mut editor, 0);
    assert_eq!(vim_text(&mut editor, "E"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo.ba".len());

    set_cursor(&mut editor, "foo.bar baz".len());
    assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo.bar ".len());
    assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo.".len());
    assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo".len());

    set_cursor(&mut editor, "foo.bar baz".len());
    assert_eq!(vim_text(&mut editor, "B"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "foo.bar ".len());
    assert_eq!(vim_text(&mut editor, "B"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, 0);
}

#[test]
fn vim_word_ends_land_on_and_operate_through_the_final_grapheme() {
    let settings = EditorSettings::default();
    let word = "ae\u{301}";
    let text = format!("{word} ok");
    for motion in ["e", "E"] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(text.clone()), &settings);
        set_cursor(&mut editor, 0);

        assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, 1);
        assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, text.len() - 1);

        set_cursor(&mut editor, 0);
        assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
        assert_eq!(editor.kill_buffer, word);
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, " ok");
    }
}

#[test]
fn vim_word_end_operators_advance_when_already_at_the_end() {
    let settings = EditorSettings::default();
    let suffix = "e\u{301} ne\u{301}";
    let text = format!("a{suffix}");
    for (motion, start, selected) in [
        ("e", 1, suffix),
        ("E", 1, suffix),
        ("e", text.len() - "e\u{301}".len(), "e\u{301}"),
        ("E", text.len() - "e\u{301}".len(), "e\u{301}"),
    ] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(text.clone()), &settings);
        set_cursor(&mut editor, start);

        vim_text(&mut editor, "y");
        assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
        assert_eq!(editor.kill_buffer, selected);
        vim_text(&mut editor, "d");
        assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, text[..start]);
    }
}

#[test]
fn vim_word_ends_reach_trailing_blanks_after_the_last_word() {
    let settings = EditorSettings::default();
    for (text, last) in [("one   ", 5), ("one\n  ", 5), ("one   \n", 7)] {
        for motion in ["e", "E"] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(text.to_owned()), &settings);
            set_cursor(&mut editor, 2);

            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).cursor, last);
            set_cursor(&mut editor, 2);
            vim_text(&mut editor, "y");
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.kill_buffer, text[2..]);
            vim_text(&mut editor, "d");
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, "on");
        }
    }
}

#[test]
fn vim_line_start_and_end_motions_target_current_line_edges() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\n  two three".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "one\n  two ".len());

    assert_eq!(vim_text(&mut editor, "0"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\n".len());
    assert_eq!(vim_text(&mut editor, "^"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\n  ".len());
    assert_eq!(vim_text(&mut editor, "$"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\n  two thre".len());
    assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one\n  two thre");
}

#[test]
fn vim_paragraph_and_document_motions_move_by_blank_lines_and_edges() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\n\nthree\nfour".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, 0);

    assert_eq!(vim_text(&mut editor, "}"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\n\n".len());
    assert_eq!(vim_text(&mut editor, "G"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\n\nthree\nfou".len());
    assert_eq!(vim_text(&mut editor, "{"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, "one\n\n".len());
    assert_eq!(vim_text(&mut editor, "g"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "g"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).cursor, 0);
}

#[test]
fn vim_delete_yank_and_paste_use_editor_clipboard() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("foo bar".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, 0);

    assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
    set_cursor(&mut editor, "foo ".len());
    assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "foo foo bar");

    set_cursor(&mut editor, 0);
    assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "foo bar");
    assert_eq!(vim_text(&mut editor, "p"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "ffoo oo bar");
}

#[test]
fn vim_word_operators_reach_the_end_of_the_last_word() {
    let settings = EditorSettings::default();
    for prefix in ["", "alpha "] {
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert(format!("{prefix}beta")),
            &settings,
        );
        set_cursor(&mut editor, prefix.len());
        vim_text(&mut editor, "y");
        assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, format!("{prefix}betabeta"));

        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert(format!("{prefix}beta")),
            &settings,
        );
        set_cursor(&mut editor, prefix.len());
        vim_text(&mut editor, "d");
        assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, prefix);
    }
}

#[test]
fn vim_yy_yanks_current_line() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\ntwo\nthree".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "one\nt".len());

    assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
    set_cursor(&mut editor, 0);
    assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "twoone\ntwo\nthree");
}

#[test]
fn vim_u_undoes_and_redo_restores_normal_mode_edits() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one two".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "one ".len());

    assert_eq!(vim_text(&mut editor, "D"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one ");
    assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one two");
    assert_eq!(
        apply_input(&mut editor, EditorInput::Redo, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "one ");
}

#[test]
fn vim_undo_puts_cursor_on_the_last_grapheme_before_delete() {
    let settings = EditorSettings::default();
    for (text, remainder, move_to_first_line) in
        [("abc", "ab", false), ("abe\u{301}\nnext", "ab\nnext", true)]
    {
        let mut editor = CommandEditor::new();
        vim_text(&mut editor, "i");
        vim_text(&mut editor, text);
        vim_escape(&mut editor);
        if move_to_first_line {
            vim_text(&mut editor, "k");
        }
        vim_text(&mut editor, "A");
        vim_text(&mut editor, "d");
        vim_escape(&mut editor);

        assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
        let view = editor.view(&settings);
        assert_eq!(view.text, text);
        assert_eq!(view.cursor, "ab".len());
        assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, remainder);
    }
}

#[test]
fn vim_redo_restores_a_normal_cursor_after_undo() {
    let settings = EditorSettings::default();
    let mut editor = CommandEditor::new();
    vim_text(&mut editor, "i");
    vim_text(&mut editor, "ab");
    vim_escape(&mut editor);
    vim_text(&mut editor, "A");
    vim_text(&mut editor, "c");
    vim_escape(&mut editor);
    set_cursor(&mut editor, "abc".len());

    assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Redo, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "abc");
    assert_eq!(view.cursor, "ab".len());
}

#[test]
fn vim_insert_undo_and_redo_preserve_the_insertion_point() {
    let settings = EditorSettings::default();
    let mut editor = CommandEditor::new();
    vim_text(&mut editor, "i");
    vim_text(&mut editor, "abc");
    vim_escape(&mut editor);
    vim_text(&mut editor, "A");
    vim_text(&mut editor, "d");

    assert_eq!(
        apply_input(&mut editor, EditorInput::Undo, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "abc");
    assert_eq!(view.cursor, "abc".len());
    assert_eq!(
        apply_input(&mut editor, EditorInput::Redo, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "abcd");
    assert_eq!(view.cursor, "abcd".len());
    assert!(editor.is_vim_insert_mode());
}

#[test]
fn vim_backward_motions_work_with_delete_and_yank() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("foo.bar baz".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "foo.bar baz".len());

    assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
    set_cursor(&mut editor, 0);
    assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "bazfoo.bar baz");

    set_cursor(&mut editor, "bazfoo.bar".len());
    assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "B"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, " baz");
}

#[test]
fn vim_arrow_motion_cancels_a_pending_delete() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one two".into()),
        &settings,
    );
    set_cursor(&mut editor, 0);
    assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Vim(VimKey::ArrowRight), &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.cursor, 1);
    assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
    assert_eq!(editor.cursor, 4);
    assert_eq!(editor.view(&settings).text, "one two");
}

#[test]
fn vim_d_d_and_capital_d_use_different_ranges() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one two\nthree".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "one ".len());

    assert_eq!(vim_text(&mut editor, "D"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one \nthree");
    assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one two\nthree");
    assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
    assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "three");
    assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "one two\nthree");
}

#[test]
fn vim_x_deletes_grapheme_under_cursor() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("ab👍cd".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "ab".len());

    assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
    let view = editor.view(&settings);
    assert_eq!(view.text, "abcd");
    assert_eq!(view.cursor, "ab".len());
    assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
    assert_eq!(editor.view(&settings).text, "ab👍cd");
}

#[test]
fn vim_x_ignores_empty_buffer() {
    let mut editor = CommandEditor::new();

    assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Ignored);
}

#[test]
fn up_down_move_between_multiline_editor_rows() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one\ntwo\nthree".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).cursor, "one\ntwo".len());
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).cursor, "one".len());
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryNext, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).cursor, "one\ntwo".len());
}

#[test]
fn multiline_vertical_movement_falls_back_to_history_at_edges() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("history".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Enter, &settings);
    apply_input(
        &mut editor,
        EditorInput::Insert("one\ntwo".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::MoveHome, &settings);

    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "history");
}

#[test]
fn history_arrows_restore_draft() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("one".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Enter, &settings);
    apply_input(
        &mut editor,
        EditorInput::Insert("two".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Enter, &settings);
    apply_input(
        &mut editor,
        EditorInput::Insert("draft".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "two");
    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
    assert_eq!(editor.view(&settings).text, "one");
    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    assert_eq!(editor.view(&settings).text, "draft");
}

#[test]
fn history_arrows_keep_navigating_when_selected_entry_has_completions() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        history_entries: vec![
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo clippy"),
            HistoryEntry::external("cargo"),
        ],
        ..EditorSettings::default()
    };

    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo clippy");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryNext, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo");
}

#[test]
fn tab_completion_accepts_history_navigation_before_editing() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        history_entries: vec![
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo clippy"),
            HistoryEntry::external("cargo"),
        ],
        ..EditorSettings::default()
    };

    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo");
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo clippy");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryNext, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo clippy");
}

#[test]
fn tab_completion_accepts_one_history_path_element() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        history_entries: vec![HistoryEntry::external("cat src/main.rs")],
        ..EditorSettings::default()
    };
    apply_input(
        &mut editor,
        EditorInput::Insert("cat s".to_owned()),
        &settings,
    );

    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("rc/main.rs")
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat src/");
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat src/main.rs");
}

#[test]
fn right_arrow_accepts_full_visible_history_completion() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        history_entries: vec![HistoryEntry::external("cat src/main.rs")],
        ..EditorSettings::default()
    };
    apply_input(
        &mut editor,
        EditorInput::Insert("cat s".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat src/main.rs");
}

#[test]
fn history_completion_matches_before_applying_the_recall_limit() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        max_history: 2,
        history_entries: ["unique shell command", "persistent one", "persistent two"]
            .map(HistoryEntry::external)
            .into(),
        ..EditorSettings::default()
    };
    apply_input(
        &mut editor,
        EditorInput::Insert("unique sh".into()),
        &settings,
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "unique shell command");
}

#[test]
fn history_completes_an_entire_quoted_or_escaped_executable_word() {
    for (history, prefix, expected) in [
        (
            "'custom command' --help",
            "echo ok; 'cust",
            "echo ok; 'custom command'",
        ),
        (
            r"custom\ command --help",
            "echo ok; cust",
            r"echo ok; custom\ command",
        ),
    ] {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings {
            history_entries: vec![HistoryEntry::external(history)],
            ..EditorSettings::default()
        };
        apply_input(&mut editor, EditorInput::Insert(prefix.into()), &settings);
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, expected);
    }
}

#[test]
fn accepting_a_completion_does_not_replace_selected_text_with_only_the_suffix() {
    let settings = EditorSettings {
        history_entries: vec![HistoryEntry::external("cargo test")],
        ..EditorSettings::default()
    };
    for input in [EditorInput::Complete, EditorInput::MoveRight] {
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cargo tes".to_owned()),
            &settings,
        );
        assert_eq!(select_range(&mut editor, 0, 9), EditOutcome::Updated);
        assert_eq!(
            apply_input(&mut editor, input, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo test");
        assert!(editor.selection().is_none());
    }
}

#[test]
fn right_and_tab_use_the_history_offer_that_was_displayed() {
    let original = EditorSettings {
        history_entries: vec![HistoryEntry::external("cat src/main.rs")],
        ..EditorSettings::default()
    };
    let updated = EditorSettings {
        history_entries: vec![HistoryEntry::external("cat secret.log")],
        ..EditorSettings::default()
    };
    for (input, expected) in [
        (EditorInput::MoveRight, "cat src/main.rs"),
        (EditorInput::Complete, "cat src/"),
    ] {
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat s".to_owned()),
            &original,
        );
        assert_eq!(
            editor.displayed_view(&original).completion.as_deref(),
            Some("rc/main.rs")
        );
        assert_eq!(
            apply_input(&mut editor, input, &updated),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&updated).text, expected);
    }
}

#[test]
fn tab_does_not_accept_an_offer_that_has_not_been_displayed() {
    let mut editor = CommandEditor::new();
    let original = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat s".to_owned()),
        &original,
    );
    assert!(editor.displayed_view(&original).completion.is_none());

    let updated = EditorSettings {
        history_entries: vec![HistoryEntry::external("cat secret.log")],
        ..EditorSettings::default()
    };
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &updated),
        EditOutcome::NoCompletion
    );
    assert_eq!(editor.view(&updated).text, "cat s");
}

#[test]
fn tab_distinguishes_pending_paths_from_completed_scans_without_matches() {
    let root = unique_test_dir("pending-tab");
    fs::create_dir_all(&root).unwrap();
    let mut settings = EditorSettings {
        path_completion: PathCompletionSource::Background(None),
        ..path_settings(root.clone())
    };
    let mut editor = CommandEditor::new();
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::NoCompletion
    );
    apply_input(
        &mut editor,
        EditorInput::Insert("cat ./old".into()),
        &settings,
    );
    let old_result = editor.path_completion_request(&settings).unwrap().scan();
    apply_input(&mut editor, EditorInput::Insert("er".into()), &settings);
    for result in [None, Some(old_result.into())] {
        settings.path_completion = PathCompletionSource::Background(result);
        assert!(editor.displayed_view(&settings).completion.is_none());
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::CompletionPending
        );
    }
    let request = editor.path_completion_request(&settings).unwrap();
    let empty = request.clone().scan();
    assert!(empty.is_empty());
    settings.path_completion = PathCompletionSource::Background(Some(empty.into()));
    assert!(editor.displayed_view(&settings).completion.is_none());
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::NoCompletion
    );
    assert_eq!(editor.view(&settings).text, "cat ./older");

    fs::write(root.join("older-file"), []).unwrap();
    settings.path_completion = PathCompletionSource::Background(Some(request.scan().into()));
    assert_eq!(
        editor.displayed_view(&settings).completion.as_deref(),
        Some("-file")
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat ./older-file");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn expired_background_path_offer_does_not_consume_tab() {
    let root = unique_test_dir("expired-path-offer");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("file"), []).unwrap();
    let mut settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat ./f".into()),
        &settings,
    );
    let request = editor.path_completion_request(&settings).unwrap();
    let result = request.clone().scan();
    settings.path_completion = PathCompletionSource::Background(Some(result.into()));
    assert_eq!(
        editor.displayed_view(&settings).completion.as_deref(),
        Some("ile")
    );

    let expired = request.scan_until(std::time::Instant::now());
    assert!(expired.scan_failed());
    settings.path_completion = PathCompletionSource::Background(Some(expired.into()));
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::NoCompletion
    );
    assert_eq!(editor.view(&settings).text, "cat ./f");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn vim_tab_ignores_normal_mode_and_completes_only_in_insert_mode() {
    let settings = settings(&["shellword"]);
    let mut editor = CommandEditor::new();
    apply_input(&mut editor, EditorInput::Insert("shellw".into()), &settings);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Vim(VimKey::Tab), &settings),
        EditOutcome::Ignored
    );
    assert_eq!(editor.view(&settings).text, "shellw");
    apply_input(
        &mut editor,
        EditorInput::Vim(VimKey::Text("a".into())),
        &settings,
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::Vim(VimKey::Tab), &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "shellword");
    assert_eq!(
        apply_input(&mut editor, EditorInput::Vim(VimKey::Tab), &settings),
        EditOutcome::NoCompletion
    );
}

#[test]
fn tab_accepts_the_displayed_history_match_instead_of_cycling_paths() {
    let root = unique_test_dir("history-and-path-offers");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("food.txt"), "").unwrap();
    fs::write(root.join("foot.txt"), "").unwrap();
    let settings = EditorSettings {
        history_entries: vec![HistoryEntry::external("cat food.txt")],
        ..path_settings(root.clone())
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );

    assert_eq!(
        editor.displayed_view(&settings).completion.as_deref(),
        Some("d.txt")
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat food.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn typing_accepts_history_navigation_before_editing() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        history_entries: vec![
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo clippy"),
            HistoryEntry::external("cargo"),
        ],
        ..EditorSettings::default()
    };

    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
    assert_eq!(editor.view(&settings).text, "cargo");
    apply_input(
        &mut editor,
        EditorInput::Insert(" build".to_owned()),
        &settings,
    );
    assert_eq!(editor.view(&settings).text, "cargo build");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryNext, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo build");
}

#[test]
fn external_history_entries_participate_in_navigation() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings {
        history_entries: vec![
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo test"),
        ],
        ..EditorSettings::default()
    };

    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo test");
    assert_eq!(
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cargo check");
}

#[test]
fn word_motion_skips_shell_words_and_separators() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo test | rg foo".to_owned()),
        &settings,
    );

    apply_input(&mut editor, EditorInput::MoveWordLeft, &settings);
    assert_eq!(editor.view(&settings).cursor, "cargo test | rg ".len());

    apply_input(&mut editor, EditorInput::MoveWordLeft, &settings);
    assert_eq!(editor.view(&settings).cursor, "cargo test | ".len());

    apply_input(&mut editor, EditorInput::MoveWordRight, &settings);
    assert_eq!(editor.view(&settings).cursor, "cargo test | rg".len());
}

#[test]
fn word_delete_updates_kill_buffer_for_yank() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo test".to_owned()),
        &settings,
    );

    apply_input(&mut editor, EditorInput::DeleteWordLeft, &settings);
    assert_eq!(editor.view(&settings).text, "cargo ");
    apply_input(&mut editor, EditorInput::Yank, &settings);
    assert_eq!(editor.view(&settings).text, "cargo test");
}

#[test]
fn delete_removes_grapheme_under_cursor() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("ab👍c".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::MoveLeft, &settings);
    apply_input(&mut editor, EditorInput::MoveLeft, &settings);

    assert_eq!(
        apply_input(&mut editor, EditorInput::Delete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "abc");
}

#[test]
fn delete_at_end_is_ignored() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("abc".to_owned()),
        &settings,
    );

    assert_eq!(
        apply_input(&mut editor, EditorInput::Delete, &settings),
        EditOutcome::Ignored
    );
    assert_eq!(editor.view(&settings).text, "abc");
}

#[test]
fn line_kill_to_start_and_end_can_yank() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo test --all".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::MoveWordLeft, &settings);

    apply_input(&mut editor, EditorInput::KillToStart, &settings);
    assert_eq!(editor.view(&settings).text, "--all");
    apply_input(&mut editor, EditorInput::Yank, &settings);
    assert_eq!(editor.view(&settings).text, "cargo test --all");

    apply_input(&mut editor, EditorInput::KillToEnd, &settings);
    assert_eq!(editor.view(&settings).text, "cargo test ");
    apply_input(&mut editor, EditorInput::Yank, &settings);
    assert_eq!(editor.view(&settings).text, "cargo test --all");
}

#[test]
fn tab_completion_uses_prefix_match() {
    let mut editor = CommandEditor::new();
    let settings = settings(&["cargo", "cat"]);
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("go"));
    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.view(&settings).text, "cargo");
}

#[test]
fn completion_matches_whole_command_prefix_from_history() {
    let mut editor = CommandEditor::new();
    let settings = EditorSettings::default();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo build".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Enter, &settings);
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo b".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("uild"));
}

#[test]
fn command_words_complete_initial_command() {
    let settings = command_settings(&["cargo", "cat"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("go"));
}

#[test]
fn executable_names_are_inserted_as_one_word_for_prefix_and_fuzzy_matches() {
    for (syntax, escape, expected) in [
        (PathCompletionSyntax::ShellEscapes, '\\', "report\\ tool"),
        (PathCompletionSyntax::ShellEscapes, '`', "report` tool"),
        (PathCompletionSyntax::Nushell, '\\', "^\"report tool\""),
    ] {
        let settings = EditorSettings {
            path_completion_syntax: syntax,
            escape_character: escape,
            ..command_settings(&["report tool"])
        };
        for (query, fuzzy) in [("rep", false), ("rtool", true)] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(query.into()), &settings);
            if fuzzy {
                assert_eq!(editor.view(&settings).candidates, [expected]);
                apply_input(&mut editor, EditorInput::HistoryNext, &settings);
            }
            apply_input(&mut editor, EditorInput::Complete, &settings);
            assert_eq!(editor.view(&settings).text, expected);
        }
    }
}

#[test]
fn right_arrow_accepts_a_command_word_offer() {
    let settings = command_settings(&["cargo"]);
    for publish_view in [false, true] {
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("car".to_owned()),
            &settings,
        );
        if publish_view {
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                Some("go")
            );
        }
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo");
    }
}

#[test]
fn command_words_prefer_shortest_matching_command() {
    let settings = command_settings(&["cargo-audit", "cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("go"));
}

#[test]
fn command_view_shows_top_five_ambiguous_candidates() {
    let settings = command_settings(&[
        "cargo-audit",
        "cargo",
        "cargo-edit",
        "cargo-nextest",
        "cargo-watch",
        "cargo-zigbuild",
    ]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );

    assert_eq!(
        editor.view(&settings).candidates,
        [
            "cargo",
            "cargo-edit",
            "cargo-audit",
            "cargo-watch",
            "cargo-nextest"
        ]
    );
    assert_eq!(editor.view(&settings).candidate_index, 0);
}

#[test]
fn command_view_hides_single_candidate_list() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );

    assert!(editor.view(&settings).candidates.is_empty());
}

#[test]
fn fuzzy_command_candidate_requires_explicit_selection() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("crg".to_owned()),
        &settings,
    );

    let view = editor.view(&settings);
    assert_eq!(view.completion, None);
    assert_eq!(view.candidates, ["cargo"]);

    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Ignored
    );
    assert_eq!(editor.view(&settings).text, "crg");

    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    assert_eq!(editor.view(&settings).completion, None);

    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.view(&settings).text, "cargo");
}

#[test]
fn prefix_command_candidates_stay_ahead_of_fuzzy_candidates() {
    let settings = command_settings(&["git-cargo", "cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(&mut editor, EditorInput::Insert("ca".to_owned()), &settings);

    let view = editor.view(&settings);
    assert_eq!(view.completion.as_deref(), Some("rgo"));
    assert_eq!(view.candidates, ["cargo", "git-cargo"]);

    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    let view = editor.view(&settings);
    assert_eq!(view.candidate_index, 1);
    assert_eq!(view.completion, None);

    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.view(&settings).text, "git-cargo");
}

#[test]
fn fuzzy_completion_does_not_match_argument_words() {
    let settings = settings(&["workspace"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo ws".to_owned()),
        &settings,
    );

    let view = editor.view(&settings);
    assert_eq!(view.completion, None);
    assert!(view.candidates.is_empty());
}

#[test]
fn fuzzy_history_completion_requires_explicit_selection() {
    let settings = EditorSettings {
        history_entries: vec![HistoryEntry::external("cargo build --workspace")],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cgb".to_owned()),
        &settings,
    );

    let view = editor.view(&settings);
    assert_eq!(view.completion, None);
    assert_eq!(view.candidates, ["cargo build --workspace"]);

    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Ignored
    );
    assert_eq!(editor.view(&settings).text, "cgb");

    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    apply_input(&mut editor, EditorInput::Complete, &settings);

    assert_eq!(editor.view(&settings).text, "cargo build --workspace");
}

#[test]
fn history_arrows_cycle_ambiguous_completion_selection() {
    let settings = command_settings(&["cargo", "cargo-audit", "cargo-edit"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );

    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
    let view = editor.view(&settings);
    assert_eq!(view.candidate_index, 1);
    assert_eq!(view.completion.as_deref(), Some("go-edit"));

    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
    let view = editor.view(&settings);
    assert_eq!(view.candidate_index, 0);
    assert_eq!(view.completion.as_deref(), Some("go"));
}

#[test]
fn tab_accepts_selected_completion_candidate() {
    let settings = command_settings(&["cargo", "cargo-audit", "cargo-edit"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::HistoryNext, &settings);

    apply_input(&mut editor, EditorInput::Complete, &settings);

    assert_eq!(editor.view(&settings).text, "cargo-edit");
    assert!(editor.view(&settings).candidates.is_empty());
}

#[test]
fn tab_accepts_one_word_from_selected_history_completion() {
    let settings = EditorSettings {
        history_entries: vec![
            HistoryEntry::external("cargo clippy --all"),
            HistoryEntry::external("cargo check --workspace"),
        ],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::HistoryNext, &settings);

    apply_input(&mut editor, EditorInput::Complete, &settings);

    assert_eq!(editor.view(&settings).text, "cargo clippy");
    assert_eq!(editor.view(&settings).completion.as_deref(), Some(" --all"));
}

#[test]
fn right_arrow_accepts_full_selected_history_completion() {
    let settings = EditorSettings {
        history_entries: vec![
            HistoryEntry::external("cargo clippy --all"),
            HistoryEntry::external("cargo check --workspace"),
        ],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::HistoryNext, &settings);

    apply_input(&mut editor, EditorInput::MoveRight, &settings);

    assert_eq!(editor.view(&settings).text, "cargo clippy --all");
    assert!(editor.view(&settings).completion.is_none());
}

#[test]
fn history_arrows_fall_back_without_ambiguous_completion() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("git status".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Enter, &settings);

    apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);

    assert_eq!(editor.view(&settings).text, "git status");
}

#[test]
fn history_first_words_win_before_command_words() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat README.md".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Enter, &settings);
    apply_input(&mut editor, EditorInput::Insert("ca".to_owned()), &settings);

    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("t README.md")
    );
}

#[test]
fn command_words_do_not_complete_argument_words() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("echo car".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion, None);
}

#[test]
fn completion_ignores_cursor_inside_command_word() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("carx".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "car".len());

    assert_eq!(editor.view(&settings).completion, None);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::NoCompletion
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "carx");
    assert_eq!(view.cursor, "carx".len());
}

#[test]
fn command_words_complete_after_shell_separator() {
    let settings = command_settings(&["cargo"]);
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("echo ok | car".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("go"));
}

#[test]
fn structured_command_completion_completes_target_command() {
    let settings = EditorSettings {
        command_completions: vec![CommandCompletion {
            command: "cargo".to_owned(),
            subcommands: Vec::new(),
        }],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("car".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("go"));
}

#[test]
fn structured_command_completion_completes_subcommand() {
    let settings = EditorSettings {
        command_completions: vec![CommandCompletion {
            command: "cargo".to_owned(),
            subcommands: vec![
                SubcommandCompletion {
                    name: "build".to_owned(),
                    arguments: vec!["--release".to_owned()],
                },
                SubcommandCompletion {
                    name: "bench".to_owned(),
                    arguments: vec!["--all".to_owned()],
                },
            ],
        }],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo b".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("uild"));
    assert_eq!(editor.view(&settings).candidates, ["build", "bench"]);
}

#[test]
fn shell_assignments_do_not_hide_command_or_subcommand_completions() {
    let mut settings = command_settings(&["cargo"]);
    settings.command_completions = vec![CommandCompletion {
        command: "cargo".into(),
        subcommands: vec![SubcommandCompletion {
            name: "build".into(),
            arguments: Vec::new(),
        }],
    }];
    for (text, expected) in [
        ("RUST_LOG=info car", Some("go")),
        ("RUST_LOG='debug and info' cargo bu", Some("ild")),
        ("'RUST_LOG=info' cargo bu", None),
        ("cargo 'RUST_LOG=info' bu", None),
    ] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(text.into()), &settings);
        assert_eq!(
            editor.view(&settings).completion.as_deref(),
            expected,
            "{text}"
        );
    }
}

#[test]
fn completed_path_scan_keeps_subcommands_and_explicit_paths_available() {
    let root = unique_test_dir("structured-path-scan");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("build.rs"), "").unwrap();
    let mut settings = path_settings(root.clone());
    settings.command_completions = vec![CommandCompletion {
        command: "cargo".into(),
        subcommands: vec![SubcommandCompletion {
            name: "build".into(),
            arguments: Vec::new(),
        }],
    }];
    for (input, expected) in [
        ("cargo bu", "cargo build"),
        ("cargo ./bu", "cargo ./build.rs"),
    ] {
        let mut editor = CommandEditor::new();
        settings.path_completion = PathCompletionSource::Background(None);
        apply_input(&mut editor, EditorInput::Insert(input.into()), &settings);
        let request = editor.path_completion_request(&settings).unwrap();
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            (input == "cargo bu").then_some("ild")
        );
        settings.path_completion = PathCompletionSource::Background(Some(request.scan().into()));
        let _ = editor.displayed_view(&settings);
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, expected);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn structured_command_completion_completes_subcommand_argument() {
    let settings = EditorSettings {
        command_completions: vec![CommandCompletion {
            command: "cargo".to_owned(),
            subcommands: vec![SubcommandCompletion {
                name: "build".to_owned(),
                arguments: vec!["--release".to_owned(), "--workspace".to_owned()],
            }],
        }],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo build --w".to_owned()),
        &settings,
    );

    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("orkspace")
    );
}

#[test]
fn structured_command_completion_resets_after_shell_separator() {
    let settings = EditorSettings {
        command_completions: vec![CommandCompletion {
            command: "cargo".to_owned(),
            subcommands: vec![SubcommandCompletion {
                name: "build".to_owned(),
                arguments: vec!["--release".to_owned()],
            }],
        }],
        ..EditorSettings::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cargo build | --r".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion, None);
}

#[test]
fn completion_matches_relative_file_path() {
    let root = unique_test_dir("relative-file");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("README.md"), "").expect("write temp file");
    fs::write(root.join("ROADMAP.md"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat REA".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("DME.md"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_marks_directory_with_trailing_slash() {
    let root = unique_test_dir("directory");
    fs::create_dir_all(root.join("src")).expect("create temp dir");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cd sr".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("c/"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_matches_nested_path_prefix() {
    let root = unique_test_dir("nested");
    fs::create_dir_all(root.join("src")).expect("create temp dir");
    fs::write(root.join("src/main.rs"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("vim src/ma".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("in.rs"));

    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn completion_keeps_the_shell_meaning_of_an_unquoted_backslash() {
    let root = unique_test_dir("unix-escape");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "").unwrap();
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert(r"printf '%s' src\ma".to_owned()),
        &settings,
    );
    assert_eq!(editor.view(&settings).completion, None);

    fs::write(root.join("srcmain.rs"), "").unwrap();
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("in.rs"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    let output = std::process::Command::new("sh")
        .args(["-c", &editor.view(&settings).text])
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"srcmain.rs");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn completion_matches_nested_backslash_path_prefix() {
    let root = unique_test_dir("nested-backslash");
    fs::create_dir_all(root.join("src")).expect("create temp dir");
    fs::write(root.join("src/main.rs"), "").expect("write temp file");
    let settings = EditorSettings {
        escape_character: '`',
        ..path_settings(root.clone())
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("vim src\\ma".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("in.rs"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "vim src\\main.rs");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_ignores_cursor_inside_unquoted_path_word() {
    let root = unique_test_dir("middle-path");
    fs::create_dir_all(root.join("some")).expect("create temp dir");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat so/dir".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "cat so".len());

    assert_eq!(editor.view(&settings).completion, None);
    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "cat so/dir");
    assert_eq!(view.cursor, "cat so/".len());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_matches_path_inside_double_quotes() {
    let root = unique_test_dir("double-quoted-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat \"foo b".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "cat \"foo bar.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_matches_path_inside_single_quotes() {
    let root = unique_test_dir("single-quoted-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat 'foo b".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "cat 'foo bar.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_ignores_cursor_before_escaped_whitespace() {
    let root = unique_test_dir("escaped-space-middle-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo\\ bar.txt".to_owned()),
        &settings,
    );
    set_cursor(&mut editor, "cat foo\\".len());

    assert_eq!(editor.view(&settings).completion, None);
    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::NoCompletion
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    let view = editor.view(&settings);
    assert_eq!(view.text, "cat foo\\ bar.txt");
    assert_eq!(view.cursor, "cat foo\\ ".len());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_escapes_spaces_in_unquoted_paths() {
    let root = unique_test_dir("unquoted-space-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );

    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("\\ bar.txt")
    );
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "cat foo\\ bar.txt");

    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn completion_escapes_globs_only_where_the_shell_would_expand_them() {
    let root = unique_test_dir("glob-path");
    fs::create_dir_all(root.join("dir")).unwrap();
    fs::write(root.join("dir/data*?[1].txt"), "").unwrap();
    let settings = path_settings(root.clone());

    for (typed, completed) in [
        ("cat dir/data", "cat dir/data\\*\\?\\[1\\].txt"),
        ("cat dir/data\\*", "cat dir/data\\*\\?\\[1\\].txt"),
        ("cat 'dir/data", "cat 'dir/data*?[1].txt"),
        ("cat \"dir/data", "cat \"dir/data*?[1].txt"),
    ] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, completed);
    }
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat dir/data*".into()),
        &settings,
    );
    assert_eq!(editor.view(&settings).completion, None);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_preserves_literal_punctuation_in_typed_path_prefixes() {
    let root = unique_test_dir("literal-prefix-path");
    fs::create_dir_all(&root).unwrap();
    for name in ["#file.txt", "a#b.txt", "a~b.txt", "a{b}.txt"] {
        fs::write(root.join(name), "").unwrap();
    }
    let settings = path_settings(root.clone());
    for typed in ["cat ./#file", "cat a#b", "cat a~b", "cat a{b}"] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), Some(".txt"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, format!("{typed}.txt"));
    }
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn completion_does_not_treat_a_closed_quote_as_protecting_a_glob() {
    let root = unique_test_dir("closed-quote-glob-path");
    fs::create_dir_all(root.join("dir\"*")).unwrap();
    fs::write(root.join("dir\"*/file"), "").unwrap();
    let settings = path_settings(root.clone());

    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat \"dir\"*/fi".into()),
        &settings,
    );
    assert_eq!(editor.view(&settings).completion, None);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn powershell_completion_escapes_commas_only_outside_quotes() {
    let root = unique_test_dir("powershell-comma-path");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("report,final.csv"), "").unwrap();
    let settings = powershell_path_settings(root.clone());
    for (prefix, suffix) in [
        ("Get-Item rep", "ort`,final.csv"),
        ("Get-Item 'rep", "ort,final.csv"),
        ("Get-Item \"rep", "ort,final.csv"),
    ] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(prefix.into()), &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), Some(suffix));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn powershell_completion_omits_wildcard_paths() {
    let root = unique_test_dir("powershell-wildcard-path");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("data[1].txt"), "").unwrap();
    let settings = powershell_path_settings(root.clone());

    for typed in ["cat data", "cat 'data", "cat \"data"] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
        assert_eq!(editor.view(&settings).completion, None);
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn nushell_completion_requires_quotes_for_wildcard_paths() {
    let root = unique_test_dir("nushell-wildcard-path");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("data[1].txt"), "").unwrap();
    let settings = EditorSettings {
        path_completion_syntax: PathCompletionSyntax::Nushell,
        ..path_settings(root.clone())
    };

    for (typed, expected) in [
        ("ls data", None),
        ("ls 'data", Some("[1].txt")),
        ("ls \"data", Some("[1].txt")),
    ] {
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), expected);
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_uses_configured_escape_for_unquoted_paths() {
    let root = unique_test_dir("powershell-unquoted-space-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = powershell_path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );

    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("` bar.txt")
    );
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "cat foo` bar.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn completion_unescapes_typed_unquoted_path_prefix() {
    let root = unique_test_dir("unescaped-prefix-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo\\ b".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "cat foo\\ bar.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn bash_path_completion_keeps_nonbreaking_spaces_inside_the_word() {
    let root = unique_test_dir("nonbreaking-space");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("report\u{a0}2026.pdf"), []).unwrap();
    fs::write(root.join("2026.txt"), []).unwrap();
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat report\u{a0}202".into()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(
        editor.view(&settings).text.replace("\\\u{a0}", "\u{a0}"),
        "cat report\u{a0}2026.pdf"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn completion_decodes_configured_escape_in_unquoted_path_prefix() {
    let root = unique_test_dir("powershell-unescaped-prefix-path");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo bar.txt"), "").expect("write temp file");
    let settings = powershell_path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo` b".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
    apply_input(&mut editor, EditorInput::MoveRight, &settings);
    assert_eq!(editor.view(&settings).text, "cat foo` bar.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn tab_cycles_multiple_path_matches_without_inserting() {
    let root = unique_test_dir("cycle");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("food.txt"), "").expect("write temp file");
    fs::write(root.join("foot.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat foo");
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("t.txt"));

    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn tab_cycles_the_paths_that_were_displayed_before_directory_changes() {
    let root = unique_test_dir("displayed-cycle");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("food.txt"), "").expect("write temp file");
    fs::write(root.join("foot.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );
    assert_eq!(
        editor.displayed_view(&settings).completion.as_deref(),
        Some("d.txt")
    );
    fs::remove_file(root.join("foot.txt")).expect("remove changed completion candidate");

    assert_eq!(
        apply_input(&mut editor, EditorInput::Complete, &settings),
        EditOutcome::Updated
    );
    assert_eq!(
        editor.displayed_view(&settings).completion.as_deref(),
        Some("t.txt")
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat foot.txt");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn path_candidate_list_keeps_the_active_choice_visible() {
    let root = unique_test_dir("displayed-path-list");
    fs::create_dir_all(&root).unwrap();
    for number in 0..7 {
        fs::write(root.join(format!("file{number}")), "").unwrap();
    }
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat file".to_owned()),
        &settings,
    );
    editor.displayed_view(&settings);
    for _ in 0..6 {
        apply_input(&mut editor, EditorInput::Complete, &settings);
    }
    let view = editor.displayed_view(&settings);
    assert_eq!(view.completion.as_deref(), Some("6"));
    assert_eq!(view.candidates[view.candidate_index], "file6");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn right_arrow_accepts_active_path_cycle() {
    let root = unique_test_dir("cycle-accept");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("food.txt"), "").expect("write temp file");
    fs::write(root.join("foot.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Complete, &settings);

    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat foot.txt");
    assert_eq!(editor.view(&settings).completion, None);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn right_arrow_accepts_a_path_at_a_word_boundary_without_replacing_later_arguments() {
    let root = unique_test_dir("visible-accept-before-tail");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("report.txt"), "").unwrap();
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat rep tail".into()),
        &settings,
    );
    set_cursor(&mut editor, "cat rep".len());
    assert_eq!(
        editor.view(&settings).completion.as_deref(),
        Some("ort.txt")
    );
    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat report.txt tail");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn right_arrow_accepts_visible_path_completion_without_tab() {
    let root = unique_test_dir("visible-accept");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("food.txt"), "").expect("write temp file");
    fs::write(root.join("foot.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

    assert_eq!(
        apply_input(&mut editor, EditorInput::MoveRight, &settings),
        EditOutcome::Updated
    );
    assert_eq!(editor.view(&settings).text, "cat food.txt");
    assert_eq!(editor.view(&settings).completion, None);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn typing_resets_active_path_cycle() {
    let root = unique_test_dir("cycle-reset");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("food.txt"), "").expect("write temp file");
    fs::write(root.join("foot.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );
    apply_input(&mut editor, EditorInput::Complete, &settings);
    apply_input(&mut editor, EditorInput::Insert("d".to_owned()), &settings);

    assert_eq!(editor.view(&settings).text, "cat food");
    assert_eq!(editor.view(&settings).completion.as_deref(), Some(".txt"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn tab_cycle_skips_exact_file_match() {
    let root = unique_test_dir("cycle-exact");
    fs::create_dir_all(&root).expect("create temp dir");
    fs::write(root.join("foo"), "").expect("write temp file");
    fs::write(root.join("food.txt"), "").expect("write temp file");
    fs::write(root.join("foot.txt"), "").expect("write temp file");
    let settings = path_settings(root.clone());
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("cat foo".to_owned()),
        &settings,
    );

    assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));
    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("t.txt"));
    apply_input(&mut editor, EditorInput::Complete, &settings);
    assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

    let _ = fs::remove_dir_all(root);
}

fn unique_test_dir(label: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("commands41-{label}-{nonce}"))
}

#[test]
fn highlights_shell_constructs() {
    let spans = highlight_shell("if echo \"$HOME\" # comment");
    assert!(spans.iter().any(|span| span.kind == HighlightKind::Keyword));
    assert!(spans.iter().any(|span| span.kind == HighlightKind::Builtin));
    assert!(spans.iter().any(|span| span.kind == HighlightKind::String));
    assert!(spans.iter().any(|span| span.kind == HighlightKind::Comment));
}
