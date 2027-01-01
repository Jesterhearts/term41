//! Read-only views and queries for prompt-backed command blocks.

use std::collections::HashMap;
use std::time::Duration;

use super::PromptRef;
use super::command_duration_for_prompt;
#[cfg(test)]
use super::command_text_for_prompt;
use super::find_prompt_ref_for_screen_row;
use super::prompts_in_rows;
use super::rendered_row_info;
use super::rendered_row_matches_prompt;
use super::resolve_prompt_texts;
use super::untrusted_command_line_at;
use crate::CommandMeta;
use crate::Screen;
use crate::Viewport;
use crate::screen;

/// Where command text in a [`CommandBlockView`] came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandTextSource {
    /// Text was extracted from terminal cells.
    Observed,
    /// Text came from host-provided OSC metadata and should be treated as a
    /// lower-trust fallback.
    UntrustedMetadata,
}

/// Command text associated with a prompt-backed command block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandBlockCommand {
    pub text: String,
    pub source: CommandTextSource,
}

/// Coarse execution state for a prompt-backed command block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandBlockState {
    Editing,
    Running,
    Succeeded,
    Failed,
    Finished,
}

/// Read-only, derived view of a prompt-backed command block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandBlockView {
    pub prompt: PromptRef,
    pub command: Option<CommandBlockCommand>,
    pub output: Option<String>,
    pub command_and_output: Option<String>,
    pub duration: Option<Duration>,
    pub exit_status: Option<i32>,
    pub state: CommandBlockState,
}

/// Read-only, derived command-block stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandBlockDocument {
    pub blocks: Vec<CommandBlockView>,
}

/// Build a read-only derived view for the command block associated with a
/// rendered prompt. A stale reference returns an empty view.
pub fn command_block_view_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> CommandBlockView {
    let Some(info) = rendered_row_info(screen, prompt.rendered_row)
        .filter(|_| rendered_row_matches_prompt(screen, prompt))
    else {
        return CommandBlockView {
            prompt,
            command: None,
            output: None,
            command_and_output: None,
            duration: None,
            exit_status: None,
            state: CommandBlockState::Editing,
        };
    };
    let meta = prompt
        .active_abs_row
        .and_then(|prompt_abs| command_metas.get(&prompt_abs));
    let texts = resolve_prompt_texts(prompt, command_metas, screen, &info, false);
    let command = command_with_source(texts.command, prompt, command_metas);
    let archived = prompt.active_abs_row.is_none();
    let duration = command_duration_for_prompt(prompt, command_metas, screen);
    let exit_status = info.row.command_exit_status();
    let state = command_block_state(meta, exit_status, archived);

    CommandBlockView {
        prompt,
        command,
        output: texts.output,
        command_and_output: texts.combined,
        duration,
        exit_status,
        state,
    }
}

pub fn command_block_command_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<CommandBlockCommand> {
    let info = rendered_row_info(screen, prompt.rendered_row)
        .filter(|_| rendered_row_matches_prompt(screen, prompt))?;
    let texts = resolve_prompt_texts(prompt, command_metas, screen, &info, true);
    command_with_source(texts.command, prompt, command_metas)
}

fn command_with_source(
    observed: Option<String>,
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
) -> Option<CommandBlockCommand> {
    if let Some(text) = observed {
        return Some(CommandBlockCommand {
            text,
            source: CommandTextSource::Observed,
        });
    }
    let text = untrusted_command_line_at(prompt.active_abs_row?, command_metas)?;
    Some(CommandBlockCommand {
        text: text.to_owned(),
        source: CommandTextSource::UntrustedMetadata,
    })
}

fn command_block_state(
    meta: Option<&CommandMeta>,
    exit_status: Option<i32>,
    archived: bool,
) -> CommandBlockState {
    if meta.is_some_and(|meta| meta.started_at.is_some() && meta.finished_at.is_none()) {
        return CommandBlockState::Running;
    }
    match exit_status {
        Some(0) => CommandBlockState::Succeeded,
        Some(_) => CommandBlockState::Failed,
        None if archived || meta.is_some_and(|meta| meta.finished_at.is_some()) => {
            CommandBlockState::Finished
        }
        None => CommandBlockState::Editing,
    }
}

