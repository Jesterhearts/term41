use osc41::directory;
use osc41::directory::DirectoryAction;
use utils41::Instant;

use super::split_osc;
use crate::ClientView;
use crate::CommandFinished;
use crate::CommandMeta;
use crate::CommandMetas;
use crate::PaneCore;
use crate::Row;
use crate::ShellIntegrationPhase;
use crate::TerminalEffects;
use crate::hex;
use crate::prompt::trust::MarkerObservation;
use crate::prompt::trust::ShellTransition;
use crate::screen::Screen;
use crate::screen::grid::Viewport;
use crate::snapshot_dirty::DirtyHint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellIntegrationAction {
    PromptStart,
    CommandStart,
    OutputStart,
    CommandFinished { exit: Option<i32> },
}

pub(crate) enum ShellMarker<'a> {
    Lifecycle {
        hook: bool,
        action: ShellIntegrationAction,
        token: &'a [u8],
        args: &'a [u8],
    },
    Metadata {
        history: bool,
        token: &'a [u8],
        value: &'a [u8],
    },
    RightPrompt {
        edge: &'a [u8],
        token: &'a [u8],
    },
    SetDirectory(DirectoryAction),
    SetCommandLine(String),
    Unsupported,
}

impl std::fmt::Debug for ShellMarker<'_> {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        // Hook markers may carry a token or command history.
        f.write_str("ShellMarker")
    }
}

pub(crate) enum ShellAction<'a> {
    Ready(ShellMarker<'a>),
    Decode(VscodeMetadata<'a>),
}

pub(crate) enum VscodeMetadata<'a> {
    Directory(&'a [u8]),
    CommandLine(&'a [u8]),
}

pub(crate) struct VscodeMetadataRevision {
    instance_id: u64,
    shell: u64,
    directory: u64,
    current_directory: Option<std::sync::Arc<std::path::Path>>,
    prompt_row: Option<u64>,
    command_meta: Option<crate::CommandMeta>,
}

impl VscodeMetadataRevision {
    pub(crate) fn capture(pane: &PaneCore) -> Self {
        let metadata = &pane.metadata;
        Self {
            instance_id: metadata.instance_id,
            shell: metadata.shell_revision,
            directory: metadata.directory_revision,
            current_directory: metadata.current_directory.clone(),
            prompt_row: metadata.current_prompt_row,
            command_meta: metadata
                .current_prompt_row
                .and_then(|row| metadata.command_metas.get(&row).cloned()),
        }
    }

    pub(crate) fn accepts_marker(
        &self,
        pane: &PaneCore,
        marker: &ShellMarker<'_>,
    ) -> bool {
        match marker {
            ShellMarker::SetDirectory(_) => self.accepts_directory(pane),
            ShellMarker::SetCommandLine(_) => self.accepts_command_line(pane),
            _ => true,
        }
    }

    fn same_shell(
        &self,
        pane: &PaneCore,
    ) -> bool {
        self.instance_id == pane.metadata.instance_id && self.shell == pane.metadata.shell_revision
    }

    fn accepts_directory(
        &self,
        pane: &PaneCore,
    ) -> bool {
        self.same_shell(pane)
            && self.directory == pane.metadata.directory_revision
            && self.current_directory == pane.metadata.current_directory
    }

    fn accepts_command_line(
        &self,
        pane: &PaneCore,
    ) -> bool {
        let metadata = &pane.metadata;
        self.same_shell(pane)
            && self.prompt_row == metadata.current_prompt_row
            && self.command_meta.as_ref()
                == self
                    .prompt_row
                    .and_then(|row| metadata.command_metas.get(&row))
    }
}

impl VscodeMetadata<'_> {
    pub(crate) fn is_current(
        &self,
        pane: &PaneCore,
        revision: &VscodeMetadataRevision,
    ) -> bool {
        match self {
            Self::Directory(_) => revision.accepts_directory(pane),
            Self::CommandLine(_) => revision.accepts_command_line(pane),
        }
    }

    pub(crate) fn decode(self) -> ShellMarker<'static> {
        match self {
            Self::Directory(value) => {
                decode_osc_633_directory(value).map(ShellMarker::SetDirectory)
            }
            Self::CommandLine(value) => {
                decode_osc_633_command_line(value).map(ShellMarker::SetCommandLine)
            }
        }
        .unwrap_or(ShellMarker::Unsupported)
    }
}

