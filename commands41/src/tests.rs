use super::*;
use crate::test_support::command_settings;
use crate::test_support::completion_settings;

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
    let settings = completion_settings(&["cargo", "cat"]);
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
    let settings = completion_settings(&["workspace"]);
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