/// Build a read-only document of all prompt-backed command blocks in rendered
/// order.
pub fn command_block_document(
    screen: &Screen,
    command_metas: &HashMap<u64, CommandMeta>,
) -> CommandBlockDocument {
    let blocks = command_block_prompts(screen)
        .into_iter()
        .map(|prompt| command_block_view_for_prompt(prompt, command_metas, screen))
        .collect();
    CommandBlockDocument { blocks }
}

/// Find the command block for an exact prompt reference.
#[cfg(test)]
fn command_block_for_prompt(
    document: &CommandBlockDocument,
    prompt: PromptRef,
) -> Option<&CommandBlockView> {
    document.blocks.iter().find(|block| block.prompt == prompt)
}

/// Find the command block for the nearest prompt at or above a viewport row.
#[cfg(test)]
fn command_block_for_screen_row<'a>(
    document: &'a CommandBlockDocument,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
) -> Option<&'a CommandBlockView> {
    let prompt = find_prompt_ref_for_screen_row(screen, viewport, offset, screen_row)?;
    command_block_for_prompt(document, prompt)
}

/// Find the nearest matching command block before a rendered document row.
pub fn previous_command_block_matching(
    document: &CommandBlockDocument,
    rendered_top: u64,
    keep: impl Fn(&CommandBlockView) -> bool,
) -> Option<&CommandBlockView> {
    document
        .blocks
        .iter()
        .filter(|block| keep(block))
        .filter(|block| block.prompt.rendered_row < rendered_top)
        .max_by_key(|block| block.prompt.rendered_row)
}

/// Find the next command block after a rendered document row.
pub fn next_command_block_after(
    document: &CommandBlockDocument,
    rendered_top: u64,
) -> Option<&CommandBlockView> {
    document
        .blocks
        .iter()
        .find(|block| block.prompt.rendered_row > rendered_top)
}

fn command_block_prompts(screen: &Screen) -> Vec<PromptRef> {
    screen::completed_document_blocks(screen)
        .flat_map(|(base, block)| {
            prompts_in_rows(
                base,
                &block.grid.rows,
                screen::command_block_rendered_rows_len(block),
                None,
                u64::MAX,
            )
        })
        .chain(prompts_in_rows(
            screen::active_block_document_base(screen),
            &screen.grid.rows,
            screen::active_block_rendered_rows_len(screen),
            Some(screen.grid.total_popped as u64),
            u64::MAX,
        ))
        .collect()
}

/// Build a read-only derived command block view for the nearest prompt at or
/// above a viewport row.
pub fn command_block_view_for_screen_row(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
    command_metas: &HashMap<u64, CommandMeta>,
) -> Option<CommandBlockView> {
    let prompt = find_prompt_ref_for_screen_row(screen, viewport, offset, screen_row)?;
    Some(command_block_view_for_prompt(prompt, command_metas, screen))
}

#[cfg(test)]
mod tests {
    use super::CommandBlockState;
    use super::CommandTextSource;
    use super::PromptRef;
    use super::command_block_document;
    use super::command_block_for_prompt;
    use super::command_block_for_screen_row;
    use super::command_block_view_for_prompt;
    use super::command_block_view_for_screen_row;
    use super::next_command_block_after;
    use super::previous_command_block_matching;
    use crate::prompt::rerun_text_for_prompt;
    use crate::screen;
    use crate::test_support::TestTerm;

