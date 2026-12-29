mod catalog;
pub(crate) mod path;
mod quoting;
mod selection;

use catalog::CommandCatalog;
use catalog::CompletionSources;
pub(crate) use selection::CompletionAction;
pub(crate) use selection::CompletionDirection;
pub(crate) use selection::CompletionEdit;
pub(crate) use selection::CompletionOffer;
use selection::CompletionSelection;
use selection::DisplayedCompletion;
pub(crate) use selection::accept_displayed_completion;
pub(crate) use selection::accept_path_cycle;
pub(crate) use selection::accept_selected_completion;
pub(crate) use selection::advance_history_completion_selection;
pub(crate) use selection::complete_current_prefix;
pub(crate) use selection::completion_candidate_view;
pub(crate) use selection::completion_offer;
pub(crate) use selection::completion_preview;
pub(crate) use selection::cycle_completion_selection;
pub(crate) use selection::refresh_completion_display;
pub(crate) use selection::retreat_history_completion_selection;
pub(crate) use selection::sync_completion_sources;

use crate::TextBuffer;

const MAX_COMPLETION_CANDIDATES: usize = 5;

#[derive(Debug, Clone, Default)]
pub(crate) struct CompletionState {
    path_cycle: Option<path::PathCompletionCycle>,
    completion_selection: Option<CompletionSelection>,
    displayed_completion: Option<DisplayedCompletion>,
    completion_catalog: std::cell::RefCell<CommandCatalog>,
    completion_sources: CompletionSources,
}

impl CompletionState {
    pub(crate) fn update_checkpoint(
        &self,
        checkpoint: &mut Self,
    ) {
        checkpoint.path_cycle.clone_from(&self.path_cycle);
        checkpoint
            .completion_selection
            .clone_from(&self.completion_selection);
        match (
            &mut checkpoint.displayed_completion,
            &self.displayed_completion,
        ) {
            (Some(old), Some(current)) => {
                crate::copy_checkpoint_text(&mut old.buffer, &current.buffer);
                old.cursor = current.cursor;
                old.offer.clone_from(&current.offer);
            }
            (old, current) => old.clone_from(current),
        }
        checkpoint
            .completion_catalog
            .clone_from(&self.completion_catalog);
        checkpoint
            .completion_sources
            .clone_from(&self.completion_sources);
    }

    pub(crate) fn clear(&mut self) {
        self.path_cycle = None;
        self.completion_selection = None;
        self.displayed_completion = None;
    }

    pub(crate) fn invalidate_history(&mut self) {
        self.completion_selection = None;
        let offer = self
            .displayed_completion
            .as_ref()
            .and_then(|displayed| displayed.offer.as_ref());
        if !matches!(offer, Some(CompletionOffer::Path(_))) {
            self.displayed_completion = None;
        }
    }