fn classify_vscode_metadata(metadata: VscodeMetadata<'_>) -> ShellAction<'_> {
    let len = match metadata {
        VscodeMetadata::Directory(value) | VscodeMetadata::CommandLine(value) => value.len(),
    };
    if len > super::OFF_LOCK_THRESHOLD {
        ShellAction::Decode(metadata)
    } else {
        ShellAction::Ready(metadata.decode())
    }
}

pub(crate) fn classify_shell_marker(bytes: &[u8]) -> Option<ShellAction<'_>> {
    let (hook, rest) = match bytes {
        b"133" => (true, &[][..]),
        b"633" => (false, &[][..]),
        [b'1', b'3', b'3', b';', rest @ ..] => (true, rest),
        [b'6', b'3', b'3', b';', rest @ ..] => (false, rest),
        _ => return None,
    };
    let (kind, args) = split_osc(rest);
    let lifecycle = |action, token, args| ShellMarker::Lifecycle {
        hook,
        action,
        token,
        args,
    };
    use ShellIntegrationAction::CommandFinished;
    use ShellIntegrationAction::CommandStart;
    use ShellIntegrationAction::OutputStart;
    use ShellIntegrationAction::PromptStart;
    let marker = match kind {
        b"A" | b"C" => {
            let (token, args) = if hook {
                split_osc(args)
            } else {
                (&[][..], &[][..])
            };
            lifecycle(
                if kind == b"A" {
                    PromptStart
                } else {
                    OutputStart
                },
                token,
                args,
            )
        }
        b"B" => lifecycle(CommandStart, args, &[]),
        b"D" => {
            let (exit, auth) = split_osc(args);
            let (token, policy) = if hook {
                split_osc(auth)
            } else {
                (&[][..], &[][..])
            };
            lifecycle(
                CommandFinished {
                    exit: parse_exit_status(exit),
                },
                token,
                policy,
            )
        }
        b"P" | b"H" if hook => {
            let (token, value) = split_osc(args);
            ShellMarker::Metadata {
                history: kind == b"H",
                token,
                value,
            }
        }
        b"R" if hook && rest.starts_with(b"R;") => {
            let (edge, token) = split_osc(args);
            ShellMarker::RightPrompt { edge, token }
        }
        b"P" if !hook => {
            let (property, _) = split_osc(args);
            if let Some(value) = property.strip_prefix(b"Cwd=") {
                return Some(classify_vscode_metadata(VscodeMetadata::Directory(value)));
            }
            ShellMarker::Unsupported
        }
        b"E" if !hook => {
            let (value, _) = split_osc(args);
            return Some(classify_vscode_metadata(VscodeMetadata::CommandLine(value)));
        }
        _ => ShellMarker::Unsupported,
    };
    Some(ShellAction::Ready(marker))
}

#[cfg(test)]
pub(crate) fn parse_shell_marker(bytes: &[u8]) -> Option<ShellMarker<'_>> {
    classify_shell_marker(bytes).map(|action| match action {
        ShellAction::Ready(marker) => marker,
        ShellAction::Decode(metadata) => metadata.decode(),
    })
}

pub(crate) fn advance(
    pane: &mut PaneCore,
    marker: &ShellMarker<'_>,
) -> ShellTransition {
    let cursor = (matches!(marker, ShellMarker::RightPrompt { .. }) && pane.trusted_shell_prompt())
        .then(|| {
            (
                current_absolute_row(&pane.active, &pane.viewport),
                pane.active.cursor.col,
            )
        });
    pane.shell_prompt_trust
        .advance(marker, &pane.metadata, pane.active.is_alternate, cursor)
}

