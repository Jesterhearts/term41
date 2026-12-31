use std::ops::Range;

use commands41::CommandEditorCursorStyle;
use commands41::CommandLineView;
use config41::CommandEditorConfig;
use pty_pipe41::InputDelivery;
use terminal41::ShellHistoryFile;
use terminal41::ShellIntegrationPhase;
use terminal41::Terminal;

use super::CommandEditorContext;
use super::PaneSession;
use super::command_editor::clear_view_completions;
use super::command_editor::command_editor_input_allowed_for_mirror;
use super::command_editor::command_editor_input_context_from_mirror;
use super::command_editor::command_editor_view_context_from_mirror;
use super::shell_edit::InsertionMode;
use super::shell_edit::ShellEdit;
use super::shell_edit::ShellEditError;
use super::shell_edit::can_replay_bash_multiline;
use super::shell_edit::has_multiline_or_tab;
use super::terminal_state::PASTE_TARGET_CHANGED;
use super::terminal_state::PasteTerminalState;

#[derive(Default)]
pub(crate) struct ShellEditing {
    ownership: ShellEditOwnership,
    prompt: Option<u64>,
    sent: Option<(String, usize)>,
    confirmed: Option<commands41::CommandEditor>,
    paste: Option<InputDelivery>,
    submission: Option<PendingSubmission>,
}

#[derive(Default)]
enum ShellEditOwnership {
    #[default]
    Active,
    Suspended {
        fish_abbreviation_handoff: bool,
    },
}

impl ShellEditing {
    pub(super) fn needs_editor_input(&self) -> bool {
        self.submission.is_some() || self.has_fish_abbreviation_handoff()
    }

    fn is_suspended(&self) -> bool {
        matches!(self.ownership, ShellEditOwnership::Suspended { .. })
    }

    fn has_fish_abbreviation_handoff(&self) -> bool {
        matches!(
            self.ownership,
            ShellEditOwnership::Suspended {
                fish_abbreviation_handoff: true
            }
        )
    }
}

struct PendingSubmission {
    prompt: u64,
    command: String,
    max_history: usize,
    delivery: Option<InputDelivery>,
    persistent: Option<(history41::StoreCommandRequest, history41::DirectoryKey)>,
}

// Design rationale (lock-free ordinary shell editing, worker-serialized
// pastes): Ordinary command-editor edits, submissions, interrupts, and cancels
// (`expected.is_none()`) run on the UI thread's hot keystroke path. Rather
// than blocking every keystroke behind the shared parser runtime pool, they
// validate against the wait-free `InputMirror` (published after every 4 KiB
// parse slice and every host command), write directly to `PtyWriter`, and
// queue an async `ResetViewport` command when scrolled back. This accepts the
// narrow single-slice window where an in-flight 4 KiB parse slice changes
// prompt or mode state before publishing, which is smaller than the
// unavoidable OS pipe race with the shell process.
//
// Deferred clipboard pastes into the command editor and their dependent
// replayed edits/submits/cancels (`expected.is_some()`) are security-sensitive
// and rare, so they commit atomically on the terminal worker via
// `HostCommand::CommitPaste` (`PasteCommitPayload::EditorWrite`).

pub(super) fn submit_shell_input(
    target: &mut PaneSession,
    prompt: Option<u64>,
    command: String,
    config: &config41::CommandEditorConfig,
    expected: Option<PasteTerminalState>,
) -> Result<(), &'static str> {
    let (prompt, prompt_mirror) = if let Some(expected) = expected {
        let Some(prompt) =
            prompt.filter(|prompt| Some(*prompt) == target.shell_editor.editing.prompt)
        else {
            return Err("The shell prompt changed before the command could be submitted");
        };
        let committed = target
            .commit_paste(
                expected,
                None,
                terminal41::PasteCommitPayload::EditorWrite {
                    bytes: b"\r".to_vec(),
                    mode_check: Some(terminal41::EditorModeCheck {
                        prompt: Some(prompt),
                        bracketed_paste: None,
                        require_bash_multiline_replay: false,
                        app_cursor_keys: None,
                    }),
                    write: terminal41::EditorPasteWrite::ShellEdit {
                        predecessor: target.shell_editor.editing.paste.clone(),
                    },
                    clear_selection: false,
                    reset_viewport: true,
                },
            )
            .map_err(|error| match error {
                terminal41::CommitPasteError::TargetChanged => PASTE_TARGET_CHANGED,
                terminal41::CommitPasteError::StateChanged => {
                    "The shell prompt changed before the command could be submitted"
                }
                terminal41::CommitPasteError::Empty | terminal41::CommitPasteError::WriteFailed => {
                    "Could not submit: terminal input is full or closed"
                }
            })?;
        (
            prompt,
            committed.prompt.expect("editor write returns prompt"),
        )
    } else {
        let mirror = target.input_mirror();
        let prompt_mirror = mirror.prompt.clone();
        let Some(prompt) = prompt.filter(|prompt| {
            Some(*prompt) == target.shell_editor.editing.prompt
                && Some(*prompt) == prompt_mirror.prompt_id
        }) else {
            return Err("The shell prompt changed before the command could be submitted");
        };
        if !write_shell_edit(&mut target.writer, &target.shell_editor.editing, b"\r") {
            return Err("Could not submit: terminal input is full or closed");
        }
        target.reset_viewport_if_scrolled(&mirror);
        target.wake_terminal();
        (prompt, prompt_mirror)
    };
    // Fish can expand an abbreviation during Enter itself. Its native history
    // records the expanded command, while the editor only knows the draft.
    target.shell_editor.editing.submission = if !prompt_mirror.fish_abbreviation_may_match(&command)
        && !command.starts_with(char::is_whitespace)
        && !command.is_empty()
        && prompt_mirror.shell_prompt_history_file() != Some(&ShellHistoryFile::Disabled)
    {
        let persistent = prompt_mirror
            .shell_prompt_directory()
            .map(|(logical, physical)| {
                let request =
                    crate::history_runtime::store_request(command.clone(), logical.into(), config);
                (
                    request,
                    history41::DirectoryKey::from_physical_path(physical),
                )
            });
        Some(PendingSubmission {
            prompt,
            command,
            max_history: config.max_history,
            delivery: target.shell_editor.editing.paste.clone(),
            persistent,
        })
    } else {
        None
    };
    suspend_shell_editing_at(&mut target.shell_editor.editing, Some(prompt));
    Ok(())
}

pub(super) fn confirm_shell_submission(
    target: &mut PaneSession
) -> Option<(history41::StoreCommandRequest, history41::DirectoryKey)> {
    let submitted = target.shell_editor.editing.submission.as_ref()?;
    if submitted
        .delivery
        .as_ref()
        .is_some_and(InputDelivery::discarded)
    {
        target.shell_editor.editing.submission = None;
        return None;
    }
    let mirror = target.input_mirror();
    if mirror.prompt.last_executed_prompt == Some(submitted.prompt) {
        let submitted = target.shell_editor.editing.submission.take().unwrap();
        if !mirror
            .prompt
            .shell_prompt_history_matches(submitted.prompt, &submitted.command)
        {
            return None;
        }
        target
            .shell_editor
            .editor
            .record_submission(&submitted.command, submitted.max_history);
        if let Some(editor) = &mut target.shell_editor.editing.confirmed {
            editor.record_submission(&submitted.command, submitted.max_history);
        }
        return submitted.persistent;
    }
    if mirror.prompt.prompt_awaiting_execution != Some(submitted.prompt) {
        target.shell_editor.editing.submission = None;
    }
    None
}

pub(super) fn invalidate_shell_submission_for_prompt(
    editing: &mut ShellEditing,
    prompt: &terminal41::PromptInputMirror,
) {
    let Some(submitted) = &editing.submission else {
        return;
    };
    if prompt.last_executed_prompt != Some(submitted.prompt)
        && prompt.fish_prompt_awaiting_history != Some(submitted.prompt)
    {
        editing.submission = None;
    }
}

pub(super) fn invalidate_shell_submission(
    editing: &mut ShellEditing,
    terminal: &Terminal,
) {
    if editing.submission.is_none() {
        return;
    }
    invalidate_shell_submission_for_prompt(editing, &terminal.input_mirror().prompt);
}

pub(crate) enum ShellEditPolicy {
    Refresh,
    Local,
    Paste,
    Handoff,
    HistoryArrow { allow_handoff: bool },
    ClearDraft,
    KeepVimMode,
}

fn paste_target_changed_for_mirror(
    expected: Option<PasteTerminalState>,
    mirror: &terminal41::InputMirror,
    endpoint: &PaneSession,
) -> bool {
    expected.is_some_and(|expected| !endpoint.paste_target_matches_mirror(expected, mirror))
}

pub(crate) fn adopt_shell_input(target: &mut PaneSession) {
    if target.terminal_paste_pending() {
        return;
    }
    let mirror = target.input_mirror();
    let adoption = shell_input_adoption(&mirror, &target.shell_editor.editing);
    apply_shell_input_adoption(
        adoption,
        &mut target.shell_editor.editor,
        &mut target.shell_editor.editing,
    );
}

pub(super) enum PromptEditorAccess {
    Input,
    View,
}

pub(super) struct PromptEditorSnapshot {
    pub(super) context: Option<CommandEditorContext>,
    pub(super) prompt: Option<u64>,
}