    #[test]
    fn verified_finish_updates_the_command_archived_by_an_earlier_prompt_hook() {
        for protocol in ["133", "633"] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            term.process(
                b"\x1b]133;A;term41=local;zsh=1\x07$ \x1b]133;B;term41=local\x07false\r\n\
                  \x1b]133;C;term41=local\x07out",
            );
            term.process(format!("\x1b]{protocol};D;0\x07\x1b]{protocol};A\x07").as_bytes());
            assert_eq!(term.effects.command_finished, None);
            term.resize(5, 8);
            term.process(b"\x1b]133;D;1;term41=local\x07\x1b]133;A;term41=local;zsh=2\x07$ \x1b]133;B;term41=local\x07");
            assert_eq!(
                term.effects.command_finished,
                Some(crate::CommandFinished {
                    exit_status: 1,
                    command: Some("false".into()),
                })
            );
            let doc = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
            assert_eq!(doc.blocks.len(), 2);
            assert_eq!(doc.blocks[0].state, CommandBlockState::Failed);
            assert_eq!(doc.blocks[0].exit_status, Some(1));
            assert_eq!(
                crate::prompt::navigation_prompt_rows(&term.pane.active, |exit| exit == Some(1))
                    .next(),
                Some(doc.blocks[0].prompt.rendered_row)
            );
            assert!(doc.blocks[0].duration.is_some());
            assert_eq!(doc.blocks[1].state, CommandBlockState::Editing);
        }
    }

    #[test]
    fn nested_shell_gets_its_own_result_during_hooked_output() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(
            b"\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07ssh host\r\n\
              \x1b]133;C;term41=local\x07welcome\r\n\
              \x1b]633;A\x07> \x1b]633;B\x07false\r\n\x1b]633;C\x07\x1b]633;D;1\x07",
        );
        let doc = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
        assert_eq!(doc.blocks.len(), 2);
        assert_eq!(doc.blocks[0].exit_status, None);
        assert_eq!(doc.blocks[0].duration, None);
        assert_eq!(doc.blocks[1].state, CommandBlockState::Failed);
        assert_eq!(term.effects.command_finished, None);
    }

    #[test]
    fn hook_boundaries_survive_other_integrations_and_screen_switches() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(
            b"\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07echo one\
                       \x1b]633;C\x07\r\n\x1b]133;C;term41=local\x07one",
        );
        let prompt = term.pane.metadata.current_prompt_row.unwrap();
        let start = term.pane.metadata.command_metas[&prompt]
            .started_at
            .unwrap();
        term.process(
            b"\x1b[?1049h\x1b[?1049l\x1b]633;B\x07\x1b]133;C\x07\x1b]633;D;1\x07\
                       \x1b]133;D;9;term41=wrong\x07\x1b]133;D;bad;term41=local\x07 two",
        );
        let running = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
        assert_eq!(running.blocks[0].state, CommandBlockState::Running);
        assert_eq!(
            term.pane.metadata.command_metas[&prompt].started_at,
            Some(start)
        );
        assert_eq!(term.effects.command_finished, None);
        term.process(b"\x1b]133;D;0;term41=local\x07");
        let end = term.pane.metadata.command_metas[&prompt]
            .finished_at
            .unwrap();
        assert_eq!(
            term.effects.command_finished.take(),
            Some(crate::CommandFinished {
                exit_status: 0,
                command: Some("echo one".into()),
            })
        );
        term.process(b"tail\x1b]633;C\x07\x1b]133;D;7\x07\x1b]133;B\x07");
        for archived in [false, true] {
            if archived {
                term.process(
                    b"\r\n\x1b]633;A\x07$ \x1b]633;B\x07next\r\n\x1b]633;C\x07out\x1b]633;D;1\x07",
                );
            }
            let doc = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
            let block = &doc.blocks[0];
            assert_eq!(block.duration, Some(end.duration_since(start)));
            assert_eq!(block.state, CommandBlockState::Succeeded);
            assert_eq!(block.output.as_deref(), Some("one two"));
            if archived {
                assert_eq!(doc.blocks[1].state, CommandBlockState::Failed);
            }
        }
    }

    #[test]
    fn command_finished_keeps_verified_command_across_overwrites_alt_screen_and_eviction() {
        let mut term = TestTerm::new(40, 4, 4, 16, 8);
        term.set_shell_prompt_token(Some("local"));
        term.process(
            b"\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07make all\r\n\
              \x1b]133;C;term41=local\x07",
        );
        // Overwrite the prompt row, switch through the alternate screen with a
        // finish marker there, and push the prompt out of scrollback.
        term.process(b"\x1b[H$ injected\x1b[?1049h\x1b]133;D;9;term41=local\x07\x1b[?1049l");
        assert_eq!(term.effects.command_finished, None);
        for line in 0..20 {
            term.process(format!("line {line}\r\n").as_bytes());
        }
        assert!(term.pane.metadata.command_metas.is_empty());
        term.process(b"\x1b]133;D;2;term41=local\x07");
        assert_eq!(
            term.effects.command_finished.take(),
            Some(crate::CommandFinished {
                exit_status: 2,
                command: Some("make all".into()),
            })
        );

        // Bracketed-paste-unsafe visible text is still verified for display.
        term.process(
            "\x1b]133;A;term41=local;bash=2\x07$ \
             \x1b]133;B;term41=local\x07\u{db}201~\r\n\x1b]133;C;term41=local\x07out\r\n\x1b]133;\
             D;0;term41=local\x07"
                .as_bytes(),
        );
        assert_eq!(
            term.effects.command_finished.take(),
            Some(crate::CommandFinished {
                exit_status: 0,
                command: Some("\u{db}201~".into()),
            })
        );
        let metas = &term.pane.metadata.command_metas;
        let prompt = command_block_document(&term.pane.active, metas)
            .blocks
            .last()
            .unwrap()
            .prompt;
        assert_eq!(
            rerun_text_for_prompt(prompt, metas, &term.pane.active),
            None
        );
    }

    #[test]
    fn command_finished_omits_unverified_hidden_blank_or_nested_commands() {
        for (name, sequence, expected_exit) in [
            (
                "unauthenticated prompt",
                "\x1b]133;A\x07$ \x1b]133;B\x07echo \
                 raw\r\n\x1b]133;C;term41=local\x07\x1b]133;D;0;term41=local\x07",
                0,
            ),
            (
                "unauthenticated start",
                "\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07echo \
                 raw\r\n\x1b]133;C\x07\x1b]133;D;0;term41=local\x07",
                0,
            ),
            (
                "untrusted osc 633 E metadata",
                concat!(
                    "\x1b]133;A;term41=local;bash=1\x07$ ",
                    "\x1b]133;B;term41=local\x07",
                    "\x1b]633;E;echo\\x20fake\x07",
                    "\x1b]133;C;term41=local\x07",
                    "\x1b]133;D;0;term41=local\x07",
                ),
                0,
            ),
            (
                "hidden cells",
                "\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07echo \
                 \x1b[8msecret\x1b[28m\r\n\x1b]133;C;term41=local\x07\x1b]133;D;0;term41=local\x07",
                0,
            ),
            (
                "blank command",
                "\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07   \
                 \r\n\x1b]133;C;term41=local\x07\x1b]133;D;0;term41=local\x07",
                0,
            ),
            (
                "nested unauthenticated prompt during output",
                "\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07ssh \
                 host\r\n\x1b]133;C;term41=local\x07\x1b]633;A\x07> \x1b]633;B\x07evil \
                 remote\r\n\x1b]633;C\x07\x1b]133;D;255;term41=local\x07",
                255,
            ),
        ] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            term.process(sequence.as_bytes());
            assert_eq!(
                term.effects.command_finished,
                Some(crate::CommandFinished {
                    exit_status: expected_exit,
                    command: None,
                }),
                "{name}"
            );
        }

        // An unprompted execution after a verified finish must not reuse the
        // previous command.
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(
            b"\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07first\r\n\
              \x1b]133;C;term41=local\x07\x1b]133;D;0;term41=local\x07",
        );
        assert_eq!(
            term.effects.command_finished.take(),
            Some(crate::CommandFinished {
                exit_status: 0,
                command: Some("first".into()),
            })
        );
        term.process(b"\x1b]133;C;term41=local\x07out\x1b]133;D;4;term41=local\x07");
        assert_eq!(
            term.effects.command_finished.take(),
            Some(crate::CommandFinished {
                exit_status: 4,
                command: None,
            })
        );
    }

    #[test]
    fn navigation_and_blocks_agree_on_verified_results_before_and_after_archiving() {
        for (start, finish, expected) in [
            ("133;B;term41=local", "133;D;0;term41=local", Some(0)),
            ("133;B;term41=local", "133;D;7;term41=local", Some(7)),
            ("133;B;term41=local", "133;D;0", None),
            ("633;B", "633;D;0", Some(99)),
        ] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            term.process(
                format!(
                    "\x1b]133;A\x07$ \x1b]{start}\x07echo \
                     hello\r\n\x1b]133;C\x07hello\r\n\x1b]{finish}\x07\x1b]633;D;99\x07"
                )
                .as_bytes(),
            );
            for archived in [false, true] {
                if archived {
                    term.process(b"\x1b]133;A\x07$ next");
                    term.resize(8, 8);
                }
                let doc =
                    command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
                let block = &doc.blocks[0];
                assert_eq!(block.prompt.active_abs_row.is_none(), archived);
                assert_eq!(block.exit_status, expected);
                let mut matches =
                    crate::prompt::navigation_prompt_rows(&term.pane.active, |status| {
                        status == expected
                    });
                assert_eq!(matches.next(), Some(block.prompt.rendered_row));
            }
        }
    }

    #[test]
    fn rerun_requires_authenticated_visible_cells_even_with_metadata() {
        for (marker, cells, expected) in [
            ("133;B", "echo", None),
            ("633;B", "echo", None),
            ("133;B;term41=wrong", "echo", None),
            ("133;B;term41=local", "", None),
            ("133;B;term41=local", "\u{db}201~", None),
            ("133;B;term41=local", "echo \x1b[8msecret\x1b[28m", None),
            ("133;B;term41=local", " echo ok ", Some(" echo ok ")),
        ] {
            let mut term = TestTerm::new(8, 5, 100, 16, 8);
            term.set_shell_prompt_token(Some("local"));
            term.process(
                format!("\x1b]133;A\x07$ \x1b]{marker}\x07{cells}\x1b]633;E;other\x07").as_bytes(),
            );
            let metas = &term.pane.metadata.command_metas;
            let prompt = command_block_document(&term.pane.active, metas).blocks[0].prompt;
            assert_eq!(
                rerun_text_for_prompt(prompt, metas, &term.pane.active).as_deref(),
                expected,
                "{marker}: {cells:?}"
            );
            term.process(b"\r\n\x1b]133;C\x07\x1b[H$ injected");
            let metas = &term.pane.metadata.command_metas;
            let prompt = command_block_document(&term.pane.active, metas).blocks[0].prompt;
            assert_eq!(
                rerun_text_for_prompt(prompt, metas, &term.pane.active).as_deref(),
                expected,
                "{marker}: {cells:?} after overwrite",
            );
        }
    }

    #[test]
    fn main_screen_output_cannot_replace_the_gutter_command() {
        for (command, overwrite, authenticated) in [
            (
                "top -o %MEM",
                "\x1b[Htop - 22:54:36 up  2:25,  1 user,  load average: 4.26, 4.39, 4.74\x1b[K\r\n",
                true,
            ),
            ("echo original", "\x1b[H$ echo replacement\x1b[K\r\n", true),
            ("echo original", "\x1b[H$ echo replacement\x1b[K\r\n", false),
        ] {
            let mut term = TestTerm::new(80, 6, 100, 16, 8);
            term.set_shell_prompt_token(Some("local"));
            let marker = if authenticated { "B;term41=local" } else { "B" };
            term.process(
                format!("\x1b]133;A\x07$ \x1b]133;{marker}\x07{command}\x1b]133;C\x07").as_bytes(),
            );
            term.process(overwrite.as_bytes());
            for archived in [false, true] {
                if archived {
                    term.process(b"\x1b]133;A\x07$ next");
                }
                let metas = &term.pane.metadata.command_metas;
                let prompt = command_block_document(&term.pane.active, metas).blocks[0].prompt;
                assert_eq!(prompt.active_abs_row.is_none(), archived);
                let view = command_block_view_for_prompt(prompt, metas, &term.pane.active);
                assert_eq!(
                    view.command,
                    Some(super::CommandBlockCommand {
                        text: command.to_owned(),
                        source: CommandTextSource::Observed,
                    })
                );
                assert_eq!(
                    super::command_text_for_prompt(prompt, metas, &term.pane.active).as_deref(),
                    Some(command)
                );
                assert_eq!(
                    rerun_text_for_prompt(prompt, metas, &term.pane.active).as_deref(),
                    authenticated.then_some(command)
                );
                let combined = view.command_and_output.as_deref().unwrap();
                assert!(combined.starts_with(command), "{combined:?}");
                assert_eq!(
                    super::super::command_and_output_text_for_prompt(
                        prompt,
                        metas,
                        &term.pane.active
                    )
                    .as_deref(),
                    Some(combined),
                );
                let mut selection = None;
                super::super::select_command_for_prompt(
                    &mut selection,
                    prompt,
                    metas,
                    &term.pane.active,
                );
                assert!(selection.is_none());
            }
        }
    }

    #[test]
    fn rewriting_prompt_decoration_keeps_command_cells_selectable() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07echo original\x1b]133;C\x07\x1b[H#");
        let metas = &term.pane.metadata.command_metas;
        let prompt = command_block_document(&term.pane.active, metas).blocks[0].prompt;
        let mut selection = None;
        super::super::select_command_for_prompt(&mut selection, prompt, metas, &term.pane.active);
        assert_eq!(
            crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
            Some("echo original"),
        );
    }

    #[test]
    fn unprompted_execution_keeps_the_previous_snapshot_when_archived() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07echo original\r\n\x1b]133;C;term41=local\x07output\r\n\x1b]133;D;0;term41=local\x07");
        term.process(b"\x1b]133;C;term41=local\x07unprompted\r\n");
        assert!(term.pane.metadata.current_prompt_row.is_none());
        term.process(b"\x1b]133;A\x07$ next");
        let metas = &term.pane.metadata.command_metas;
        let view = &command_block_document(&term.pane.active, metas).blocks[0];
        assert!(view.prompt.active_abs_row.is_none());
        assert!(view.duration.is_some());
        assert_eq!(
            rerun_text_for_prompt(view.prompt, metas, &term.pane.active).as_deref(),
            Some("echo original"),
        );
    }

    #[test]
    fn rerun_trust_stays_with_the_archived_prompt_after_reflow() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07echo hello\r\n\x1b]133;C\x07\x1b[8mhidden output\x1b[0m\r\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07other");
        term.resize(8, 8);
        let metas = &term.pane.metadata.command_metas;
        let doc = command_block_document(&term.pane.active, metas);
        assert_eq!(doc.blocks[0].prompt.active_abs_row, None);
        assert_eq!(
            rerun_text_for_prompt(doc.blocks[0].prompt, metas, &term.pane.active).as_deref(),
            Some("echo hello")
        );
        assert_eq!(
            rerun_text_for_prompt(doc.blocks[1].prompt, metas, &term.pane.active),
            None
        );
    }

    #[test]
    fn command_block_view_prefers_observed_command_text() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b]633;A\x07");
        term.process(b"$ ");
        term.process(b"\x1b]633;B\x07");
        term.process(b"cargo test");
        term.process(b"\x1b]633;E;cargo\\x20metadata\x07");

        let view = command_block_view_for_prompt(
            PromptRef {
                rendered_row: 0,
                active_abs_row: Some(0),
            },
            &term.pane.metadata.command_metas,
            &term.pane.active,
        );

        let command = view.command.expect("command text");
        assert_eq!(command.text, "cargo test");
        assert_eq!(command.source, CommandTextSource::Observed);
        assert_eq!(view.state, CommandBlockState::Editing);
    }

    #[test]
    fn command_block_view_falls_back_to_untrusted_metadata() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b]633;A\x07");
        term.process(b"\x1b]633;E;cargo\\x20test\x07");

        let view = command_block_view_for_prompt(
            PromptRef {
                rendered_row: 0,
                active_abs_row: Some(0),
            },
            &term.pane.metadata.command_metas,
            &term.pane.active,
        );

        let command = view.command.expect("command text");
        assert_eq!(command.text, "cargo test");
        assert_eq!(command.source, CommandTextSource::UntrustedMetadata);
    }

    #[test]
    fn command_block_view_exposes_completed_block_output_and_exit_status() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07ab\n\x1b]133;C\x07out0\n\x1b]133;D;1\x07");
        term.process(b"\x1b]133;A\x07$ next");
        let offset = screen::rendered_scrollback_len(&term.pane.active, &term.inner.pane.viewport);
        term.set_viewport_offset(offset);
        let view = command_block_view_for_screen_row(
            &term.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            1,
            &term.pane.metadata.command_metas,
        )
        .expect("completed block prompt");

        assert_eq!(
            view.command.as_ref().map(|command| command.text.as_str()),
            Some("ab")
        );
        assert_eq!(view.output.as_deref(), Some("out0"));
        assert_eq!(view.command_and_output.as_deref(), Some("ab\nout0"));
        assert_eq!(view.exit_status, Some(1));
        assert_eq!(view.state, CommandBlockState::Failed);
        assert!(view.duration.is_some());
    }

    #[test]
    fn shared_command_block_text_keeps_copy_boundaries_after_archive_reflow() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.process(
            "\x1b]133;A\x07$ \x1b]133;B\x07abcdef\x1b]133;C\x07output\r\n界 \
             tail\r\n\x1b]133;D;0\x07"
                .as_bytes(),
        );
        term.process(b"\x1b]133;A\x07$ next");

        for width in [20, 8] {
            term.resize(width, 8);
            let document =
                command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
            let archived = &document.blocks[0];
            assert_eq!(archived.prompt.active_abs_row, None);
            assert_eq!(archived.command.as_ref().unwrap().text, "abcdef");
            assert_eq!(archived.output.as_deref(), Some("output\n界 tail"));
            assert_eq!(
                archived.command_and_output.as_deref(),
                Some("abcdefoutput\n界 tail")
            );
        }
    }

    #[test]
    fn stale_live_prompt_ref_does_not_use_archived_status_or_new_metadata() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out");
        let stale = command_block_document(&term.pane.active, &term.pane.metadata.command_metas)
            .blocks[0]
            .prompt;
        term.process(b"\r\n\x1b]133;D;9\x07\x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07");
        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
        assert_eq!(document.blocks[0].exit_status, Some(9));
        assert_eq!(document.blocks[1].state, CommandBlockState::Running);
        assert_eq!(
            document.blocks[1].prompt.active_abs_row,
            stale.active_abs_row
        );

        let view = command_block_view_for_prompt(
            stale,
            &term.pane.metadata.command_metas,
            &term.pane.active,
        );

        assert_eq!(view.exit_status, None);
        assert_eq!(view.duration, None);
        assert_eq!(view.state, CommandBlockState::Editing);
        assert_eq!(view.command, None);
        assert_eq!(view.output, None);
        assert_eq!(view.command_and_output, None);
    }

    #[test]
    fn archived_command_without_a_finish_marker_has_unknown_status() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out");
        assert_eq!(
            command_block_document(&term.pane.active, &term.pane.metadata.command_metas).blocks[0]
                .state,
            CommandBlockState::Running
        );

        term.process(b"\r\n\x1b]133;A\x07$ ");

        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
        let archived = &document.blocks[0];
        assert_eq!(archived.prompt.active_abs_row, None);
        assert_eq!(archived.output.as_deref(), Some("out"));
        assert_eq!(archived.exit_status, None);
        assert_eq!(archived.duration, None);
        assert_eq!(archived.state, CommandBlockState::Finished);
        assert_eq!(document.blocks[1].state, CommandBlockState::Editing);
    }

    #[test]
    fn command_block_document_lists_completed_and_active_blocks() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\n\x1b]133;C\x07out\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07two");

        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);

        assert_eq!(document.blocks.len(), 2);
        assert_eq!(
            document.blocks[0]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("one")
        );
        assert_eq!(document.blocks[0].exit_status, Some(0));
        assert_eq!(document.blocks[0].state, CommandBlockState::Succeeded);
        assert_eq!(document.blocks[0].prompt.active_abs_row, None);

        assert_eq!(
            document.blocks[1]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("two")
        );
        assert_eq!(document.blocks[1].exit_status, None);
        assert_eq!(document.blocks[1].state, CommandBlockState::Editing);
        assert!(document.blocks[1].prompt.active_abs_row.is_some());
        assert!(document.blocks[0].prompt.rendered_row < document.blocks[1].prompt.rendered_row);
    }

    #[test]
    fn command_block_document_keeps_wrapped_running_command_in_active_block() {
        let mut term = TestTerm::new(8, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\n\x1b]133;C\x07out\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\n\x1b]133;C\x07");

        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);

        assert_eq!(document.blocks.len(), 2);
        assert_eq!(
            document.blocks[0]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("one")
        );
        assert_eq!(
            document.blocks[1]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("abcdefghijk")
        );
        assert_eq!(document.blocks[1].state, CommandBlockState::Running);
        assert_eq!(document.blocks[1].prompt.active_abs_row, Some(0));
        assert!(document.blocks[0].prompt.rendered_row < document.blocks[1].prompt.rendered_row);
    }

    #[test]
    fn command_blocks_keep_the_last_hard_broken_command_line() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n-l\x1b]133;C\x07");
        let command = |term: &TestTerm| {
            command_block_document(&term.pane.active, &term.pane.metadata.command_metas).blocks[0]
                .command
                .as_ref()
                .unwrap()
                .text
                .clone()
        };
        assert_eq!(command(&term), "ls\n-l");
        term.process(b"\r\noutput\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        assert_eq!(command(&term), "ls\n-l");
    }

    #[test]
    fn command_block_document_tracks_active_command_rows_after_resize_wrap() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\n\x1b]133;C\x07running");

        term.resize(8, 6);
        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);

        assert_eq!(document.blocks.len(), 2);
        assert_eq!(
            document.blocks[1]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("abcdefghijk")
        );
        assert_eq!(document.blocks[1].output.as_deref(), Some("running"));
        assert_eq!(document.blocks[1].state, CommandBlockState::Running);
    }

    #[test]
    fn command_block_document_tracks_command_start_that_reflows_to_continuation_row() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07prompt: \x1b]133;B\x07abcdef");

        term.resize(7, 6);
        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);

        assert_eq!(document.blocks.len(), 1);
        assert_eq!(
            document.blocks[0]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("abcdef")
        );
    }

    #[test]
    fn command_block_document_tracks_output_start_that_reflows_to_continuation_row() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdef\x1b]133;C\x07output");

        term.resize(8, 6);
        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);

        assert_eq!(document.blocks.len(), 1);
        assert_eq!(
            document.blocks[0]
                .command
                .as_ref()
                .map(|command| command.text.as_str()),
            Some("abcdef")
        );
        assert_eq!(document.blocks[0].output.as_deref(), Some("output"));
        assert_eq!(
            document.blocks[0].command_and_output.as_deref(),
            Some("abcdefoutput")
        );
    }

    #[test]
    fn command_block_queries_find_blocks_by_prompt_screen_row_and_position() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\n\x1b]133;C\x07out\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07two");
        let offset = screen::rendered_scrollback_len(&term.pane.active, &term.inner.pane.viewport);
        term.set_viewport_offset(offset);

        let document = command_block_document(&term.pane.active, &term.pane.metadata.command_metas);
        let first = &document.blocks[0];
        let second = &document.blocks[1];

        assert_eq!(
            command_block_for_prompt(&document, first.prompt).map(|block| block.prompt),
            Some(first.prompt)
        );
        assert_eq!(
            command_block_for_screen_row(
                &document,
                &term.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                0
            )
            .map(|block| block.prompt),
            Some(first.prompt)
        );
        assert_eq!(
            previous_command_block_matching(&document, second.prompt.rendered_row, |block| {
                block.state == CommandBlockState::Succeeded
            })
            .map(|block| block.prompt),
            Some(first.prompt)
        );
        assert_eq!(
            next_command_block_after(&document, first.prompt.rendered_row)
                .map(|block| block.prompt),
            Some(second.prompt)
        );
    }
}