pub(crate) fn apply_transition(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    marker: ShellMarker<'_>,
    transition: ShellTransition,
    effects: &mut TerminalEffects,
) -> DirtyHint {
    effects.input_context_changed |= transition.executed_prompt_changed;
    if let Some(right_prompt) = transition.right_prompt {
        effects.input_context_changed |= matches!(marker, ShellMarker::RightPrompt { .. })
            && pane.metadata.right_prompt.bounds() != right_prompt.bounds();
        pane.metadata.right_prompt = right_prompt;
    }
    if !matches!(transition.observation, MarkerObservation::Ignore)
        && matches!(marker, ShellMarker::Lifecycle { .. })
    {
        pane.metadata.shell_revision += 1;
    }
    match transition.observation {
        MarkerObservation::Ignore => return DirtyHint::NONE,
        MarkerObservation::Apply => {}
        MarkerObservation::ArchivedFinish {
            id,
            exit,
            started,
            command,
        } => {
            effects.command_finished = Some(CommandFinished {
                exit_status: exit,
                command,
            });
            pane.active
                .archive
                .finish_last_prompt(id, exit, started.elapsed());
            return DirtyHint::MARKS;
        }
        MarkerObservation::UnpromptedOutputStart => pane.metadata.current_prompt_row = None,
        MarkerObservation::AuthenticatedFinish { exit, command } => {
            effects.command_finished = Some(CommandFinished {
                exit_status: exit,
                command,
            });
            record_authenticated_finish(&mut pane.active, pane.metadata.current_prompt_row, exit);
        }
    }
    match marker {
        ShellMarker::Lifecycle { action, .. } => apply_lifecycle(pane, views, action),
        ShellMarker::SetDirectory(action) => super::apply_directory(&mut pane.metadata, action),
        ShellMarker::SetCommandLine(command) if !pane.active.is_alternate => {
            pane.metadata.shell_revision += 1;
            apply_command_line_metadata(
                command,
                pane.metadata.current_prompt_row,
                &mut pane.metadata.command_metas,
            );
        }
        _ => {}
    }
    DirtyHint::SCREEN
}

/// Record the verified status separately from the raw shell report.
/// Later unauthenticated D markers must not recolor a completed prompt.
fn record_authenticated_finish(
    screen: &mut Screen,
    prompt: Option<u64>,
    exit: i32,
) {
    if let Some(local) = prompt.and_then(|abs| absolute_to_local(screen, abs)) {
        screen.grid.rows.edit_shell_marks(local, |row| {
            if let Some(prompt) = &mut row.marks.authenticated_prompt {
                prompt.exit_status = Some(exit);
            }
        });
    }
}