pub(super) fn prompt_editor_snapshot(
    endpoint: &mut PaneSession,
    access: PromptEditorAccess,
) -> PromptEditorSnapshot {
    let mirror = endpoint.input_mirror();
    if !endpoint.terminal_paste_pending() {
        let adoption = shell_input_adoption(&mirror, &endpoint.shell_editor.editing);
        apply_shell_input_adoption(
            adoption,
            &mut endpoint.shell_editor.editor,
            &mut endpoint.shell_editor.editing,
        );
    }
    let context = if shell_editing_active(endpoint) {
        match access {
            PromptEditorAccess::Input => command_editor_input_context_from_mirror(&mirror),
            PromptEditorAccess::View => command_editor_view_context_from_mirror(&mirror),
        }
    } else {
        None
    };
    PromptEditorSnapshot {
        context,
        prompt: mirror.prompt.prompt_id,
    }
}

pub(super) fn command_editor_ready(
    endpoint: &PaneSession,
    config: &CommandEditorConfig,
) -> bool {
    if !config.enabled {
        return false;
    }
    let mirror = endpoint.input_mirror();
    command_editor_input_allowed_for_mirror(&mirror)
        && shell_editing_available_for_mirror(endpoint, &mirror)
}

pub(super) fn prepare_editor_paste(
    endpoint: &mut PaneSession,
    expected: Option<PasteTerminalState>,
) -> Result<Option<(PasteTerminalState, CommandEditorContext)>, &'static str> {
    let mirror = endpoint.input_mirror();
    if paste_target_changed_for_mirror(expected, &mirror, endpoint) {
        return Err(PASTE_TARGET_CHANGED);
    }
    let target = expected.unwrap_or_else(|| endpoint.paste_target_from_mirror(&mirror));
    let Some(context) = command_editor_input_context_from_mirror(&mirror) else {
        return Ok(None);
    };
    if endpoint.terminal_paste_pending() {
        return Ok(None);
    }
    let adoption = shell_input_adoption(&mirror, &endpoint.shell_editor.editing);
    apply_shell_input_adoption(
        adoption,
        &mut endpoint.shell_editor.editor,
        &mut endpoint.shell_editor.editing,
    );
    Ok(shell_editing_active(endpoint).then_some((target, context)))
}

fn apply_shell_input_adoption(
    adoption: ShellInputAdoption,
    editor: &mut commands41::CommandEditor,
    editing: &mut ShellEditing,
) {
    match adoption {
        ShellInputAdoption::Keep => {}
        ShellInputAdoption::Suspend => {
            // Unverified markers can end input ownership, but cannot erase a
            // draft. Only a new authenticated prompt can replace it.
            editing.ownership = ShellEditOwnership::Suspended {
                fish_abbreviation_handoff: false,
            };
        }
        ShellInputAdoption::Authenticated { prompt, empty } => {
            if !empty && editing.sent.is_none() {
                return;
            }
            editor.clear();
            if !empty {
                editing.sent = None;
                editing.confirmed = None;
                return;
            }
            editing.prompt = Some(prompt);
            editing.ownership = ShellEditOwnership::Active;
            editing.sent = Some((String::new(), 0));
            editing.paste = None;
            editing.confirmed = Some(editor.clone());
        }
    }
}

enum ShellInputAdoption {
    Keep,
    Suspend,
    Authenticated { prompt: u64, empty: bool },
}

fn shell_input_adoption(
    mirror: &terminal41::InputMirror,
    editing: &ShellEditing,
) -> ShellInputAdoption {
    let prompt = &mirror.prompt;
    if mirror.on_alt_screen
        || matches!(
            prompt.phase,
            ShellIntegrationPhase::Output | ShellIntegrationPhase::Finished
        )
    {
        return ShellInputAdoption::Suspend;
    }
    if prompt.phase != ShellIntegrationPhase::Command {
        return ShellInputAdoption::Keep;
    }
    let Some(prompt_id) = prompt.prompt_id else {
        return ShellInputAdoption::Suspend;
    };
    if editing.prompt == Some(prompt_id) && (editing.sent.is_some() || editing.is_suspended()) {
        return ShellInputAdoption::Keep;
    }
    ShellInputAdoption::Authenticated {
        prompt: prompt_id,
        empty: prompt.prompt_is_empty,
    }
}

pub(super) fn shell_editing_available_for_mirror(
    target: &PaneSession,
    mirror: &terminal41::InputMirror,
) -> bool {
    if target.terminal_paste_pending() {
        return false;
    }
    match shell_input_adoption(mirror, &target.shell_editor.editing) {
        ShellInputAdoption::Keep => shell_editing_active(target),
        ShellInputAdoption::Authenticated { empty, .. } => empty,
        ShellInputAdoption::Suspend => false,
    }
}

pub(crate) fn shell_editing_active(target: &PaneSession) -> bool {
    !target.terminal_paste_pending()
        && !target.shell_editor.editing.is_suspended()
        && target.shell_editor.editing.sent.is_some()
}

pub(super) fn shell_editing_suspended_at_current_prompt(target: &PaneSession) -> bool {
    target.shell_editor.editing.is_suspended()
        && target.shell_editor.editing.prompt.is_some()
        && target.input_mirror().prompt.prompt_id == target.shell_editor.editing.prompt
}

pub(super) fn has_multiline_draft(target: &PaneSession) -> bool {
    target
        .shell_editor
        .editing
        .sent
        .as_ref()
        .is_some_and(|(text, _)| has_multiline_or_tab(text))
}

pub(super) fn owns_empty_fish_prompt(
    target: &PaneSession,
    prompt: Option<u64>,
) -> bool {
    target.shell_editor.shell == Some(hooks41::Shell::Fish)
        && prompt.is_some()
        && target.shell_editor.editing.prompt == prompt
        && shell_editing_active(target)
        && target
            .shell_editor
            .editing
            .sent
            .as_ref()
            .is_some_and(|(text, _)| text.is_empty())
}

pub(crate) fn suspend_shell_editing(target: &mut PaneSession) {
    let prompt = target.input_mirror().prompt.prompt_id;
    suspend_shell_editing_at(&mut target.shell_editor.editing, prompt);
}

pub(super) fn suspend_shell_editing_at(
    editing: &mut ShellEditing,
    prompt: Option<u64>,
) {
    editing.ownership = ShellEditOwnership::Suspended {
        fish_abbreviation_handoff: false,
    };
    editing.prompt = prompt;
}

pub(super) fn interrupt_shell_editor_at(
    target: &mut PaneSession,
    prompt: Option<u64>,
) {
    suspend_shell_editing_at(&mut target.shell_editor.editing, prompt);
    target.shell_editor.editor.clear();
    target.shell_editor.editing.sent = None;
    target.shell_editor.editing.confirmed = None;
    target.shell_editor.editing.paste = None;
}

pub(super) fn interrupt_shell_editor(
    target: &mut PaneSession,
    prompt: Option<u64>,
    expected: Option<PasteTerminalState>,
) -> Result<(), &'static str> {
    if let Some(expected) = expected {
        let committed = target
            .commit_paste(
                expected,
                None,
                terminal41::PasteCommitPayload::EditorWrite {
                    bytes: b"\x03".to_vec(),
                    mode_check: None,
                    write: terminal41::EditorPasteWrite::Interrupt,
                    clear_selection: false,
                    reset_viewport: true,
                },
            )
            .map_err(|error| match error {
                terminal41::CommitPasteError::TargetChanged
                | terminal41::CommitPasteError::StateChanged => PASTE_TARGET_CHANGED,
                terminal41::CommitPasteError::Empty | terminal41::CommitPasteError::WriteFailed => {
                    "Could not cancel: terminal input is full or closed"
                }
            })?;
        if let Some(prompt_mirror) = committed.prompt {
            invalidate_shell_submission_for_prompt(
                &mut target.shell_editor.editing,
                &prompt_mirror,
            );
        }
    } else {
        let mirror = target.input_mirror();
        target
            .writer
            .write_interrupt(b"\x03", 0)
            .map_err(|_| "Could not cancel: terminal input is full or closed")?;
        invalidate_shell_submission_for_prompt(&mut target.shell_editor.editing, &mirror.prompt);
        target.reset_viewport_if_scrolled(&mirror);
    }
    interrupt_shell_editor_at(target, prompt);
    Ok(())
}

pub(super) fn discard_interrupted_editor_paste(target: &mut PaneSession) {
    if target
        .shell_editor
        .editing
        .paste
        .as_ref()
        .is_some_and(InputDelivery::discarded)
    {
        interrupt_shell_editor_at(target, target.shell_editor.editing.prompt);
    }
}

fn write_shell_edit(
    writer: &mut pty_pipe41::PtyWriter,
    editing: &ShellEditing,
    bytes: &[u8],
) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if let Some(delivery) = &editing.paste {
        writer.write_followup(delivery, bytes, true).is_ok() && !delivery.discarded()
    } else {
        writer.write(bytes).is_ok()
    }
}

pub(super) fn accept_forwarded_shell_input_for_prompt(
    editing: &mut ShellEditing,
    prompt: &terminal41::PromptInputMirror,
    bytes: &[u8],
) {
    // Ctrl+L only redraws. Other forwarded bindings can change the shell
    // buffer.
    if !bytes.is_empty() && bytes != b"\x0c" {
        accept_shell_handoff_for_prompt(editing, prompt);
    }
}

pub(super) fn accept_shell_handoff_for_prompt(
    editing: &mut ShellEditing,
    prompt: &terminal41::PromptInputMirror,
) {
    // Capture `prompt` before writing to the PTY so a fast shell reply to this
    // write cannot confirm a submission or advance the suspended prompt ID.
    invalidate_shell_submission_for_prompt(editing, prompt);
    suspend_shell_editing_at(editing, prompt.prompt_id);
}