    pub(crate) fn set_displayed(
        &mut self,
        line: &TextBuffer,
        offer: Option<CompletionOffer>,
    ) {
        self.displayed_completion = Some(DisplayedCompletion {
            buffer: line.text.clone(),
            cursor: line.cursor,
            offer,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::CommandCompletion;
    use crate::CommandEditor;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::HistoryEntry;
    use crate::ShellSyntax;
    use crate::SubcommandCompletion;
    use crate::apply_input;
    use crate::set_cursor;
    use crate::test_support::command_settings;

    #[test]
    fn configured_commands_exclude_controls_before_prefix_and_fuzzy_ranking() {
        let settings = EditorSettings {
            completion_words: ["zup\x7f".into(), "z-up\u{0085}".into(), "z-up".into()].into(),
            command_completions: [
                CommandCompletion {
                    command: "zup\x1b".into(),
                    subcommands: vec![],
                },
                CommandCompletion {
                    command: "zupp".into(),
                    subcommands: vec![],
                },
            ]
            .into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("zup".into()), &settings);
        let view = editor.displayed_view(&settings);
        assert_eq!(view.completion.as_deref(), Some("p"));
        assert_eq!(view.candidates, ["zupp", "z-up"]);
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "zupp");
    }

    #[test]
    fn configured_word_completion_limits_only_unique_eligible_matches() {
        let candidates = [
            "'pre",
            "'pre'",
            "'pre' invalid",
            "'pre-one",
            "'pre-one",
            "'pre\x1b",
            "'pre-two",
            "'pre-three",
            "'pre-four",
            "'pre-five",
            "'pre_six",
        ];
        let settings = EditorSettings {
            completion_words: candidates.map(str::to_owned).into(),
            command_completions: [
                CommandCompletion {
                    command: "tool".into(),
                    subcommands: vec![SubcommandCompletion {
                        name: "run".into(),
                        arguments: candidates.map(str::to_owned).into(),
                    }],
                },
                CommandCompletion {
                    command: "tasks".into(),
                    subcommands: candidates
                        .map(|name| SubcommandCompletion {
                            name: name.into(),
                            arguments: vec![],
                        })
                        .into(),
                },
            ]
            .into(),
            ..Default::default()
        };
        for start in ["echo ", "echo > ", "tool run ", "tasks "] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert(format!("{start}'pre'")),
                &settings,
            );
            set_cursor(&mut editor, start.len() + "'pre".len());
            let view = editor.displayed_view(&settings);
            assert_eq!(view.completion.as_deref(), Some("-one"), "{start}");
            assert_eq!(
                view.candidates,
                [
                    "'pre-one",
                    "'pre-two",
                    "'pre-three",
                    "'pre-four",
                    "'pre-five"
                ],
                "{start}"
            );
            apply_input(&mut editor, EditorInput::Complete, &settings);
            assert_eq!(editor.view(&settings).text, format!("{start}'pre-one'"));
        }
    }