fn apply_lifecycle(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    action: ShellIntegrationAction,
) {
    if pane.active.is_alternate {
        return;
    }
    if matches!(
        action,
        ShellIntegrationAction::PromptStart | ShellIntegrationAction::CommandFinished { .. }
    ) {
        super::pointer::reset_main(&mut pane.modes);
    }
    let mut grid_replaced = false;
    let mut selection_changed = false;
    {
        let PaneCore {
            active: screen,
            viewport,
            shell_prompt_trust: trust,
            metadata,
            modes,
            kitty_keyboard,
            activity,
            ..
        } = pane;
        let crate::TerminalMetadata {
            current_prompt_row,
            shell_integration_phase,
            command_metas,
            ..
        } = metadata;
        match action {
            ShellIntegrationAction::PromptStart => {
                if trust.new_hook_prompt() {
                    modes.keyboard_locked = false;
                    kitty_keyboard.clear_main_stack();
                    activity.clear_transient_activity();
                } else if !trust.config.uses_hook_prompt_starts {
                    activity.clear_transient_activity();
                }
                let previous = crate::prompt::prompt_row_for_archive(screen, *current_prompt_row)
                    .and_then(|row| {
                        let meta = command_metas.get_mut(&row)?;
                        Some(crate::screen::CommandBlockCompletion {
                            finished: meta
                                .finished_row
                                .map(|row| (row, meta.finished_col.unwrap_or(0))),
                            duration: meta
                                .finished_at
                                .zip(meta.started_at)
                                .map(|(end, start)| end.duration_since(start)),
                            observed: Some((row, &mut meta.observed_command)),
                        })
                    });
                let active_base = crate::screen::active_block_document_base(screen);
                let popped = screen.grid.total_popped as u64;
                let transition = crate::screen::start_command_block(screen, viewport, previous);
                if !matches!(transition, crate::screen::CommandBlockTransition::Unchanged) {
                    grid_replaced = true;
                    for view in views.iter_mut() {
                        selection_changed |=
                            view.apply_command_block_transition(transition, active_base, popped);
                    }
                    command_metas.clear();
                }
                if matches!(
                    transition,
                    crate::screen::CommandBlockTransition::Archived {
                        trimmed_blocks: true,
                        ..
                    }
                ) {
                    let max_offset = crate::screen::rendered_scrollback_len(screen, viewport);
                    for view in views.iter_mut() {
                        if view.viewport_offset != 0 {
                            view.viewport_offset = view.viewport_offset.min(max_offset);
                        }
                    }
                }
                let abs = mark_current_row(screen, viewport, |row| {
                    row.clear_shell_marks();
                    row.marks.prompt_start = true;
                });
                *current_prompt_row = Some(abs);
                *shell_integration_phase = ShellIntegrationPhase::Prompt;
                command_metas.insert(abs, CommandMeta::new());
            }
            ShellIntegrationAction::CommandStart => {
                if current_prompt_row
                    .and_then(|row| command_metas.get(&row))
                    .is_some_and(|meta| meta.observed_command.is_some())
                {
                    // A later B cannot reclassify application output as input.
                    return;
                }
                *shell_integration_phase = ShellIntegrationPhase::Command;
                // Prompt end / command start. Record the cursor column so
                // "select command" can skip the prompt decoration.
                if let Some(prompt_abs) = *current_prompt_row {
                    if let Some(local) = absolute_to_local(screen, prompt_abs) {
                        screen.grid.rows.edit_shell_marks(local, |row| {
                            row.marks.authenticated_prompt = trust.draft.authenticated.then_some(
                                crate::screen::row::AuthenticatedPrompt {
                                    id: trust.config.prompt_id,
                                    exit_status: None,
                                },
                            );
                        });
                    }
                    let command_col = screen.cursor.col;
                    let abs = mark_current_row(screen, viewport, |row| {
                        row.marks.command_start_col = Some(command_col);
                    });
                    if let Some(meta) = command_metas.get_mut(&prompt_abs) {
                        meta.command_col = Some(command_col);
                        meta.command_row = Some(abs);
                    }
                }
            }
            ShellIntegrationAction::OutputStart => {
                let output = crate::prompt::TextPoint {
                    row: current_absolute_row(screen, viewport),
                    col: screen.cursor.col,
                };
                if let Some(prompt_abs) = *current_prompt_row
                    && let Some(meta) = command_metas.get_mut(&prompt_abs)
                    && meta.observed_command.is_none()
                {
                    meta.observed_command = Some(crate::prompt::capture_observed_command(
                        screen, prompt_abs, output,
                    ));
                }
                if let Some(prompt_id) = trust.running_prompt_id() {
                    let verified_command = (*current_prompt_row).and_then(|prompt_abs| {
                        let local = absolute_to_local(screen, prompt_abs)?;
                        let prompt = screen.grid.rows[local].marks.authenticated_prompt?;
                        (prompt.id == prompt_id).then_some(())?;
                        command_metas
                            .get(&prompt_abs)?
                            .observed_command
                            .as_ref()?
                            .verified_text()
                            .map(str::to_owned)
                    });
                    trust.set_running_command(verified_command);
                }
                *shell_integration_phase = ShellIntegrationPhase::Output;
                // An ordinary C can precede the hook. Archived text extraction
                // finds the first marked row, so retire the superseded mark.
                if trust.replaces_output_start()
                    && let Some(previous) =
                        current_prompt_row.and_then(|abs| command_metas.get(&abs))
                    && let Some(local) = previous
                        .output_row
                        .and_then(|abs| absolute_to_local(screen, abs))
                {
                    screen.grid.rows.edit_shell_marks(local, |row| {
                        row.marks.output_start = false;
                        row.marks.output_start_col = None;
                    });
                }
                let output_col = screen.cursor.col;
                let abs = mark_current_row(screen, viewport, |row| {
                    row.marks.output_start = true;
                    row.marks.output_start_col = Some(output_col);
                });
                if let Some(prompt_abs) = *current_prompt_row
                    && let Some(meta) = command_metas.get_mut(&prompt_abs)
                {
                    meta.output_row = Some(abs);
                    meta.output_col = Some(output_col);
                    meta.started_at = Some(Instant::now());
                }
            }
            ShellIntegrationAction::CommandFinished { exit } => {
                if let Some(abs) = *current_prompt_row
                    && let Some(local) = absolute_to_local(screen, abs)
                {
                    screen.grid.rows.edit_shell_marks(local, |row| {
                        row.marks.exit_status = Some(exit.unwrap_or(0))
                    });
                }
                if trust.awaiting_hook_finish() {
                    return;
                }
                *shell_integration_phase = ShellIntegrationPhase::Finished;
                if let Some(prompt_abs) = *current_prompt_row
                    && let Some(meta) = command_metas.get_mut(&prompt_abs)
                {
                    meta.finished_row = Some(current_absolute_row(screen, viewport));
                    meta.finished_col = Some(screen.cursor.col);
                    meta.finished_at = Some(Instant::now());
                }
            }
        }
    }
    if grid_replaced || selection_changed {
        pane.sync_view_tracking(views);
    }
    crate::prompt::refresh_command_cell_watch(&mut pane.active, &pane.metadata);
}