pub(super) fn accept_shell_handoff(
    editing: &mut ShellEditing,
    terminal: &Terminal,
) {
    // Do this while the write still holds the terminal lock. Its reply can
    // confirm a submission as soon as the parser gets the terminal back.
    invalidate_shell_submission(editing, terminal);
    suspend_shell_editing_at(editing, terminal.shell_prompt_id());
}

#[derive(Clone, Copy)]
struct ShellSyncMode {
    prompt: Option<u64>,
    bracketed_paste: bool,
    bash_multiline_replay: bool,
    app_cursor: bool,
}

enum ShellSyncAbort {
    NotEditable,
    PromptChanged,
    Write(&'static str),
    NativeHandoff,
}

struct ShellEditPlan {
    edit: ShellEdit,
    suffix: Range<usize>,
    cursor_after_edit: usize,
    replace: bool,
    track_newline: bool,
}

enum PlannedShellEdit {
    Write(ShellEditPlan),
    KeepCursor(usize),
    ClearDraft,
}

pub(crate) fn sync_shell_input(
    target: &mut PaneSession,
    view: &mut CommandLineView,
    policy: ShellEditPolicy,
    expected: Option<PasteTerminalState>,
) -> Result<bool, &'static str> {
    if !shell_editing_active(target) {
        return Ok(false);
    }
    let result = sync_active_shell_input(target, view, &policy, expected);
    result.or_else(|error| handle_shell_edit_error(target, &policy, error))
}

fn sync_active_shell_input(
    target: &mut PaneSession,
    view: &mut CommandLineView,
    policy: &ShellEditPolicy,
    expected: Option<PasteTerminalState>,
) -> Result<bool, ShellSyncAbort> {
    // Plan against the published InputMirror without taking a terminal lock or
    // blocking behind the parser runtime, then re-read InputMirror before
    // writing to catch any completed parse slice during large draft diffing.
    let mirror = target.input_mirror();
    let mode = capture_shell_sync_mode(target, &mirror, expected)?;
    let (previous, cursor) = target
        .shell_editor
        .editing
        .sent
        .as_ref()
        .expect("active editor has a draft");
    let plan = plan_shell_edit(
        mode,
        target.shell_editor.shell,
        (previous, *cursor),
        view,
        policy,
    )?;
    let mirror = target.input_mirror();
    match plan {
        PlannedShellEdit::Write(plan) => {
            commit_shell_edit(target, &mirror, view, policy, expected, mode, plan)
        }
        PlannedShellEdit::KeepCursor(cursor) => {
            keep_shell_cursor(&mut target.shell_editor.editor, view, cursor);
            target.reset_viewport_if_scrolled(&mirror);
            confirm_shell_edit(target);
            Ok(true)
        }
        PlannedShellEdit::ClearDraft => {
            commit_shell_cancel(target, &mirror, expected).map_err(ShellSyncAbort::Write)
        }
    }
}

fn capture_shell_sync_mode(
    target: &PaneSession,
    mirror: &terminal41::InputMirror,
    expected: Option<PasteTerminalState>,
) -> Result<ShellSyncMode, ShellSyncAbort> {
    if paste_target_changed_for_mirror(expected, mirror, target) {
        return Err(ShellSyncAbort::Write(PASTE_TARGET_CHANGED));
    }
    let prompt = mirror.prompt.prompt_id;
    if prompt != target.shell_editor.editing.prompt {
        return Err(ShellSyncAbort::PromptChanged);
    }
    if !command_editor_input_allowed_for_mirror(mirror) {
        return Err(ShellSyncAbort::NotEditable);
    }
    Ok(ShellSyncMode {
        prompt,
        bracketed_paste: mirror.bracketed_paste,
        bash_multiline_replay: mirror.prompt.bash_multiline_replay,
        app_cursor: mirror.keyboard_modes.app_cursor_keys,
    })
}

fn plan_shell_edit(
    mode: ShellSyncMode,
    shell: Option<hooks41::Shell>,
    sent: (&str, usize),
    view: &CommandLineView,
    policy: &ShellEditPolicy,
) -> Result<PlannedShellEdit, ShellSyncAbort> {
    let ShellSyncMode {
        bracketed_paste,
        bash_multiline_replay,
        app_cursor,
        ..
    } = mode;
    let insertion_mode = match (bracketed_paste, shell, policy) {
        (true, Some(hooks41::Shell::Fish), ShellEditPolicy::Local | ShellEditPolicy::Refresh) => {
            InsertionMode::BracketedNewline
        }
        (true, Some(hooks41::Shell::Fish), _) | (false, _, _) => InsertionMode::Plain,
        (true, _, _) => InsertionMode::Bracketed,
    };
    let bash_replay = can_replay_bash_multiline(shell, bracketed_paste, bash_multiline_replay);
    let (text, cursor) = sent;
    let text_changed = text != view.text;
    let multiline = has_multiline_or_tab(text) || has_multiline_or_tab(&view.text);
    let multiline_arrow = multiline && matches!(policy, ShellEditPolicy::HistoryArrow { .. });
    let key_edit = super::shell_edit::shell_edit_bytes(
        text,
        cursor,
        &view.text,
        view.cursor,
        insertion_mode,
        app_cursor,
    );
    // Use Readline's verified buffer replacement when ordinary keys cannot
    // represent the edit, including Vim motions across newlines.
    let replace = bash_replay
        && multiline
        && !matches!(policy, ShellEditPolicy::ClearDraft)
        && (matches!(key_edit, Err(ShellEditError::RequiresShell))
            || (multiline_arrow && (text_changed || cursor != view.cursor)));
    let edit = if replace {
        super::shell_edit::bash_replace_buffer(&view.text, view.cursor)
            .map(|(edit, suffix)| (edit, suffix, view.cursor))
    } else {
        key_edit
            .map(|edit| (edit, view.cursor))
            .or_else(|error| {
                if error != ShellEditError::RequiresShell
                    || !matches!(policy, ShellEditPolicy::Paste)
                    || view.cursor_style != CommandEditorCursorStyle::Block
                {
                    return Err(error);
                }
                super::shell_edit::paste_with_unmoved_shell_cursor(
                    text,
                    cursor,
                    &view.text,
                    view.cursor,
                    insertion_mode,
                    app_cursor,
                )
            })
            .map(|(edit, cursor)| (edit, 0..0, cursor))
    };
    match edit {
        Ok((edit, suffix, cursor_after_edit)) => Ok(PlannedShellEdit::Write(ShellEditPlan {
            edit,
            suffix,
            cursor_after_edit,
            replace,
            track_newline: matches!(insertion_mode, InsertionMode::BracketedNewline),
        })),
        Err(ShellEditError::RequiresShell)
            if matches!(policy, ShellEditPolicy::KeepVimMode) && !text_changed =>
        {
            // Escape can change modes without simulating a Unicode motion.
            Ok(PlannedShellEdit::KeepCursor(cursor))
        }
        Err(ShellEditError::RequiresShell)
            if matches!(policy, ShellEditPolicy::ClearDraft) && view.text.is_empty() =>
        {
            Ok(PlannedShellEdit::ClearDraft)
        }
        Err(ShellEditError::RequiresShell) if multiline_arrow => Err(ShellSyncAbort::Write(
            "Up/Down movement is limited for this multiline draft; input unchanged",
        )),
        Err(ShellEditError::RequiresShell)
            if matches!(
                policy,
                ShellEditPolicy::Handoff
                    | ShellEditPolicy::HistoryArrow {
                        allow_handoff: true
                    }
            ) =>
        {
            Err(ShellSyncAbort::NativeHandoff)
        }
        Err(ShellEditError::RequiresShell) => Err(ShellSyncAbort::Write(
            "This edit requires the shell's own editing keys",
        )),
        Err(ShellEditError::Invalid(error)) => Err(ShellSyncAbort::Write(error)),
    }
}