    #[test]
    fn equivalent_config_reload_preserves_the_displayed_history_offer() {
        let settings = |command: &str| EditorSettings {
            completion_words: ["other".into()].into(),
            command_completions: [CommandCompletion {
                command: "tool".into(),
                subcommands: vec![],
            }]
            .into(),
            history_entries: [HistoryEntry::external(command)].into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        let original = settings("cargo test");
        apply_input(&mut editor, EditorInput::Insert("cargo ".into()), &original);
        assert_eq!(
            editor.displayed_view(&original).completion.as_deref(),
            Some("test")
        );
        let updated = settings("cargo check");
        apply_input(&mut editor, EditorInput::MoveRight, &updated);
        assert_eq!(editor.view(&updated).text, "cargo test");
    }

    #[test]
    fn changing_ranked_word_sources_replaces_displayed_and_selected_candidates() {
        let settings = || {
            let mut settings = command_settings(&["zz alpha", "zz bravo"]);
            settings.command_paths = Arc::new([("zz alpha".into(), "/old path".into())].into());
            settings
        };
        type ChangeSettings = fn(&mut EditorSettings);
        let cases: [(ChangeSettings, [&str; 2]); 4] = [
            (
                |settings| {
                    Arc::make_mut(&mut settings.command_paths)
                        .insert("zz alpha".into(), "/new path".into());
                },
                [r"\/new\ path", r"zz\ bravo"],
            ),
            (
                |settings| {
                    settings.command_words = ["zz charlie".into(), "zz delta".into()].into();
                },
                [r"zz\ delta", r"zz\ charlie"],
            ),
            (
                |settings| settings.syntax = ShellSyntax::PowerShell,
                ["& '/old path'", "zz` bravo"],
            ),
            (
                |settings| settings.syntax = ShellSyntax::Nushell,
                [r#"^"/old path""#, r#"^"zz bravo""#],
            ),
        ];

        for (change, expected) in cases {
            for select in [false, true] {
                let original = settings();
                let mut updated = original.clone();
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
                assert_eq!(
                    editor.displayed_view(&original).candidates,
                    [r"\/old\ path", r"zz\ bravo"]
                );
                if select {
                    apply_input(&mut editor, EditorInput::HistoryNext, &original);
                    assert_eq!(editor.displayed_view(&original).candidate_index, 1);
                }

                change(&mut updated);
                assert_eq!(
                    apply_input(&mut editor, EditorInput::Insert(String::new()), &updated),
                    crate::EditOutcome::Ignored
                );
                let preview = editor.view(&updated);
                assert_eq!(preview.candidates, expected);
                assert_eq!(preview.candidate_index, 0);
                let view = editor.displayed_view(&updated);
                assert_eq!(view.candidates, expected);
                assert_eq!(view.candidate_index, 0);
                apply_input(&mut editor, EditorInput::Complete, &updated);
                assert_eq!(editor.view(&updated).text, expected[0]);
            }
        }
    }

    #[test]
    fn equivalent_executable_catalogs_keep_the_selected_candidate() {
        let settings = || {
            let mut settings = command_settings(&["zz alpha", "zz bravo"]);
            settings.command_paths = Arc::new([("zz bravo".into(), "/tools/bravo".into())].into());
            settings
        };
        let mut editor = CommandEditor::new();
        let original = settings();
        apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
        apply_input(&mut editor, EditorInput::HistoryNext, &original);
        assert_eq!(editor.displayed_view(&original).candidate_index, 1);

        let equivalent = settings();
        assert_eq!(editor.view(&equivalent).candidate_index, 1);
        assert_eq!(editor.displayed_view(&equivalent).candidate_index, 1);
        apply_input(&mut editor, EditorInput::Complete, &equivalent);
        assert_eq!(editor.view(&equivalent).text, r"\/tools\/bravo");
    }

    #[test]
    fn an_executable_catalog_refresh_preserves_displayed_selection_until_redraw() {
        let mut original = command_settings(&["zz-alpha", "zz-bravo", "zz-charlie"]);
        original.history_entries = [HistoryEntry::external("git status")].into();
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
        apply_input(&mut editor, EditorInput::HistoryNext, &original);
        assert_eq!(editor.displayed_view(&original).candidate_index, 1);

        let updated = EditorSettings {
            command_words: ["zz-delta", "zz-echo"].map(str::to_owned).into(),
            ..original.clone()
        };
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &updated),
            crate::EditOutcome::Updated
        );
        assert_eq!(editor.view(&original).text, "zz");
        assert_eq!(editor.view(&original).candidate_index, 0);

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryNext, &updated),
            crate::EditOutcome::Updated
        );
        assert_eq!(editor.view(&original).candidate_index, 1);
    }

    #[test]
    fn an_executable_catalog_refresh_does_not_accept_an_unseen_offer() {
        let mut editor = CommandEditor::new();
        let original = command_settings(&[]);
        apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
        let view = editor.displayed_view(&original);
        assert!(view.completion.is_none());
        assert!(view.candidates.is_empty());

        let updated = command_settings(&["zzz"]);
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &updated),
            crate::EditOutcome::NoCompletion
        );
        assert_eq!(editor.view(&updated).text, "zz");
    }

    #[test]
    fn changed_word_sources_keep_the_displayed_history_offer() {
        let mut original = command_settings(&["cargo-one"]);
        original.history_entries = [HistoryEntry::external("cargo test")].into();
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("cargo ".into()), &original);
        assert_eq!(
            editor.displayed_view(&original).completion.as_deref(),
            Some("test")
        );

        let mut updated = command_settings(&["cargo-two"]);
        updated.command_paths = Arc::new([("cargo".into(), "/new cargo".into())].into());
        updated.syntax = ShellSyntax::PowerShell;
        updated.history_entries = [HistoryEntry::external("cargo check")].into();
        apply_input(&mut editor, EditorInput::MoveRight, &updated);
        assert_eq!(editor.view(&updated).text, "cargo test");
    }

    #[test]
    fn replacing_a_nested_argument_discards_the_previous_offer() {
        let mut settings = EditorSettings {
            command_completions: [CommandCompletion {
                command: "cargo".into(),
                subcommands: vec![SubcommandCompletion {
                    name: "test".into(),
                    arguments: vec!["--lib".into()],
                }],
            }]
            .into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cargo test --".into()),
            &settings,
        );
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("lib")
        );
        Arc::make_mut(&mut settings.command_completions)[0].subcommands[0].arguments[0] =
            "--doc".into();
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "cargo test --doc");
    }

    #[test]
    fn quoted_history_word_completion_preserves_the_existing_closing_quote() {
        for select_candidate in [false, true] {
            let mut entries = vec![HistoryEntry::external("'custom command' --help")];
            if select_candidate {
                entries.push(HistoryEntry::external("'custard' --help"));
            }
            let settings = EditorSettings {
                history_entries: entries.into(),
                ..EditorSettings::default()
            };
            for input in [EditorInput::Complete, EditorInput::MoveRight] {
                let mut editor = CommandEditor::new();
                apply_input(
                    &mut editor,
                    EditorInput::Insert("echo ok; 'cust'".into()),
                    &settings,
                );
                set_cursor(&mut editor, "echo ok; 'cust".len());
                if select_candidate {
                    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
                    let view = editor.view(&settings);
                    assert_eq!(view.candidates[view.candidate_index], "'custom command'");
                }
                let preview = editor.displayed_view(&settings);
                apply_input(&mut editor, input, &settings);
                assert_eq!(editor.view(&settings).text, "echo ok; 'custom command'");
                assert_eq!(preview.completion.as_deref(), Some("om command"));
            }
        }
    }

    #[test]
    fn quoted_history_word_completion_replaces_a_quote_before_the_unquoted_tail() {
        let settings = EditorSettings {
            history_entries: [HistoryEntry::external(r#""$HOME"/bin/tool --help"#)].into(),
            ..EditorSettings::default()
        };
        for input in [EditorInput::Complete, EditorInput::MoveRight] {
            for select_candidate in [false, true] {
                let mut editor = CommandEditor::new();
                apply_input(
                    &mut editor,
                    EditorInput::Insert(r#"echo ok; "$H" arg"#.into()),
                    &settings,
                );
                set_cursor(&mut editor, r#"echo ok; "$H"#.len());
                if select_candidate {
                    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
                }
                let view = editor.displayed_view(&settings);
                assert_eq!(view.candidates, [r#""$HOME"/bin/tool"#]);
                apply_input(&mut editor, input.clone(), &settings);
                let view = editor.view(&settings);
                assert_eq!(view.text, r#"echo ok; "$HOME"/bin/tool arg"#);
                assert_eq!(view.cursor, r#"echo ok; "$HOME"/bin/tool"#.len());
            }
        }
    }

    #[test]
    fn shell_comments_do_not_affect_completion_on_the_next_line() {
        let mut settings = command_settings(&["cargo"]);
        for syntax in [ShellSyntax::Posix, ShellSyntax::Fish] {
            settings.syntax = syntax;
            for comment in [
                "# don't forget",
                "echo x # don't forget",
                "echo x;# don't forget",
                "echo x \\\n# don't forget",
                "# don't forget \\",
            ] {
                let mut editor = CommandEditor::new();
                let text = format!("{comment}\ncar");
                apply_input(&mut editor, EditorInput::Insert(text), &settings);
                assert_eq!(
                    editor.displayed_view(&settings).completion.as_deref(),
                    Some("go"),
                    "{syntax:?}: {comment}"
                );
                apply_input(&mut editor, EditorInput::Complete, &settings);
                assert_eq!(editor.view(&settings).text, format!("{comment}\ncargo"));
            }

            for text in ["# car", "echo x # car", "echo x \\\n# car"] {
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert(text.into()), &settings);
                assert!(editor.displayed_view(&settings).completion.is_none());
            }
        }
    }

    #[test]
    fn history_completes_command_words_after_leading_assignments_and_redirections() {
        for (command, prefix, expected) in [
            ("RUST_LOG=debug mytool test", "myt", "mytool"),
            ("RUSTFLAGS+=-g mytool test", "myt", "mytool"),
            (
                r#"2>>"my logs" RUST_LOG=debug <input mytool test"#,
                "myt",
                "mytool",
            ),
            (
                r#"RUST_LOG="debug trace" &>log 2>&1 'my tool' test"#,
                "'my",
                "'my tool'",
            ),
            (r#">"my logs" my\ tool test"#, "my", r"my\ tool"),
        ] {
            let settings = EditorSettings {
                history_entries: [HistoryEntry::external(command)].into(),
                ..EditorSettings::default()
            };
            let input = format!("echo ok; {prefix}");
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(input), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                expected.strip_prefix(prefix),
                "{command}"
            );
            apply_input(&mut editor, EditorInput::Complete, &settings);
            assert_eq!(editor.view(&settings).text, format!("echo ok; {expected}"));
        }
    }

    #[test]
    fn tab_accepts_the_entire_selected_static_completion() {
        let settings = EditorSettings {
            completion_words: ["foo/bar".into(), "foo/baz".into()].into(),
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("cat f".into()), &settings);
        apply_input(&mut editor, EditorInput::HistoryNext, &settings);
        let selected = editor.view(&settings);
        assert_eq!(selected.candidates[selected.candidate_index], "foo/baz");

        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "cat foo/baz");
    }

    #[test]
    fn history_completion_respects_recall_limit_and_prefix_priority() {
        let mut settings = EditorSettings {
            history_entries: [
                "xxca a",
                "ca old",
                "xxca c",
                "xxca b",
                "ca recent",
                "ca\tblocked",
                "ca\nblocked",
                "ca",
            ]
            .into_iter()
            .map(HistoryEntry::external)
            .collect(),
            max_history: 3,
            allow_multiline_history: false,
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("ca".into()), &settings);

        let view = editor.displayed_view(&settings);
        assert_eq!(view.completion.as_deref(), Some(" recent"));
        assert_eq!(view.candidates, ["ca recent", "ca old", "xxca a"]);

        settings.max_history = 2;
        let view = editor.displayed_view(&settings);
        assert_eq!(view.candidates, ["ca recent", "ca old"]);
    }

    #[test]
    fn history_invalidation_discards_the_selected_history_completion() {
        let mut settings = EditorSettings {
            history_entries: ["cargo check", "cargo test"]
                .into_iter()
                .map(HistoryEntry::external)
                .collect(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("cargo ".into()), &settings);
        apply_input(&mut editor, EditorInput::HistoryNext, &settings);
        let selected = editor.displayed_view(&settings);
        assert_eq!(selected.candidates[selected.candidate_index], "cargo check");

        settings.history_entries = [HistoryEntry::external("cargo build")].into();
        editor.invalidate_history_completions();
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "cargo build");
    }

    #[test]
    fn executable_path_preserves_backslashes_for_structured_completion() {
        let mut settings = command_settings(&["cargo"]);
        settings.command_completions = [CommandCompletion {
            command: "cargo".into(),
            subcommands: vec![SubcommandCompletion {
                name: "build".into(),
                arguments: vec!["--release".into()],
            }],
        }]
        .into();
        for (syntax, executable, path) in [
            (
                ShellSyntax::Posix,
                r#""/tools\local/cargo""#,
                r"/tools\local/cargo",
            ),
            (
                ShellSyntax::Posix,
                "\"/tools\\\\local\\$\\`\\\"\\\n/cargo\"",
                "/tools\\local$`\"/cargo",
            ),
            (
                ShellSyntax::PowerShell,
                r#"& "C:\tools`$local\cargo""#,
                r"C:\tools$local\cargo",
            ),
            (
                ShellSyntax::Nushell,
                r#"^"/tools\\local/cargo""#,
                r"/tools\local/cargo",
            ),
            (
                ShellSyntax::Nushell,
                r"^C:\tools\cargo.exe",
                r"C:\tools\cargo.exe",
            ),
        ] {
            settings.syntax = syntax;
            settings.command_paths = std::sync::Arc::new([("cargo".into(), path.into())].into());
            for (prefix, suffix) in [(" bu", "ild"), (" build --r", "elease")] {
                let input = format!("{executable}{prefix}");
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert(input.clone()), &settings);
                assert_eq!(
                    editor.view(&settings).completion.as_deref(),
                    Some(suffix),
                    "{input:?}"
                );
            }
        }
    }
}