pub(crate) fn update_selection_after_prompt(
    selection: &mut Option<crate::selection::Selection>,
    transition: crate::screen::CommandBlockTransition,
    active_base: u64,
    popped: u64,
) -> bool {
    let Some(current) = selection.as_mut() else {
        return false;
    };
    let active_origin = active_base - popped;
    let end = current.ordered().1.row.max(current.origin.row);
    let touches_evicted_active = [current.anchor.row, current.head.row, current.origin.row]
        .into_iter()
        .any(|row| (active_origin..active_base).contains(&row));
    use crate::screen::CommandBlockTransition;
    match transition {
        CommandBlockTransition::Reset if end >= active_origin => {
            *selection = None;
            true
        }
        CommandBlockTransition::Archived { .. } if touches_evicted_active => {
            *selection = None;
            true
        }
        CommandBlockTransition::Archived { rows, .. } if end >= active_base + rows as u64 => {
            *selection = None;
            true
        }
        CommandBlockTransition::Archived { .. } => {
            let mut rebased = false;
            if popped != 0 {
                for point in [&mut current.anchor, &mut current.head, &mut current.origin] {
                    if point.row >= active_base {
                        point.row -= popped;
                        rebased = true;
                    }
                }
            }
            rebased
        }
        _ => false,
    }
}

fn decode_osc_633_directory(value: &[u8]) -> Option<DirectoryAction> {
    // Leave room for both OSC escapes and URI percent encoding. The directory
    // parser enforces its own limit on the resulting path.
    const MAX_ENCODED_DIRECTORY_BYTES: usize = 64 * 1024;
    if value.len() > MAX_ENCODED_DIRECTORY_BYTES {
        return None;
    }
    let decoded = decode_osc_633_value(value, true)?;
    directory::parse_absolute_or_file(&decoded)
}