fn commit_shell_edit(
    target: &mut PaneSession,
    mirror: &terminal41::InputMirror,
    view: &mut CommandLineView,
    policy: &ShellEditPolicy,
    expected: Option<PasteTerminalState>,
    mode: ShellSyncMode,
    plan: ShellEditPlan,
) -> Result<bool, ShellSyncAbort> {
    let ShellEditPlan {
        mut edit,
        suffix,
        cursor_after_edit,
        replace,
        track_newline,
    } = plan;
    if paste_target_changed_for_mirror(expected, mirror, target) {
        return Err(ShellSyncAbort::Write(PASTE_TARGET_CHANGED));
    }
    if mirror.prompt.prompt_id != mode.prompt
        || mirror.bracketed_paste != mode.bracketed_paste
        || (replace && !mirror.prompt.bash_multiline_replay)
        || mirror.keyboard_modes.app_cursor_keys != mode.app_cursor
    {
        return Err(ShellSyncAbort::Write(
            "The shell input state changed before the edit could be sent",
        ));
    }
    let (text, _) = target.shell_editor.editing.sent.as_ref().unwrap();
    // A separator can expose a token in the new prefix or in the
    // existing suffix before the remaining characters are inserted.
    let fish_handoff = edit.inserts_fish_abbreviation_separator()
        && (mirror.prompt.fish_abbreviation_may_match(text)
            || mirror.prompt.fish_abbreviation_may_match(&view.text));
    if fish_handoff {
        // Cursor motions after expansion would use stale offsets.
        edit.stop_after_insertion();
    }
    let has_bytes = !edit.bytes.is_empty();
    let tracked_newline = track_newline && edit.bracketed_insertion;
    let paste = matches!(policy, ShellEditPolicy::Paste);
    let reset_viewport = has_bytes || !matches!(policy, ShellEditPolicy::Refresh);
    if let Some(expected) = expected {
        let write = if (replace || tracked_newline || paste) && has_bytes {
            let bracketed = edit.bracketed_insertion || !suffix.is_empty();
            let spans = [edit.insertion, suffix]
                .into_iter()
                .filter(|span| !span.is_empty())
                .collect();
            terminal41::EditorPasteWrite::EncodedEdit {
                spans,
                bracketed,
                key_runs: edit.key_runs,
                predecessor: target.shell_editor.editing.paste.clone(),
            }
        } else {
            terminal41::EditorPasteWrite::ShellEdit {
                predecessor: target.shell_editor.editing.paste.clone(),
            }
        };
        let committed = target
            .commit_paste(
                expected,
                None,
                terminal41::PasteCommitPayload::EditorWrite {
                    bytes: edit.bytes,
                    mode_check: Some(terminal41::EditorModeCheck {
                        prompt: mode.prompt,
                        bracketed_paste: Some(mode.bracketed_paste),
                        require_bash_multiline_replay: replace,
                        app_cursor_keys: Some(mode.app_cursor),
                    }),
                    write,
                    clear_selection: paste,
                    reset_viewport,
                },
            )
            .map_err(|error| {
                ShellSyncAbort::Write(match error {
                    terminal41::CommitPasteError::TargetChanged => PASTE_TARGET_CHANGED,
                    terminal41::CommitPasteError::StateChanged => {
                        "The shell input state changed before the edit could be sent"
                    }
                    terminal41::CommitPasteError::Empty
                    | terminal41::CommitPasteError::WriteFailed => {
                        "terminal input queue is full or closed"
                    }
                })
            })?;
        if let Some(delivery) = committed.delivery {
            target.shell_editor.editing.paste = Some(delivery);
        }
        if paste {
            target.route.take_captured_selection();
        }
    } else {
        let written = if (replace || tracked_newline || paste) && has_bytes {
            let bracketed = edit.bracketed_insertion || !suffix.is_empty();
            let spans = [edit.insertion, suffix]
                .into_iter()
                .filter(|span| !span.is_empty());
            match target.writer.write_encoded_edit_with_pastes(
                edit.bytes,
                spans,
                bracketed,
                edit.key_runs,
                target.shell_editor.editing.paste.as_ref(),
            ) {
                Ok(delivery) => {
                    target.shell_editor.editing.paste = Some(delivery);
                    true
                }
                Err(_) => false,
            }
        } else {
            write_shell_edit(
                &mut target.writer,
                &target.shell_editor.editing,
                &edit.bytes,
            )
        };
        if !written {
            return Err(ShellSyncAbort::Write(
                "terminal input queue is full or closed",
            ));
        }
        if paste {
            target.terminal.lock().clear_selection();
            target.route.take_captured_selection();
        }
        if reset_viewport {
            target.reset_viewport_if_scrolled(mirror);
        }
        if has_bytes {
            target.wake_terminal();
        }
    }
    if fish_handoff {
        target.shell_editor.editing.ownership = ShellEditOwnership::Suspended {
            fish_abbreviation_handoff: true,
        };
        return Ok(true);
    }
    if cursor_after_edit != view.cursor {
        keep_shell_cursor(&mut target.shell_editor.editor, view, cursor_after_edit);
    }
    let (sent_text, sent_cursor) = target.shell_editor.editing.sent.as_mut().unwrap();
    if *sent_text != view.text {
        sent_text.clone_from(&view.text);
    }
    *sent_cursor = view.cursor;
    confirm_shell_edit(target);
    Ok(true)
}

fn handle_shell_edit_error(
    target: &mut PaneSession,
    policy: &ShellEditPolicy,
    error: ShellSyncAbort,
) -> Result<bool, &'static str> {
    if matches!(error, ShellSyncAbort::NotEditable) {
        return Ok(false);
    }
    restore_shell_editor(target);
    match error {
        ShellSyncAbort::NotEditable => Ok(false),
        ShellSyncAbort::PromptChanged => match policy {
            ShellEditPolicy::ClearDraft => {
                Err("The shell prompt changed before Escape could clear it")
            }
            ShellEditPolicy::HistoryArrow { .. } => {
                Err("The shell prompt changed before Up/Down movement")
            }
            _ => Ok(false),
        },
        ShellSyncAbort::Write(message) => Err(message),
        ShellSyncAbort::NativeHandoff => {
            suspend_shell_editing(target);
            Ok(false)
        }
    }
}

pub(super) fn editor_paste_uses_terminal_brackets(
    target: &PaneSession,
    mirror: &terminal41::InputMirror,
) -> bool {
    target.shell_editor.shell == Some(hooks41::Shell::Fish) && mirror.bracketed_paste
}

fn confirm_shell_edit(target: &mut PaneSession) {
    if let Some(confirmed) = &mut target.shell_editor.editing.confirmed {
        target.shell_editor.editor.update_checkpoint(confirmed);
    } else {
        target.shell_editor.editing.confirmed = Some(target.shell_editor.editor.clone());
    }
}

fn keep_shell_cursor(
    editor: &mut commands41::CommandEditor,
    view: &mut CommandLineView,
    cursor: usize,
) {
    commands41::set_cursor(editor, cursor);
    view.cursor = cursor;
    view.selection = None;
    clear_view_completions(view);
}

fn commit_shell_cancel(
    target: &mut PaneSession,
    mirror: &terminal41::InputMirror,
    expected: Option<PasteTerminalState>,
) -> Result<bool, &'static str> {
    let prompt = target.shell_editor.editing.prompt;
    if let Some(expected) = expected {
        target
            .commit_paste(
                expected,
                None,
                terminal41::PasteCommitPayload::EditorWrite {
                    bytes: b"\x03".to_vec(),
                    mode_check: Some(terminal41::EditorModeCheck {
                        prompt,
                        bracketed_paste: None,
                        require_bash_multiline_replay: false,
                        app_cursor_keys: None,
                    }),
                    write: terminal41::EditorPasteWrite::ShellEdit {
                        predecessor: target.shell_editor.editing.paste.clone(),
                    },
                    clear_selection: false,
                    reset_viewport: true,
                },
            )
            .map_err(|error| match error {
                terminal41::CommitPasteError::TargetChanged => PASTE_TARGET_CHANGED,
                terminal41::CommitPasteError::StateChanged => {
                    "The shell prompt changed before Escape could clear it"
                }
                terminal41::CommitPasteError::Empty | terminal41::CommitPasteError::WriteFailed => {
                    "Could not clear input: terminal input is full or closed"
                }
            })?;
    } else {
        if prompt.is_none() || mirror.prompt.prompt_id != prompt {
            return Err("The shell prompt changed before Escape could clear it");
        }
        if !write_shell_edit(&mut target.writer, &target.shell_editor.editing, b"\x03") {
            return Err("Could not clear input: terminal input is full or closed");
        }
        target.reset_viewport_if_scrolled(mirror);
        target.wake_terminal();
    }
    interrupt_shell_editor_at(target, prompt);
    Ok(false)
}

pub(in crate::window_host) fn cancel_fish_abbreviation_handoff(
    target: &mut PaneSession
) -> Result<bool, &'static str> {
    if !target.shell_editor.editing.has_fish_abbreviation_handoff() {
        return Ok(false);
    }
    let mirror = target.input_mirror();
    if mirror.prompt.prompt_id != target.shell_editor.editing.prompt {
        return Ok(false);
    }
    commit_shell_cancel(target, &mirror, None)
        .map(|_| true)
        .inspect_err(|_| restore_shell_editor(target))
}

pub(crate) fn restore_shell_editor(target: &mut PaneSession) {
    if let Some(editor) = &mut target.shell_editor.editing.confirmed {
        // An edit that failed still consumed the key that completed the Vim
        // command.
        editor.cancel_pending_vim_command();
        editor.update_checkpoint(&mut target.shell_editor.editor);
    }
}

#[cfg(test)]
pub(super) mod tests {
    #[cfg(unix)]
    use std::time::Duration;

    use commands41::CommandEditor;
    use commands41::EditorInput;
    use commands41::EditorSettings;
    #[cfg(unix)]
    use commands41::VimKey;
    use commands41::apply_input;
    use terminal41::test_support::TestTerm;
    #[cfg(unix)]
    use winit::keyboard::Key;

    #[cfg(unix)]
    use super::super::ViewId;
    #[cfg(unix)]
    use super::super::input::apply_terminal_effects;
    #[cfg(unix)]
    use super::super::input::handle_ime_commit;
    #[cfg(unix)]
    use super::super::paste::EditorPasteOutcome;
    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::read_pty_until;
    use super::*;
    #[cfg(unix)]
    use crate::window_host::paste::insert_command_editor_text;
    #[cfg(unix)]
    use crate::window_host::test_support::attach_echo_pty;
    #[cfg(unix)]
    use crate::window_host::test_support::ready_echo_pty;