pub(super) fn apply_command_line_metadata(
    command_line: String,
    current_prompt_row: Option<u64>,
    command_metas: &mut CommandMetas,
) {
    let Some(prompt_abs) = current_prompt_row else {
        return;
    };
    let Some(meta) = command_metas.get_mut(&prompt_abs) else {
        return;
    };
    meta.untrusted_command_line = Some(command_line);
}

/// Run `apply` on the row the cursor currently occupies and return that
/// row's absolute index (stable under scrollback trimming). Factored out
/// because every OSC 133 kind that stores a mark does the same lookup.
fn mark_current_row(
    screen: &mut Screen,
    viewport: &Viewport,
    apply: impl FnOnce(&mut Row),
) -> u64 {
    crate::screen::ensure_cursor_row_exists(screen, viewport);
    let local = crate::screen::active_row_index(screen, viewport);
    screen.grid.rows.edit_shell_marks(local, apply);
    (screen.grid.total_popped + local) as u64
}

/// Return the absolute row index the cursor currently sits on, without
/// mutating the row. Used by OSC 133 B to record the command start row.
fn current_absolute_row(
    screen: &Screen,
    viewport: &Viewport,
) -> u64 {
    let local = crate::screen::active_row_index(screen, viewport);
    (screen.grid.total_popped + local) as u64
}

/// Translate an absolute row index into a live grid offset, or `None` if
/// the row has already fallen off the front of scrollback.
fn absolute_to_local(
    screen: &Screen,
    abs: u64,
) -> Option<usize> {
    let popped = screen.grid.total_popped as u64;
    let local = abs.checked_sub(popped)? as usize;
    (local < screen.grid.rows.len()).then_some(local)
}

/// Parse the exit code from an OSC 133 `D` payload. Per the spec the first
/// argument is the exit status; non-numeric or missing values are treated
/// as success (`0`) so a shell that merely reports "command finished"
/// without the numeric status doesn't accidentally paint every prompt red.
fn parse_exit_status(bytes: &[u8]) -> Option<i32> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn decode_osc_633_command_line(command_line: &[u8]) -> Option<String> {
    const MAX_COMMAND_LINE_BYTES: usize = 4096;
    if command_line.len() > 4 * MAX_COMMAND_LINE_BYTES {
        return None;
    }
    let text = String::from_utf8(decode_osc_633_value(command_line, false)?).ok()?;
    // Keep literal line breaks and tabs for review and copy. Dropping those
    // bytes or truncating a command would change what a rerun executes.
    (text.len() <= MAX_COMMAND_LINE_BYTES
        && text
            .chars()
            .all(|ch| matches!(ch, '\n' | '\t') || super::is_metadata_character(ch)))
    .then_some(text)
}

fn decode_osc_633_value(
    value: &[u8],
    allow_literal_backslashes: bool,
) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut i = 0;
    while i < value.len() {
        match &value[i..] {
            [b'\\', b'\\', ..] => {
                decoded.push(b'\\');
                i += 2;
            }
            [b'\\', b'x' | b'X', high, low, ..]
                if let Some(byte) = hex::decode_byte(&[*high, *low]) =>
            {
                decoded.push(byte);
                i += 4;
            }
            [b'\\', ..] if !allow_literal_backslashes => return None,
            _ => {
                decoded.push(value[i]);
                i += 1;
            }
        }
    }
    Some(decoded)
}
#[cfg(test)]
mod tests {
    #[test]
    fn large_osc_633_fields_are_deferred_and_apply_decoded_metadata() {
        use std::path::Path;

        use super::ShellAction;
        use super::ShellMarker;
        use super::VscodeMetadata;
        use super::classify_shell_marker;
        use crate::test_support::TestTerm;

        #[cfg(windows)]
        let root = "C:/tmp/";
        #[cfg(not(windows))]
        let root = "/tmp/";
        let escaped = "\\x61".repeat(1100);
        let decoded = "a".repeat(1100);
        let cwd = format!("633;P;Cwd={root}{escaped};nonce");
        let command = format!("633;E;echo\\x20{escaped};nonce");
        assert!(matches!(
            classify_shell_marker(cwd.as_bytes()),
            Some(ShellAction::Decode(VscodeMetadata::Directory(_)))
        ));
        assert!(matches!(
            classify_shell_marker(command.as_bytes()),
            Some(ShellAction::Decode(VscodeMetadata::CommandLine(_)))
        ));
        assert!(matches!(
            classify_shell_marker(b"633;E;echo\\x20a"),
            Some(ShellAction::Ready(ShellMarker::SetCommandLine(line))) if line == "echo a"
        ));

        let mut term = TestTerm::new_80x24();
        term.process(format!("\x1b]633;A\x07\x1b]{cwd}\x07\x1b]{command}\x07").as_bytes());
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new(&format!("{root}{decoded}")))
        );
        assert_eq!(
            term.pane.metadata.command_metas[&0]
                .untrusted_command_line
                .as_deref(),
            Some(format!("echo {decoded}").as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn osc_633_cwd_decodes_escapes_and_ignores_the_optional_nonce() {
        use std::path::Path;

        let mut term = crate::test_support::TestTerm::new_80x24();
        for (report, expected) in [
            (
                b"\x1b]633;P;Cwd=/tmp/project\\x20space\\x3bpart\\\\dir;nonce\x07".as_slice(),
                "/tmp/project space;part\\dir",
            ),
            (
                b"\x1b]633;P;Cwd=file://localhost/tmp/project\\x20space%3Bpart\x07",
                "/tmp/project space;part",
            ),
        ] {
            term.process(report);
            assert_eq!(
                term.pane.metadata.current_directory.as_deref(),
                Some(Path::new(expected))
            );
            term.process(b"\x1b]633;P;Cwd=/tmp/bad\\x00path\x07");
            assert_eq!(
                term.pane.metadata.current_directory.as_deref(),
                Some(Path::new(expected))
            );
        }
    }

    #[test]
    fn inserting_and_deleting_lines_moves_prompt_metadata_with_the_marks() {
        let mut term = crate::test_support::TestTerm::new(20, 6, 10, 16, 8);
        term.process(b"\x1b[2;1H\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07output");
        term.process(b"\x1b[1;1H\x1b[2L");
        assert_eq!(term.pane.metadata.current_prompt_row, Some(3));
        let meta = &term.pane.metadata.command_metas[&3];
        assert_eq!((meta.command_row, meta.command_col), (Some(3), Some(2)));
        assert_eq!((meta.output_row, meta.output_col), (Some(4), Some(0)));
        term.process(b"\x1b[2;1H\x1b]133;D;1\x07");
        assert_eq!(term.visible_row(0).marks.exit_status, None);
        assert_eq!(term.visible_row(1).marks.exit_status, None);
        assert!(term.visible_row(3).marks.prompt_start);
        assert_eq!(term.visible_row(3).marks.exit_status, Some(1));

        term.process(b"\x1b[M");
        assert_eq!(term.pane.metadata.current_prompt_row, Some(2));
        let meta = &term.pane.metadata.command_metas[&2];
        assert_eq!(meta.command_row, Some(2));
        assert_eq!(meta.output_row, Some(3));
        assert_eq!(meta.finished_row, None);
        assert_eq!(term.visible_row(2).marks.exit_status, Some(1));

        term.process(b"\x1b[3;1H\x1b[4L\x1b]133;D;2\x07");
        assert_eq!(term.pane.metadata.current_prompt_row, None);
        assert_eq!(term.visible_row(2).marks.exit_status, None);
    }
}