    fn prepare_shell_input(
        terminal: &Terminal,
        editor: &mut CommandEditor,
        editing: &mut ShellEditing,
    ) {
        let mirror = terminal.input_mirror();
        let adoption = shell_input_adoption(&mirror, editing);
        apply_shell_input_adoption(adoption, editor, editing);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_vim_open_above_keeps_the_live_multiline_buffer_and_cursor() {
        use pty_pipe41::test_support::read_output_until;

        use super::super::test_support::HookedBashPty;
        use super::super::test_support::hooked_bash_pty;

        let timeout = std::time::Duration::from_secs(5);
        let home = tempfile::tempdir().unwrap();
        let HookedBashPty {
            hooks,
            mut endpoint,
            mut reader,
        } = hooked_bash_pty(
            ViewId(1),
            home.path(),
            "PS1='test-prompt> '\nbind 'set enable-bracketed-paste on'\nbind -x '\"\\e[99~\": \
             printf \"\\\\nPOINT:%s:LINE:%q:END\\\\n\" \"$READLINE_POINT\" \"$READLINE_LINE\"'",
        );
        let ready = format!(
            "test-prompt> \x1b]133;B;term41={}\x07",
            hooks.prompt_token().unwrap()
        );
        let output = read_pty_until(&mut reader, ready.as_bytes(), timeout);
        assert!(output.ends_with(ready.as_bytes()), "{output:?}");
        terminal41::TerminalProcessor::new().process_bytes(&mut endpoint.terminal.lock(), &output);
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
                "{output:?}"
            );
            return;
        }
        endpoint.shell_editor.shell = Some(hooks41::Shell::Bash);
        adopt_shell_input(&mut endpoint);
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        for (key, text, cursor, probe) in [
            (VimKey::Text("i".into()), "", 0, None),
            (VimKey::Text("abc".into()), "abc", 3, None),
            (VimKey::Escape, "abc", 2, None),
            (
                VimKey::Text("O".into()),
                "\nabc",
                0,
                Some("POINT:0:LINE:$'\\nabc':END"),
            ),
            (VimKey::Text(":".into()), ":\nabc", 1, None),
            (VimKey::Escape, ":\nabc", 0, None),
            (VimKey::Text("j".into()), ":\nabc", 2, None),
            (VimKey::Text("A".into()), ":\nabc", 5, None),
            (
                VimKey::Text("d".into()),
                ":\nabcd",
                6,
                Some("POINT:6:LINE:$':\\nabcd':END"),
            ),
            (VimKey::Escape, ":\nabcd", 5, None),
            (VimKey::Text("d".into()), ":\nabcd", 5, None),
            (VimKey::Text("g".into()), ":\nabcd", 5, None),
            (VimKey::Text("g".into()), "", 0, Some("POINT:0:LINE:'':END")),
        ] {
            let policy = if key == VimKey::Escape {
                ShellEditPolicy::KeepVimMode
            } else {
                ShellEditPolicy::Local
            };
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Vim(key),
                &settings,
            );
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, policy, None),
                Ok(true)
            );
            assert_eq!((view.text.as_str(), view.cursor), (text, cursor));
            if let Some(probe) = probe {
                endpoint.writer.write(b"\x1b[99~").unwrap();
                // Readline can redraw the prompt in the same read as the probe.
                let expected = format!("\r\n{probe}\r\n");
                let has_probe = |output: &[u8]| {
                    output
                        .windows(expected.len())
                        .any(|bytes| bytes == expected.as_bytes())
                };
                let output = read_output_until(&mut reader, timeout, |_, output| has_probe(output));
                assert!(has_probe(&output), "expected {probe:?} in {output:?}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_blesh_disables_multiline_replay_and_hands_backspace_to_the_shell() {
        use pty_pipe41::test_support::read_output_until;

        use super::super::test_support::HookedBashPty;
        use super::super::test_support::hooked_bash_pty;

        let timeout = std::time::Duration::from_secs(5);
        for ble_env in ["BLE_VERSION=0.4.0-devel3", "BLE_ATTACHED=1"] {
            let home = tempfile::tempdir().unwrap();
            let HookedBashPty {
                hooks,
                mut endpoint,
                mut reader,
            } = hooked_bash_pty(
                ViewId(1),
                home.path(),
                &format!(
                    "set -u\n{ble_env}\nPS1='test-prompt> '\nbind 'set enable-bracketed-paste \
                     on'\nbind -x '\"\\e[99~\": printf \"\\\\nPOINT:%s:LINE:%q:END\\\\n\" \
                     \"$READLINE_POINT\" \"$READLINE_LINE\"'"
                ),
            );
            let ready = format!(
                "test-prompt> \x1b]133;B;term41={}\x07",
                hooks.prompt_token().unwrap()
            );
            let output = read_pty_until(&mut reader, ready.as_bytes(), timeout);
            assert!(output.ends_with(ready.as_bytes()), "{output:?}");
            terminal41::TerminalProcessor::new()
                .process_bytes(&mut endpoint.terminal.lock(), &output);
            {
                let terminal = endpoint.terminal.lock();
                assert!(terminal.trusted_shell_prompt(), "{output:?}");
                assert!(terminal.pane().modes.bracketed_paste, "{output:?}");
                assert!(!terminal.bash_multiline_replay(), "{ble_env}: {output:?}");
            }
            endpoint.shell_editor.shell = Some(hooks41::Shell::Bash);
            adopt_shell_input(&mut endpoint);
            let settings = EditorSettings {
                vim_mode: true,
                ..EditorSettings::default()
            };
            for (key, text, cursor) in [
                (VimKey::Text("o".into()), "\n", 1),
                (VimKey::Text("abc".into()), "\nabc", 4),
            ] {
                apply_input(
                    &mut endpoint.shell_editor.editor,
                    EditorInput::Vim(key),
                    &settings,
                );
                let mut view = endpoint.shell_editor.editor.view(&settings);
                assert_eq!(
                    sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
                    Ok(true)
                );
                assert_eq!((view.text.as_str(), view.cursor), (text, cursor));
            }
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Vim(VimKey::Backspace),
                &settings,
            );
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Handoff, None),
                Ok(false)
            );
            assert!(!shell_editing_active(&endpoint));
            endpoint.writer.write(b"\x7f\x1b[99~").unwrap();
            let expected = b"\r\nPOINT:3:LINE:$'\\nab':END\r\n";
            let has_probe = |output: &[u8]| {
                output
                    .windows(expected.len())
                    .any(|bytes| bytes == expected)
            };
            let output = read_output_until(&mut reader, timeout, |_, output| has_probe(output));
            assert!(has_probe(&output), "{ble_env}: {output:?}");
        }
    }

    #[cfg(unix)]
    pub(in crate::window_host) fn endpoint_with_pending_submission(
        tab: crate::window_host::ViewId,
        mut term: TestTerm,
    ) -> PaneSession {
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let prompt = term.shell_prompt_id();
        let (mut endpoint, mut reader) = ready_echo_pty(tab, term.inner);
        adopt_shell_input(&mut endpoint);
        submit_shell_input(
            &mut endpoint,
            prompt,
            "echo submitted".into(),
            &config41::CommandEditorConfig::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"\r", std::time::Duration::from_secs(5)),
            b"\r"
        );
        endpoint
    }

    #[cfg(unix)]
    #[track_caller]
    pub(in crate::window_host) fn assert_submitted_command_recalled(endpoint: &mut PaneSession) {
        terminal41::TerminalProcessor::new().process_bytes(
            &mut endpoint.terminal.lock(),
            b"\x1b]133;C;term41=test-token\x07",
        );
        let _ = confirm_shell_submission(endpoint);
        let settings = EditorSettings::default();
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::HistoryPrevious,
            &settings,
        );
        assert_eq!(
            endpoint.shell_editor.editor.view(&settings).text,
            "echo submitted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_editor_interrupt_preserves_pending_shell_history() {
        let mut endpoint = endpoint_with_pending_submission(ViewId(1), TestTerm::new_80x24());
        let prompt = endpoint.terminal.lock().shell_prompt_id();
        endpoint.writer.shutdown();
        assert_eq!(
            interrupt_shell_editor(&mut endpoint, prompt, None),
            Err("Could not cancel: terminal input is full or closed")
        );
        assert_submitted_command_recalled(&mut endpoint);
    }

    #[test]
    fn only_a_new_token_bearing_prompt_can_clear_the_editor() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        let mut editor = CommandEditor::new();
        let mut editing = ShellEditing::default();
        let settings = EditorSettings::default();
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        apply_input(&mut editor, EditorInput::Insert("draft".into()), &settings);
        for bytes in [
            b"\x1b]133;C\x07\x1b]133;D;0\x07".as_slice(),
            b"\x1b]133;A\x07$ \x1b]133;B\x07",
            b"\x1b]633;A\x07$ \x1b]633;B;term41=local\x07",
            b"\x1b]133;A\x07$ \x1b]133;B;term41=wrong\x07",
            b"\r\x1b[2K\x1b]133;A\x07$ ",
        ] {
            term.process(bytes);
            prepare_shell_input(&term, &mut editor, &mut editing);
            assert_eq!(editor.view(&settings).text, "draft");
            assert!(editing.is_suspended());
        }
        term.process(b"\x1b]133;B;term41=local\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editor.is_empty());
        assert!(!editing.is_suspended());
    }

    #[test]
    fn acquire_only_an_empty_marked_prompt_and_release_for_output() {
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("test-token"));
        let mut editor = CommandEditor::new();
        let mut editing = ShellEditing::default();
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editing.sent.is_none());
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07already typed");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editing.sent.is_none());
        term.process(
            b"\r\n\x1b]133;A;term41=test-token;bash=1\x07$ \x1b]133;B;term41=test-token\x07",
        );
        let prompt = term.shell_prompt_id();
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert_eq!(editing.sent, Some((String::new(), 0)));
        assert!(!editing.is_suspended());
        apply_input(
            &mut editor,
            EditorInput::Insert("echo hello".into()),
            &EditorSettings::default(),
        );
        term.process(b"echo hello");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(!editor.is_empty());
        term.process(b"\r\x1b[2K\x1b]133;A;term41=test-token;bash=1\x07$ ");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(!editing.is_suspended());
        term.process(b"\x1b]133;B;term41=test-token\x07echo hello");
        assert_eq!(term.shell_prompt_id(), prompt);
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert_eq!(editor.view(&EditorSettings::default()).text, "echo hello");
        term.process(b"\r\n\x1b]133;C\x07hello\r\n");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editing.is_suspended());
        term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(!editing.is_suspended());
        assert!(editor.is_empty());
    }

    #[test]
    fn powershell_clear_screen_preserves_the_owned_draft_across_output_chunks() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(
            b"\x1b]133;A;term41=test-token;powershell=1\x07PS> \x1b]133;B;term41=test-token\x07",
        );
        let prompt = term.shell_prompt_id().unwrap();
        let mut editor = CommandEditor::new();
        let mut editing = ShellEditing::default();
        let settings = EditorSettings::default();
        prepare_shell_input(&term, &mut editor, &mut editing);
        let draft = "Write-Output draft";
        apply_input(&mut editor, EditorInput::Insert(draft.into()), &settings);
        editing.sent = Some((draft.into(), draft.len()));
        term.process(draft.as_bytes());

        for chunk in [
            b"\x1b[2J\x1b[?25l\x1b[1;1H".as_slice(),
            b"\x1b]133;A;term41=test-token;powershell=1\x07PS> ",
            b"\x1b]133;B;term41=test-token\x07",
            draft.as_bytes(),
        ] {
            term.process(chunk);
            prepare_shell_input(&term, &mut editor, &mut editing);
            assert_eq!(editing.prompt, Some(prompt));
            assert_eq!(editing.sent, Some((draft.into(), draft.len())));
            assert!(!editing.is_suspended());
            assert_eq!(editor.view(&settings).text, draft);
        }
        assert_eq!(term.shell_prompt_id(), Some(prompt));

        term.process(b"\r\n\x1b]133;A;term41=test-token;powershell=2\x07PS> \x1b]133;B;term41=test-token\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert_ne!(editing.prompt, Some(prompt));
        assert_eq!(editing.prompt, term.shell_prompt_id());
        assert!(!editing.is_suspended());
        assert!(editor.is_empty());
    }

    #[test]
    fn fresh_authenticated_prompt_reacquires_editing_on_the_same_row() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let old_row = terminal41::view::shell_prompt_document_row(&term);
        let mut editor = CommandEditor::new();
        let mut editing = ShellEditing::default();
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(!editing.is_suspended());
        editing.ownership = ShellEditOwnership::Suspended {
            fish_abbreviation_handoff: false,
        };
        term.process(b"\x1b]133;B;term41=test-token\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editing.is_suspended());
        term.process(b"\r\x1b[2K\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        assert_eq!(terminal41::view::shell_prompt_document_row(&term), old_row);
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(!editing.is_suspended());
    }

    #[cfg(unix)]
    #[test]
    fn a_confirmed_cursor_move_preserves_redo_on_write_failure() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let (mut endpoint, _reader) = ready_echo_pty(ViewId(1), term.inner);
        adopt_shell_input(&mut endpoint);
        let settings = EditorSettings::default();
        for input in [
            EditorInput::Insert("abc".into()),
            EditorInput::Paste("def".into()),
            EditorInput::Undo,
        ] {
            apply_input(&mut endpoint.shell_editor.editor, input, &settings);
            let mut view = endpoint.shell_editor.editor.displayed_view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
                Ok(true)
            );
        }

        let sent_buffer = endpoint
            .shell_editor
            .editing
            .sent
            .as_ref()
            .unwrap()
            .0
            .as_ptr();
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::MoveLeft,
            &settings,
        );
        let mut view = endpoint.shell_editor.editor.displayed_view(&settings);
        assert_eq!(
            sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
            Ok(true)
        );
        let (sent, cursor) = endpoint.shell_editor.editing.sent.as_ref().unwrap();
        assert_eq!((sent.as_str(), *cursor), ("abc", 2));
        assert_eq!(sent.as_ptr(), sent_buffer);

        endpoint.writer.shutdown();
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::Redo,
            &settings,
        );
        let mut view = endpoint.shell_editor.editor.displayed_view(&settings);
        assert_eq!(
            sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
            Err("terminal input queue is full or closed")
        );
        let restored = endpoint.shell_editor.editor.view(&settings);
        assert_eq!((restored.text.as_str(), restored.cursor), ("abc", 2));

        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::Redo,
            &settings,
        );
        assert_eq!(endpoint.shell_editor.editor.view(&settings).text, "abcdef");
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::Undo,
            &settings,
        );
        let restored = endpoint.shell_editor.editor.view(&settings);
        assert_eq!((restored.text.as_str(), restored.cursor), ("abc", 2));
    }

    #[cfg(unix)]
    #[test]
    fn rejected_vim_delete_preserves_the_draft_and_consumes_the_operator() {
        use commands41::EditOutcome;

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let (mut endpoint, _reader) = ready_echo_pty(ViewId(1), term.inner);
        adopt_shell_input(&mut endpoint);
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        let draft = "echo caf\u{e9}";
        for (key, policy) in [
            (VimKey::Text("i".into()), ShellEditPolicy::Local),
            (VimKey::Text(draft.into()), ShellEditPolicy::Local),
            (VimKey::Escape, ShellEditPolicy::KeepVimMode),
            (VimKey::Text("d".into()), ShellEditPolicy::Local),
        ] {
            assert_eq!(
                apply_input(
                    &mut endpoint.shell_editor.editor,
                    EditorInput::Vim(key),
                    &settings
                ),
                EditOutcome::Updated
            );
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, policy, None),
                Ok(true)
            );
        }
        let confirmed = endpoint.shell_editor.editor.view(&settings);
        assert_eq!(confirmed.text, draft);

        assert_eq!(
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Vim(VimKey::Text("d".into())),
                &settings,
            ),
            EditOutcome::Updated
        );
        let mut view = endpoint.shell_editor.editor.view(&settings);
        assert!(view.text.is_empty());
        assert_eq!(
            sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
            Err("This edit requires the shell's own editing keys")
        );

        let view = endpoint.shell_editor.editor.view(&settings);
        assert_eq!(view.text, confirmed.text);
        assert_eq!(view.cursor, confirmed.cursor);
        assert!(!endpoint.shell_editor.editor.is_vim_insert_mode());
        assert_eq!(
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Vim(VimKey::Text("i".into())),
                &settings,
            ),
            EditOutcome::Updated
        );
        assert!(endpoint.shell_editor.editor.is_vim_insert_mode());
    }

    #[test]
    #[cfg(unix)]
    fn suspending_the_submitted_prompt_does_not_suspend_a_new_prompt() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let tab = crate::window_host::ViewId(1);
        let (mut endpoint, _reader) =
            super::super::test_support::test_pty(tab, term.inner, "exec cat");
        adopt_shell_input(&mut endpoint);
        assert!(shell_editing_active(&endpoint));
        let submitted = endpoint.terminal.lock().shell_prompt_id();
        terminal41::TerminalProcessor::new().process_bytes(
            &mut endpoint.terminal.lock(),
            b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07",
        );
        assert_ne!(endpoint.terminal.lock().shell_prompt_id(), submitted);
        suspend_shell_editing_at(&mut endpoint.shell_editor.editing, submitted);
        adopt_shell_input(&mut endpoint);
        assert!(shell_editing_active(&endpoint));
    }

    #[test]
    #[cfg(unix)]
    fn fish_typing_preserves_quotes_without_bracketed_paste() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let prompt = term.shell_prompt_id();
        let (mut endpoint, mut reader) = ready_echo_pty(ViewId(1), term.inner);
        let timeout = Duration::from_secs(5);
        endpoint.shell_editor.shell = Some(hooks41::Shell::Fish);
        adopt_shell_input(&mut endpoint);
        let paste_target = endpoint.paste_target(&endpoint.terminal.lock());
        let settings = EditorSettings::default();
        let command = "echo 'hello'";

        for ch in command.chars() {
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Insert(ch.to_string()),
                &settings,
            );
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
                Ok(true)
            );
        }
        for text in ["\n", "\tother", "\nother"] {
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Insert(text.into()),
                &settings,
            );
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert!(
                sync_shell_input(
                    &mut endpoint,
                    &mut view,
                    ShellEditPolicy::Paste,
                    Some(paste_target),
                )
                .is_err()
            );
            let restored = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                (restored.text.as_str(), restored.cursor),
                (command, command.len())
            );
        }
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::Insert(" 'world'".into()),
            &settings,
        );
        let mut view = endpoint.shell_editor.editor.view(&settings);
        assert_eq!(
            sync_shell_input(
                &mut endpoint,
                &mut view,
                ShellEditPolicy::Paste,
                Some(paste_target),
            ),
            Ok(true)
        );
        submit_shell_input(
            &mut endpoint,
            prompt,
            view.text,
            &config41::CommandEditorConfig::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"\r", timeout),
            b"echo 'hello' 'world'\r"
        );
    }

    #[cfg(unix)]
    #[test]
    fn deferred_editor_actions_cannot_write_to_a_newly_adopted_prompt() {
        use super::super::test_support::capture_pty_input;

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let (mut endpoint, mut reader) = ready_echo_pty(ViewId(1), term.inner);
        let (original, _) = prepare_editor_paste(&mut endpoint, None).unwrap().unwrap();

        // The original paste passed validation, but the shell and editor now
        // agree on a different prompt before the edit reaches the PTY.
        terminal41::TerminalProcessor::new().process_bytes(
            &mut endpoint.terminal.lock(),
            b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07",
        );
        let (current, _) = prepare_editor_paste(&mut endpoint, None).unwrap().unwrap();
        assert!(original != current);

        let settings = EditorSettings::default();
        for (input, policy) in [
            (
                EditorInput::Paste("clipboard text".into()),
                ShellEditPolicy::Paste,
            ),
            (
                EditorInput::Insert("queued key".into()),
                ShellEditPolicy::Local,
            ),
        ] {
            apply_input(&mut endpoint.shell_editor.editor, input, &settings);
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, policy, Some(original)),
                Err(PASTE_TARGET_CHANGED)
            );
            assert!(endpoint.shell_editor.editor.is_empty());
        }
        let current_prompt = endpoint.terminal.lock().shell_prompt_id();
        assert_eq!(
            submit_shell_input(
                &mut endpoint,
                current_prompt,
                String::new(),
                &config41::CommandEditorConfig::default(),
                Some(original),
            ),
            Err(PASTE_TARGET_CHANGED)
        );
        assert!(shell_editing_active(&endpoint));
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            b"|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fish_escape_cancels_the_live_draft_without_replaying_backspaces() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(
            b"\x1b]133;A;term41=test-token;fish=1;abbreviations=1\x07$ \x1b]133;B;term41=test-token\x07",
        );
        let (mut endpoint, mut reader) = ready_echo_pty(ViewId(1), term.inner);
        endpoint.shell_editor.shell = Some(hooks41::Shell::Fish);
        adopt_shell_input(&mut endpoint);
        let settings = EditorSettings::default();
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::Insert("ll".into()),
            &settings,
        );
        let mut view = endpoint.shell_editor.editor.view(&settings);
        assert_eq!(
            sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
            Ok(true)
        );
        assert!(shell_editing_active(&endpoint));
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::Insert(" ".into()),
            &settings,
        );
        let mut view = endpoint.shell_editor.editor.view(&settings);
        assert_eq!(
            sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
            Ok(true)
        );
        assert!(!shell_editing_active(&endpoint));
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ll ", timeout), b"ll ");
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut endpoint.terminal.lock(), b"ls -l ");

        assert_eq!(cancel_fish_abbreviation_handoff(&mut endpoint), Ok(true));
        assert_eq!(read_pty_until(&mut reader, b"\x03", timeout), b"\x03");
        assert!(endpoint.shell_editor.editor.is_empty());
        assert!(!shell_editing_active(&endpoint));

        terminal41::TerminalProcessor::new().process_bytes(
            &mut endpoint.terminal.lock(),
            b"\r\x1b[2K\x1b]133;A;term41=test-token;fish=2\x07$ \x1b]133;B;term41=test-token\x07",
        );
        adopt_shell_input(&mut endpoint);
        assert!(shell_editing_active(&endpoint));
    }

    #[cfg(unix)]
    #[test]
    fn fish_abbreviation_boundary_hands_following_keys_to_the_shell() {
        use winit::keyboard::KeyCode;
        use winit::keyboard::KeyLocation;
        use winit::keyboard::NamedKey;
        use winit::keyboard::PhysicalKey;

        use super::super::input::handle_key_press;
        use super::super::keyboard::handle_key_release;

        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(
            b"\x1b]133;A;term41=test-token;fish=1;abbreviations=list:ll\x07$ \x1b]133;B;term41=test-token\x07",
        );
        let (mut endpoint, mut reader) = ready_echo_pty(tab, term.inner);
        endpoint.shell_editor.shell = Some(hooks41::Shell::Fish);
        let (mut host, _) = headless_host();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        let press = |host: &mut super::super::WindowHost, key: Key, code, text| {
            let physical = PhysicalKey::Code(code);
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key,
                text,
            );
            handle_key_release(host, physical);
        };
        for (text, code) in [
            ("l", KeyCode::KeyL),
            ("l", KeyCode::KeyL),
            (" ", KeyCode::Space),
        ] {
            press(
                &mut host,
                Key::Character(text.into()),
                code,
                Some(text.into()),
            );
        }
        assert!(!shell_editing_active(&host.input.endpoints[&tab]));
        assert!(
            !host
                .render
                .input_state
                .lock()
                .command_editor_views
                .contains_key(&tab)
        );

        press(
            &mut host,
            Key::Character("c".into()),
            KeyCode::KeyC,
            Some("c".into()),
        );
        for (key, code) in [
            (NamedKey::Tab, KeyCode::Tab),
            (NamedKey::ArrowLeft, KeyCode::ArrowLeft),
            (NamedKey::Backspace, KeyCode::Backspace),
            (NamedKey::Enter, KeyCode::Enter),
        ] {
            press(&mut host, Key::Named(key), code, None);
        }
        assert_eq!(
            read_pty_until(&mut reader, b"\r", Duration::from_secs(5)),
            b"ll c\t\x1b[D\x7f\r"
        );
        let editing = &host.input.endpoints[&tab].shell_editor.editing;
        assert!(!editing.has_fish_abbreviation_handoff());
        assert!(editing.submission.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_fish_draft_keeps_local_editing_and_history() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;P;term41=test-token;file://localhost/\x07");
        term.process(
            b"\x1b]133;A;term41=test-token;fish=1;abbreviations=list:ll\x07$ \x1b]133;B;term41=test-token\x07",
        );
        let prompt = term.shell_prompt_id();
        let (mut endpoint, mut reader) = ready_echo_pty(ViewId(1), term.inner);
        endpoint.shell_editor.shell = Some(hooks41::Shell::Fish);
        adopt_shell_input(&mut endpoint);
        let settings = EditorSettings::default();
        for text in ["echo", " ", "hi"] {
            apply_input(
                &mut endpoint.shell_editor.editor,
                EditorInput::Insert(text.into()),
                &settings,
            );
            let mut view = endpoint.shell_editor.editor.view(&settings);
            assert_eq!(
                sync_shell_input(&mut endpoint, &mut view, ShellEditPolicy::Local, None),
                Ok(true)
            );
            assert!(shell_editing_active(&endpoint));
        }
        let command = endpoint.shell_editor.editor.take_submission();
        assert_eq!(command, "echo hi");
        submit_shell_input(
            &mut endpoint,
            prompt,
            command,
            &config41::CommandEditorConfig::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"\r", Duration::from_secs(5)),
            b"echo hi\r"
        );
        terminal41::TerminalProcessor::new().process_bytes(
            &mut endpoint.terminal.lock(),
            b"\x1b]133;C;term41=test-token;fish-history-pending\x07\x1b]133;D;0;term41=test-token;fish-history\x07",
        );
        assert!(confirm_shell_submission(&mut endpoint).is_some());
        apply_input(
            &mut endpoint.shell_editor.editor,
            EditorInput::HistoryPrevious,
            &settings,
        );
        assert_eq!(endpoint.shell_editor.editor.view(&settings).text, "echo hi");
    }

    #[cfg(unix)]
    #[test]
    fn vim_normal_clipboard_paste_leaves_the_cursor_on_the_last_character() {
        use winit::keyboard::ModifiersState;

        use super::super::input::editor::EditorInputOrigin;
        use super::super::input::editor::handle_command_editor_input;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let mut reader = attach_echo_pty(&mut host, tab, term.inner);

        {
            let mut state = host.render.input_state.lock();
            std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
            std::sync::Arc::make_mut(&mut state.command_editor_config).vim_mode = true;
        }

        let timeout = Duration::from_secs(5);
        assert_eq!(
            insert_command_editor_text(&mut host, tab, "abc".into()),
            Ok(EditorPasteOutcome::Applied)
        );
        assert_eq!(
            read_pty_until(&mut reader, b"\x1b[D", timeout),
            b"abc\x1b[D"
        );
        assert!(
            handle_command_editor_input(
                &mut host,
                tab,
                &Key::Character("h".into()),
                ModifiersState::empty(),
                None,
                EditorInputOrigin::Keyboard,
                None,
            )
            .unwrap()
        );
        assert_eq!(read_pty_until(&mut reader, b"\x1b[D", timeout), b"\x1b[D");
        assert_eq!(
            insert_command_editor_text(&mut host, tab, "XY".into()),
            Ok(EditorPasteOutcome::Applied)
        );
        assert_eq!(read_pty_until(&mut reader, b"\x1b[D", timeout), b"XY\x1b[D");
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab].cursor,
            2
        );
        assert!(
            handle_command_editor_input(
                &mut host,
                tab,
                &Key::Character("x".into()),
                ModifiersState::empty(),
                None,
                EditorInputOrigin::Keyboard,
                None,
            )
            .unwrap()
        );
        let delete = b"\x1b[C\x7f";
        assert_eq!(read_pty_until(&mut reader, delete, timeout), delete);
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab].text,
            "aXbc"
        );
    }

    #[test]
    #[cfg(unix)]
    fn batched_shell_transition_discards_the_previous_prompt_draft() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let mut reader = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        assert_eq!(
            insert_command_editor_text(&mut host, tab, "old draft".into()),
            Ok(EditorPasteOutcome::Applied)
        );
        assert_eq!(
            read_pty_until(&mut reader, b"old draft", timeout),
            b"old draft"
        );
        let mut processor = terminal41::TerminalProcessor::new();
        let effects = {
            let mut terminal = host.input.endpoints[&tab].terminal.lock();
            let old_prompt = terminal.shell_prompt_id().unwrap();
            let effects = processor.process_bytes(
                &mut terminal,
                b"old draft\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07",
            );
            assert_ne!(terminal.shell_prompt_id().unwrap(), old_prompt);
            effects
        };
        apply_terminal_effects(&mut host, tab, effects);

        let endpoint = &host.input.endpoints[&tab];
        assert!(shell_editing_active(endpoint));
        assert!(endpoint.shell_editor.editor.is_empty());
        assert!(
            host.render.input_state.lock().command_editor_views[&tab]
                .text
                .is_empty()
        );
        assert_eq!(
            insert_command_editor_text(&mut host, tab, "new draft".into()),
            Ok(EditorPasteOutcome::Applied)
        );
        assert_eq!(
            read_pty_until(&mut reader, b"new draft", timeout),
            b"new draft"
        );
    }

    #[test]
    #[cfg(unix)]
    fn saves_history_only_when_the_submitted_prompt_does_not_disable_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("term41-history.sqlite3");
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        let tab = ViewId(1);
        let (endpoint, mut reader) = ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        let terminal = endpoint.terminal.clone();
        let (mut host, _) = headless_host();
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                path.clone(),
                crate::app_events::WindowEventSender::discarded_for_test(),
            );
        assert!(host.command.history_writer.is_running());
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let mut processor = terminal41::TerminalProcessor::new();
        let config = config41::CommandEditorConfig {
            enabled: true,
            ..Default::default()
        };
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        let mut most_recent = "";
        for (report, shell, policy, completion, command, save) in [
            ("", "", "", "D;0", "echo no history report", true),
            (
                "\x1b]133;H;term41=test-token;unknown\x07",
                "",
                "",
                "D;0",
                "echo unknown report",
                true,
            ),
            (
                "\x1b]133;H;term41=wrong;disabled\x07",
                "",
                "",
                "D;0",
                "echo wrong token",
                true,
            ),
            (
                "\x1b]133;H;term41=test-token;disabled\x07",
                "",
                "",
                "D;0",
                "echo disabled",
                false,
            ),
            ("", "", "", "D;0", " echo leading space", false),
            (
                "",
                ";term41=test-token;zsh=1",
                ";zsh-history-filtered",
                "D;0",
                "echo zsh filtered",
                false,
            ),
            (
                "",
                ";term41=test-token;zsh=2",
                "",
                "D;0",
                "echo zsh unknown",
                false,
            ),
            (
                "",
                ";term41=test-token;zsh=3",
                ";zsh-history=echo%20zsh%20allowed",
                "D;0",
                "echo zsh allowed",
                true,
            ),
            (
                "",
                ";term41=test-token;zsh=4",
                ";zsh-history=echo%20zsh%20allowed",
                "D;0",
                "!!",
                false,
            ),
            (
                "",
                ";term41=test-token;powershell=1",
                ";powershell-history-unknown",
                "D;0",
                "Write-Output powershell",
                false,
            ),
            (
                "\x1b]133;H;term41=test-token;disabled\x07",
                ";term41=test-token;fish=1",
                ";fish-history-pending",
                "D;0;term41=test-token;fish-history",
                "echo fish private at prompt",
                false,
            ),
            (
                "",
                ";term41=test-token;fish=2",
                ";fish-history-pending",
                "D;0;term41=test-token;fish-history-disabled",
                "echo fish private during command",
                false,
            ),
            (
                "",
                ";term41=test-token;fish=3",
                ";fish-history-pending",
                "D;0;term41=wrong;fish-history",
                "echo fish unauthenticated completion",
                false,
            ),
            (
                "",
                ";term41=test-token;fish=4",
                "",
                "D;0",
                "echo fish missing permission",
                false,
            ),
            (
                "",
                ";term41=test-token;fish=5",
                ";fish-history-pending",
                "",
                "echo fish next prompt without a result",
                false,
            ),
            (
                "",
                ";term41=test-token;fish=6",
                ";fish-history-pending",
                "D;0;term41=test-token;fish-history",
                "echo fish allowed",
                true,
            ),
        ] {
            let prompt = format!(
                "\r\n{report}\x1b]133;P;term41=test-token;file://localhost{}\x07\x1b]133;A{shell}\x07$ \
                 \x1b]133;B;term41=test-token\x07",
                root.path().display(),
            );
            processor.process_bytes(&mut terminal.lock(), prompt.as_bytes());
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            adopt_shell_input(endpoint);
            let prompt = terminal.lock().shell_prompt_id();
            submit_shell_input(endpoint, prompt, command.into(), &config, None).unwrap();
            assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");

            let execution = format!("\x1b]133;C;term41=test-token{policy}\x07");
            let effects = processor.process_bytes(&mut terminal.lock(), execution.as_bytes());
            if policy == ";fish-history-pending" {
                apply_terminal_effects(&mut host, tab, effects);
                assert_ne!(terminal.lock().last_executed_shell_prompt(), prompt);
                handle_ime_commit(&mut host, "running input");
                assert_eq!(
                    read_pty_until(&mut reader, b"running input", timeout),
                    b"running input"
                );
                let endpoint = &host.input.endpoints[&tab];
                assert_eq!(
                    endpoint.shell_editor.editing.submission.is_some(),
                    report.is_empty()
                );
                let mut editor = endpoint.shell_editor.editor.clone();
                let settings = EditorSettings::default();
                apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
                assert_eq!(editor.view(&settings).text, most_recent);
            }
            let completion = if completion.is_empty() {
                String::new()
            } else {
                format!("\x1b]133;{completion}\x07")
            };
            let next_prompt =
                format!("{completion}\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
            let effects = processor.process_bytes(&mut terminal.lock(), next_prompt.as_bytes());
            apply_terminal_effects(&mut host, tab, effects);
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.shell_editor.editing.submission.is_none());
            let mut editor = endpoint.shell_editor.editor.clone();
            let settings = EditorSettings::default();
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
            if save {
                most_recent = command;
            }
            assert_eq!(editor.view(&settings).text, most_recent);
        }
        let (send, receive) = std::sync::mpsc::channel();
        assert!(host.command.history_writer.submit(move |store| {
            send.send(history41::all_commands(store.unwrap()).unwrap())
                .unwrap();
        }));
        let mut saved: Vec<_> = receive
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
            .into_iter()
            .map(|entry| entry.command)
            .collect();
        saved.sort_unstable();
        assert_eq!(
            saved,
            [
                "echo fish allowed",
                "echo no history report",
                "echo unknown report",
                "echo wrong token",
                "echo zsh allowed"
            ]
        );
    }

    #[test]
    #[cfg(unix)]
    fn native_fish_continuation_invalidates_the_submission_before_execution() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A;term41=test-token;fish=1\x07$ \x1b]133;B;term41=test-token\x07");
        let tab = ViewId(1);
        let (mut endpoint, mut reader) = ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        adopt_shell_input(&mut endpoint);
        let terminal = endpoint.terminal.clone();
        let prompt = terminal.lock().shell_prompt_id();
        let config = config41::CommandEditorConfig {
            enabled: true,
            ..Default::default()
        };
        submit_shell_input(&mut endpoint, prompt, "echo '".into(), &config, None).unwrap();
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");
        assert!(endpoint.shell_editor.editing.submission.is_some());

        let (mut host, _) = headless_host();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.render.input_state.lock().command_editor_config = config.into();
        handle_ime_commit(&mut host, "continued'");
        assert_eq!(
            read_pty_until(&mut reader, b"continued'", timeout),
            b"continued'"
        );
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert!(endpoint.shell_editor.editing.submission.is_none());

        terminal41::TerminalProcessor::new().process_bytes(
            &mut terminal.lock(),
            b"\x1b]133;C;term41=test-token;fish-history-pending\x07\x1b]133;D;0;term41=test-token;fish-history\x07",
        );
        assert!(terminal.lock().shell_prompt_allows_history(prompt.unwrap()));
        assert!(confirm_shell_submission(endpoint).is_none());
        let mut editor = endpoint.shell_editor.editor.clone();
        let settings = EditorSettings::default();
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
        assert!(editor.is_empty());
    }

    #[test]
    fn different_nonempty_prompt_invalidates_the_draft_without_taking_ownership() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let mut editor = CommandEditor::new();
        let mut editing = ShellEditing::default();
        prepare_shell_input(&term, &mut editor, &mut editing);
        apply_input(
            &mut editor,
            EditorInput::Insert("old draft".into()),
            &EditorSettings::default(),
        );
        editing.sent = Some(("old draft".into(), 9));
        editing.confirmed = Some(editor.clone());

        term.process(b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07already typed");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editor.is_empty());
        assert!(editing.sent.is_none());
        assert!(editing.confirmed.is_none());
    }

    #[test]
    fn suspended_prompt_and_alternate_screen_do_not_reacquire_input() {
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("test-token"));
        let mut editor = CommandEditor::new();
        let mut editing = ShellEditing::default();
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        editing.ownership = ShellEditOwnership::Suspended {
            fish_abbreviation_handoff: false,
        };
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editing.is_suspended());
        term.process(b"\x1b[?1049h\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        prepare_shell_input(&term, &mut editor, &mut editing);
        assert!(editing.is_suspended());
    }

    #[test]
    fn ordinary_prompt_markers_never_activate_local_editing() {
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let mut editing = ShellEditing::default();
        prepare_shell_input(&term, &mut CommandEditor::new(), &mut editing);
        assert!(editing.sent.is_none());
        assert!(command_editor_input_context_from_mirror(&term.input_mirror()).is_none());
    }
}
