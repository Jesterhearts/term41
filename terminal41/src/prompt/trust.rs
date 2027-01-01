use std::path::PathBuf;
use std::sync::Arc;

use osc41::directory;
use osc41::directory::DirectoryAction;
use osc41::split_key_value;
use osc41::split_osc;
use utils41::Instant;

use crate::ShellIntegrationPhase;
use crate::hex;
use crate::metadata::RightPrompt;
use crate::osc::shell_integration::ShellIntegrationAction;
use crate::osc::shell_integration::ShellMarker;

pub(crate) struct ShellTransition {
    pub(crate) observation: MarkerObservation,
    pub(crate) right_prompt: Option<RightPrompt>,
    pub(crate) executed_prompt_changed: bool,
}

/// The effective history source reported by an authenticated shell prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellHistoryFile {
    Bash(PathBuf),
    BashLines(PathBuf),
    BashUnframed {
        path: PathBuf,
        timestamp_marker: u8,
    },
    BashCustom {
        path: PathBuf,
        timestamp_marker: u8,
        history_lines: bool,
    },
    Zsh(PathBuf),
    Fish(PathBuf),
    Atuin(PathBuf),
    PowerShell(PathBuf),
    Disabled,
}

impl ShellHistoryFile {
    pub fn path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Bash(path)
            | Self::BashLines(path)
            | Self::BashUnframed { path, .. }
            | Self::BashCustom { path, .. }
            | Self::Zsh(path)
            | Self::Fish(path)
            | Self::PowerShell(path) => Some(path),
            Self::Atuin(_) | Self::Disabled => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

/// Fish abbreviation capability hint reported by an authenticated prompt hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FishAbbreviationHint {
    /// Any token may expand as a Fish abbreviation.
    Any,
    /// Comma-separated literal abbreviation names.
    LiteralNames(Box<str>),
}

impl FishAbbreviationHint {
    /// Whether this hint indicates a Fish abbreviation may match `draft`.
    pub fn may_match(
        &self,
        draft: &str,
    ) -> bool {
        match self {
            Self::Any => true,
            Self::LiteralNames(names) => {
                // Fish matches the raw token. Contiguous ASCII word characters
                // cannot straddle a token boundary; treat punctuation as a
                // possible boundary without duplicating Fish's tokenizer.
                let is_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
                names.split(',').any(|name| {
                    if name.chars().all(is_word) {
                        draft.split(|ch| !is_word(ch)).any(|part| part == name)
                    } else {
                        draft.contains(name)
                    }
                })
            }
        }
    }
}

fn parse_fish_abbreviations(capabilities: &[u8]) -> Option<FishAbbreviationHint> {
    let value = capabilities.strip_prefix(b"abbreviations=")?;
    let Some(names) = value.strip_prefix(b"list:") else {
        return Some(FishAbbreviationHint::Any);
    };
    if names.len() > 512 {
        return Some(FishAbbreviationHint::Any);
    }
    let Ok(names) = std::str::from_utf8(names) else {
        return Some(FishAbbreviationHint::Any);
    };
    let valid = names.split(',').all(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+'))
    });
    Some(if valid {
        FishAbbreviationHint::LiteralNames(names.into())
    } else {
        FishAbbreviationHint::Any
    })
}

#[derive(Default)]
enum HookOutput {
    #[default]
    Unverified,
    Running {
        prompt_id: u64,
        command: Option<String>,
    },
    AwaitingHookFinish {
        command: Option<String>,
    },
    Archived {
        started: Instant,
        command: Option<String>,
    },
    Finished,
}

#[derive(Default)]
pub(crate) struct ShellPromptTrust {
    pub(crate) config: PromptAuthConfig,
    pub(crate) history: ExecutionHistoryState,
    pub(crate) draft: ActivePromptDraft,
    pub(crate) pending: PendingExecution,
}

#[derive(Default)]
pub(crate) struct PromptAuthConfig {
    token: Option<String>,
    /// Older hooks authenticate B only. Keep ordinary A cleanup until a
    /// verified A arrives.
    pub(crate) uses_hook_prompt_starts: bool,
    pub(crate) prompt_id: u64,
}

#[derive(Default)]
pub(crate) struct ExecutionHistoryState {
    pub(crate) executed_prompt: Option<(u64, bool)>,
    /// History text reported by Bash or Zsh for `executed_prompt`.
    pub(crate) accepted_history_text: Option<Arc<str>>,
}

#[derive(Clone, Copy)]
pub(crate) struct PendingExecutionPrompt {
    pub(crate) prompt_id: u64,
    pub(crate) shell: Option<PromptShell>,
    pub(crate) allows_history: bool,
}

#[derive(Default)]
pub(crate) struct PendingExecution {
    output: HookOutput,
    pub(crate) execution_prompt: Option<PendingExecutionPrompt>,
    fish_execution_allows_history: Option<bool>,
}

#[derive(Default)]
pub(crate) struct ActivePromptDraft {
    pub(crate) authenticated: bool,
    drawing_hooked_prompt: bool,
    prompt_serial: Option<(PromptShell, u64)>,
    pub(crate) bash_multiline_replay: bool,
    pub(crate) fish_abbreviations: Option<Arc<FishAbbreviationHint>>,
    redrawing_prompt: bool,
    pending_directory: Option<(PathBuf, PathBuf)>,
    pub(crate) directory: Option<Arc<(PathBuf, PathBuf)>>,
    pending_history: Option<ShellHistoryFile>,
    pub(crate) history: Option<Arc<ShellHistoryFile>>,
}

impl std::fmt::Debug for ShellPromptTrust {
    fn fmt(
        &self,
        fmt: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        fmt.debug_struct("ShellPromptTrust")
            .field("authenticated", &self.draft.authenticated)
            .finish_non_exhaustive()
    }
}

pub(crate) enum MarkerObservation {
    Ignore,
    Apply,
    UnpromptedOutputStart,
    ArchivedFinish {
        id: u64,
        exit: i32,
        started: Instant,
        command: Option<String>,
    },
    AuthenticatedFinish {
        exit: i32,
        command: Option<String>,
    },
}

impl ShellPromptTrust {
    pub(crate) fn fish_abbreviation_may_match(
        &self,
        draft: &str,
    ) -> bool {
        self.draft
            .fish_abbreviations
            .as_ref()
            .is_some_and(|hint| hint.may_match(draft))
    }

    pub(crate) fn reset_prompt(&mut self) {
        self.draft = ActivePromptDraft::default();
        self.pending = PendingExecution::default();
    }

    pub(crate) fn set_token(
        &mut self,
        token: Option<&str>,
    ) {
        self.config.token = token.map(str::to_owned);
        self.config.uses_hook_prompt_starts = false;
        self.history = ExecutionHistoryState::default();
        self.reset_prompt();
    }

    pub(crate) fn reset_prompt_for_screen_switch(&mut self) {
        self.draft = ActivePromptDraft::default();
        if self.pending.fish_execution_allows_history.is_none() {
            self.pending.execution_prompt = None;
        }
    }

    pub(crate) fn fish_prompt_awaiting_history(&self) -> Option<u64> {
        self.pending
            .fish_execution_allows_history
            .zip(self.pending.execution_prompt)
            .map(|(_, pending)| pending.prompt_id)
    }

    pub(crate) fn advance(
        &mut self,
        marker: &ShellMarker<'_>,
        metadata: &crate::TerminalMetadata,
        on_alt_screen: bool,
        cursor: Option<(u64, u32)>,
    ) -> ShellTransition {
        let executed_before = self.history.executed_prompt.map(|(id, _)| id);
        let mut right_prompt = None;
        let observation = match marker {
            ShellMarker::RightPrompt { edge, token } => {
                if let Some(position) = cursor {
                    right_prompt = self.right_prompt(edge, token, position, &metadata.right_prompt);
                }
                MarkerObservation::Ignore
            }
            _ if on_alt_screen => MarkerObservation::Apply,
            ShellMarker::Metadata {
                history,
                token,
                value,
            } => {
                self.observe_prompt_metadata(*history, token, value, metadata);
                MarkerObservation::Apply
            }
            ShellMarker::Lifecycle {
                hook,
                action,
                token,
                args,
            } => self.observe_lifecycle(*hook, *action, token, args, metadata, &mut right_prompt),
            _ => MarkerObservation::Apply,
        };
        ShellTransition {
            observation,
            right_prompt,
            executed_prompt_changed: executed_before
                != self.history.executed_prompt.map(|(id, _)| id),
        }
    }

    fn observe_lifecycle(
        &mut self,
        hook: bool,
        action: ShellIntegrationAction,
        token: &[u8],
        args: &[u8],
        metadata: &crate::TerminalMetadata,
        right_prompt: &mut Option<RightPrompt>,
    ) -> MarkerObservation {
        use ShellIntegrationAction::CommandFinished;
        use ShellIntegrationAction::CommandStart;
        use ShellIntegrationAction::OutputStart;
        use ShellIntegrationAction::PromptStart;

        let phase = metadata.shell_integration_phase;
        // A nested shell cannot move the hook's output boundaries until a new
        // prompt.
        match (&self.pending.output, action) {
            (HookOutput::Archived { .. }, CommandFinished { exit: Some(exit) })
                if hook && self.matches_token(token) =>
            {
                let HookOutput::Archived { started, command } =
                    std::mem::replace(&mut self.pending.output, HookOutput::Unverified)
                else {
                    unreachable!();
                };
                return MarkerObservation::ArchivedFinish {
                    id: self.config.prompt_id,
                    exit,
                    started,
                    command,
                };
            }
            (HookOutput::Archived { .. }, CommandFinished { .. }) => {
                return MarkerObservation::Ignore;
            }
            (HookOutput::Archived { .. }, CommandStart | OutputStart) => {
                self.pending.output = HookOutput::Unverified;
            }
            (HookOutput::Finished | HookOutput::AwaitingHookFinish { .. }, OutputStart)
                if hook && self.matches_token(token) =>
            {
                // A prompt theme can replace the prompt while the command hooks
                // keep running.
                *right_prompt = Some(RightPrompt::None);
                self.reset_prompt();
                return MarkerObservation::UnpromptedOutputStart;
            }
            (
                HookOutput::Running { .. }
                | HookOutput::AwaitingHookFinish { .. }
                | HookOutput::Finished,
                CommandStart | OutputStart,
            )
            | (HookOutput::Finished, CommandFinished { .. }) => return MarkerObservation::Ignore,
            _ => {}
        }
        if self.draft.drawing_hooked_prompt
            && phase == ShellIntegrationPhase::Prompt
            && hook
            && matches!(action, PromptStart | CommandStart)
            && !token.starts_with(b"term41=")
        {
            return MarkerObservation::Ignore;
        }
        *right_prompt = Some(RightPrompt::None);
        match action {
            CommandStart => self.observe_command_start(hook, phase, token),
            PromptStart => self.observe_prompt_start(hook, metadata, token, args),
            OutputStart => self.observe_output_start(hook, token, args),
            CommandFinished { exit } => self.observe_command_finish(hook, phase, exit, token, args),
        }
    }

    pub(crate) fn new_hook_prompt(&self) -> bool {
        self.draft.drawing_hooked_prompt && !self.draft.redrawing_prompt
    }

    pub(crate) fn replaces_output_start(&self) -> bool {
        matches!(self.pending.output, HookOutput::Running { .. })
            || self.pending.execution_prompt.is_some()
    }

    pub(crate) fn awaiting_hook_finish(&self) -> bool {
        matches!(self.pending.output, HookOutput::AwaitingHookFinish { .. })
    }

    pub(crate) fn running_prompt_id(&self) -> Option<u64> {
        match self.pending.output {
            HookOutput::Running { prompt_id, .. } => Some(prompt_id),
            _ => None,
        }
    }

    pub(crate) fn set_running_command(
        &mut self,
        command: Option<String>,
    ) {
        if let HookOutput::Running {
            command: running_command,
            ..
        } = &mut self.pending.output
        {
            *running_command = command;
        }
    }

    fn observe_prompt_metadata(
        &mut self,
        history: bool,
        token: &[u8],
        value: &[u8],
        metadata: &crate::TerminalMetadata,
    ) {
        if !self.matches_token(token) {
            return;
        }
        if history {
            self.draft.pending_history = parse_history_file(value);
        } else if let Some(path) = local_file_path(value) {
            let logical = metadata
                .current_directory
                .as_deref()
                .filter(|_| metadata.current_directory_is_local_uri);
            self.draft.pending_directory = Some((logical.unwrap_or(&path).to_owned(), path));
        }
    }

    fn observe_command_start(
        &mut self,
        hook_protocol: bool,
        phase: ShellIntegrationPhase,
        token: &[u8],
    ) -> MarkerObservation {
        let authenticated = hook_protocol
            && (phase == ShellIntegrationPhase::Prompt
                || phase == ShellIntegrationPhase::Command && self.draft.authenticated)
            && self.matches_token(token);
        if !authenticated {
            self.reset_prompt();
            return MarkerObservation::Apply;
        }
        let draft = &mut self.draft;
        draft.drawing_hooked_prompt = false;
        draft.authenticated = true;
        if phase == ShellIntegrationPhase::Prompt && !draft.redrawing_prompt {
            self.config.prompt_id = self.config.prompt_id.wrapping_add(1);
        }
        draft.redrawing_prompt = false;
        if let Some(directory) = draft.pending_directory.take()
            && !draft
                .directory
                .as_deref()
                .is_some_and(|current| same_directory_pair(current, &directory))
        {
            draft.directory = Some(Arc::new(directory));
        }
        if let Some(history) = draft.pending_history.take()
            && !draft
                .history
                .as_deref()
                .is_some_and(|current| same_history_file(current, &history))
        {
            draft.history = Some(Arc::new(history));
        }
        let shell =
            draft
                .prompt_serial
                .map(|(shell, _)| shell)
                .or(match draft.history.as_deref() {
                    Some(ShellHistoryFile::Zsh(_)) => Some(PromptShell::Zsh),
                    Some(ShellHistoryFile::PowerShell(_)) => Some(PromptShell::PowerShell),
                    _ => None,
                });
        let allows_history = draft.history.as_deref() != Some(&ShellHistoryFile::Disabled);
        self.pending.execution_prompt = Some(PendingExecutionPrompt {
            prompt_id: self.config.prompt_id,
            shell,
            allows_history,
        });
        MarkerObservation::Apply
    }

    fn observe_prompt_start(
        &mut self,
        hook_protocol: bool,
        metadata: &crate::TerminalMetadata,
        token: &[u8],
        shell_serial: &[u8],
    ) -> MarkerObservation {
        let (shell_serial, capabilities) = split_osc(shell_serial);
        let serial = (hook_protocol && self.matches_token(token))
            .then(|| parse_prompt_serial(shell_serial))
            .flatten();
        // A second precmd hook can emit D,A before our hook runs.
        // Accept a late finish until the new command starts.
        let previous = std::mem::replace(&mut self.pending.output, HookOutput::Unverified);
        self.pending.output = if let HookOutput::AwaitingHookFinish { command } = previous
            && serial.is_none()
            && let Some(started) = metadata
                .current_prompt_row
                .and_then(|row| metadata.command_metas.get(&row))
                .and_then(|meta| meta.started_at)
        {
            HookOutput::Archived { started, command }
        } else {
            HookOutput::Unverified
        };
        let draft = &mut self.draft;
        let phase = metadata.shell_integration_phase;
        let same_prompt = serial.is_some() && serial == draft.prompt_serial;
        if phase == ShellIntegrationPhase::Prompt && same_prompt {
            return MarkerObservation::Ignore;
        }
        draft.drawing_hooked_prompt = serial.is_some();
        draft.redrawing_prompt =
            draft.authenticated && phase == ShellIntegrationPhase::Command && same_prompt;
        draft.prompt_serial = serial;
        draft.bash_multiline_replay =
            matches!(serial, Some((PromptShell::Bash, _))) && capabilities == b"multiline-replay=1";
        let next_abbrevs = matches!(serial, Some((PromptShell::Fish, _)))
            .then(|| parse_fish_abbreviations(capabilities))
            .flatten();
        if draft.fish_abbreviations.as_deref() != next_abbrevs.as_ref() {
            draft.fish_abbreviations = next_abbrevs.map(Arc::new);
        }
        draft.authenticated = false;
        if draft.redrawing_prompt {
            return MarkerObservation::Apply;
        }
        self.pending.execution_prompt = None;
        self.pending.fish_execution_allows_history = None;
        draft.directory = None;
        draft.history = None;
        if serial.is_some() {
            self.config.uses_hook_prompt_starts = true;
        }
        MarkerObservation::Apply
    }

    fn observe_output_start(
        &mut self,
        hook_protocol: bool,
        token: &[u8],
        history: &[u8],
    ) -> MarkerObservation {
        let draft_allows_history =
            self.draft.history.as_deref() != Some(&ShellHistoryFile::Disabled);
        self.draft = ActivePromptDraft::default();
        self.pending.output = HookOutput::Unverified;
        if !hook_protocol || !self.matches_token(token) {
            return MarkerObservation::Apply;
        }
        let Some(pending) = self.pending.execution_prompt else {
            self.pending = PendingExecution::default();
            return MarkerObservation::Apply;
        };
        let history_enabled = pending.allows_history && draft_allows_history;
        self.pending.output = HookOutput::Running {
            prompt_id: pending.prompt_id,
            command: None,
        };
        if pending.shell == Some(PromptShell::Fish) && history == b"fish-history-pending" {
            self.pending.fish_execution_allows_history =
                Some(self.pending.fish_execution_allows_history.unwrap_or(true) && history_enabled);
            return MarkerObservation::Apply;
        }
        self.pending.execution_prompt = None;
        self.pending.fish_execution_allows_history = None;
        let next_history_text = history_enabled
            .then(|| {
                match pending.shell {
                    Some(PromptShell::Bash) => history.strip_prefix(b"bash-history="),
                    Some(PromptShell::Zsh) => history
                        .strip_prefix(b"zsh-history=")
                        .filter(|command| !command.is_empty()),
                    _ => None,
                }
                .and_then(|command| percent_encoding::percent_decode(command).decode_utf8().ok())
            })
            .flatten();
        if self.history.accepted_history_text.as_deref() != next_history_text.as_deref() {
            self.history.accepted_history_text =
                next_history_text.map(|text| Arc::from(text.as_ref()));
        }
        let record_history = match pending.shell {
            Some(PromptShell::Bash | PromptShell::Zsh) => {
                self.history.accepted_history_text.is_some()
            }
            Some(PromptShell::Fish | PromptShell::PowerShell) => false,
            None => history.is_empty(),
        };
        self.history.executed_prompt = Some((pending.prompt_id, history_enabled && record_history));
        MarkerObservation::Apply
    }

    fn observe_command_finish(
        &mut self,
        hook_protocol: bool,
        phase: ShellIntegrationPhase,
        exit: Option<i32>,
        token: &[u8],
        policy: &[u8],
    ) -> MarkerObservation {
        if hook_protocol
            && phase == ShellIntegrationPhase::Output
            && self.matches_token(token)
            && let Some(exit) = exit
        {
            if let Some(history_enabled) = self.pending.fish_execution_allows_history
                && let Some(PendingExecutionPrompt {
                    prompt_id: prompt,
                    shell: Some(PromptShell::Fish),
                    ..
                }) = self.pending.execution_prompt
            {
                self.history.accepted_history_text = None;
                self.history.executed_prompt =
                    Some((prompt, history_enabled && policy == b"fish-history"));
            }
            let command = match std::mem::replace(&mut self.pending.output, HookOutput::Finished) {
                HookOutput::Running { command, .. }
                | HookOutput::AwaitingHookFinish { command } => command,
                HookOutput::Unverified | HookOutput::Archived { .. } | HookOutput::Finished => None,
            };
            self.reset_prompt();
            self.pending.output = HookOutput::Finished;
            return MarkerObservation::AuthenticatedFinish { exit, command };
        }
        // An invalid finish cancels pending history permission. The hook can
        // still report the actual end of execution.
        self.draft = ActivePromptDraft::default();
        let output = match std::mem::replace(&mut self.pending.output, HookOutput::Unverified) {
            HookOutput::Unverified => HookOutput::Unverified,
            HookOutput::Running { command, .. }
            | HookOutput::AwaitingHookFinish { command }
            | HookOutput::Archived { command, .. } => HookOutput::AwaitingHookFinish { command },
            HookOutput::Finished => HookOutput::AwaitingHookFinish { command: None },
        };
        self.pending = PendingExecution {
            output,
            ..PendingExecution::default()
        };
        MarkerObservation::Apply
    }

    fn matches_token(
        &self,
        marker: &[u8],
    ) -> bool {
        marker.strip_prefix(b"term41=").is_some_and(|token| {
            self.config
                .token
                .as_ref()
                .is_some_and(|expected| token == expected.as_bytes())
        })
    }

    fn right_prompt(
        &self,
        edge: &[u8],
        token: &[u8],
        (row, col): (u64, u32),
        right_prompt: &RightPrompt,
    ) -> Option<RightPrompt> {
        if !self.draft.authenticated || !self.matches_token(token) {
            return None;
        }
        Some(match (edge, right_prompt) {
            (b"start", _) => RightPrompt::Drawing { row, col },
            (
                b"end",
                RightPrompt::Drawing {
                    row: start_row,
                    col: start,
                },
            ) if *start_row == row && *start < col => RightPrompt::Drawn {
                row,
                cols: *start..col,
            },
            (b"end", _) => RightPrompt::None,
            _ => return None,
        })
    }
}

fn parse_prompt_serial(args: &[u8]) -> Option<(PromptShell, u64)> {
    let (shell, serial) = split_key_value(args)?;
    let shell = match shell {
        b"bash" => PromptShell::Bash,
        b"zsh" => PromptShell::Zsh,
        b"fish" => PromptShell::Fish,
        b"powershell" => PromptShell::PowerShell,
        _ => return None,
    };
    Some((shell, std::str::from_utf8(serial).ok()?.parse().ok()?))
}

fn local_file_path(uri: &[u8]) -> Option<PathBuf> {
    match directory::parse_file_uri(uri)? {
        DirectoryAction::Set {
            path,
            local_uri: true,
        } => Some(path),
        _ => None,
    }
}

pub(crate) fn same_directory_pair(
    left: &(PathBuf, PathBuf),
    right: &(PathBuf, PathBuf),
) -> bool {
    left.0.as_os_str() == right.0.as_os_str() && left.1.as_os_str() == right.1.as_os_str()
}

pub(crate) fn same_history_file(
    left: &ShellHistoryFile,
    right: &ShellHistoryFile,
) -> bool {
    match (left, right) {
        (ShellHistoryFile::Bash(a), ShellHistoryFile::Bash(b))
        | (ShellHistoryFile::BashLines(a), ShellHistoryFile::BashLines(b))
        | (ShellHistoryFile::Zsh(a), ShellHistoryFile::Zsh(b))
        | (ShellHistoryFile::Fish(a), ShellHistoryFile::Fish(b))
        | (ShellHistoryFile::Atuin(a), ShellHistoryFile::Atuin(b))
        | (ShellHistoryFile::PowerShell(a), ShellHistoryFile::PowerShell(b)) => {
            a.as_os_str() == b.as_os_str()
        }
        (
            ShellHistoryFile::BashUnframed {
                path: a,
                timestamp_marker: ma,
            },
            ShellHistoryFile::BashUnframed {
                path: b,
                timestamp_marker: mb,
            },
        ) => a.as_os_str() == b.as_os_str() && ma == mb,
        (
            ShellHistoryFile::BashCustom {
                path: a,
                timestamp_marker: ma,
                history_lines: la,
            },
            ShellHistoryFile::BashCustom {
                path: b,
                timestamp_marker: mb,
                history_lines: lb,
            },
        ) => a.as_os_str() == b.as_os_str() && ma == mb && la == lb,
        (ShellHistoryFile::Disabled, ShellHistoryFile::Disabled) => true,
        _ => false,
    }
}

fn parse_history_file(value: &[u8]) -> Option<ShellHistoryFile> {
    let (format, path) = split_osc(value);
    match format {
        b"disabled" if path.is_empty() => Some(ShellHistoryFile::Disabled),
        b"bash" => local_file_path(path).map(ShellHistoryFile::Bash),
        b"bash-lines" => local_file_path(path).map(ShellHistoryFile::BashLines),
        b"bash-unframed" => Some(ShellHistoryFile::BashUnframed {
            path: local_file_path(path)?,
            timestamp_marker: b'#',
        }),
        b"zsh" => local_file_path(path).map(ShellHistoryFile::Zsh),
        b"fish" => local_file_path(path).map(ShellHistoryFile::Fish),
        b"atuin" => local_file_path(path).map(ShellHistoryFile::Atuin),
        [kind @ .., b'=', high, low] if matches!(kind, b"bash" | b"bash-lines") => {
            Some(ShellHistoryFile::BashCustom {
                path: local_file_path(path)?,
                timestamp_marker: hex::decode_byte(&[*high, *low])?,
                history_lines: kind == b"bash-lines",
            })
        }
        [kind @ .., b'=', high, low] if kind == b"bash-unframed" => {
            Some(ShellHistoryFile::BashUnframed {
                path: local_file_path(path)?,
                timestamp_marker: hex::decode_byte(&[*high, *low])?,
            })
        }
        // Older PowerShell hooks report the URI without a format field.
        _ => local_file_path(value).map(ShellHistoryFile::PowerShell),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_requires_an_authenticated_marker_for_the_submitted_prompt() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        let prompt = b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07";
        term.process(prompt);
        let first = term.shell_prompt_id().unwrap();
        term.process(b"\x1b]133;C\x07\x1b]133;C;term41=wrong\x07\x1b]633;C;term41=local\x07");
        assert_eq!(term.last_executed_shell_prompt(), None);
        term.effects.input_context_changed = false;
        term.process(b"\x1b]133;C;term41=local\x07\x1b]133;D;0\x07");
        assert!(term.effects.input_context_changed);
        assert_eq!(term.last_executed_shell_prompt(), Some(first));

        term.process(prompt);
        let next = term.shell_prompt_id().unwrap();
        assert_ne!(next, first);
        term.process(b"\x1b]133;D;130\x07\x1b]133;C;term41=local\x07");
        assert_eq!(term.last_executed_shell_prompt(), Some(first));
        assert_eq!(term.shell_prompt_awaiting_execution(), None);
    }

    #[test]
    fn multiline_replay_requires_an_authenticated_bash_prompt() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        for (start, available) in [
            ("133;A;term41=wrong;bash=1;multiline-replay=1", false),
            ("633;A;term41=local;bash=1;multiline-replay=1", false),
            ("133;A;term41=local;zsh=1;multiline-replay=1", false),
            ("133;A;term41=local;bash=2;multiline-replay=1", true),
            ("133;A;term41=local;bash=3", false),
        ] {
            term.process(format!("\x1b]{start}\x07").as_bytes());
            assert!(!term.bash_multiline_replay());
            term.process(b"$ \x1b]133;B;term41=local\x07");
            assert_eq!(term.bash_multiline_replay(), available, "{start}");
            term.process(b"\x1b]133;C;term41=local;bash-history\x07");
            assert!(!term.bash_multiline_replay());
        }
    }

    #[test]
    fn fish_abbreviation_capability_belongs_to_the_authenticated_prompt() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        for (start, matching, unrelated) in [
            (
                "133;A;term41=wrong;fish=1;abbreviations=list:ll",
                false,
                false,
            ),
            (
                "133;A;term41=local;bash=1;abbreviations=list:ll",
                false,
                false,
            ),
            (
                "133;A;term41=local;fish=2;abbreviations=list:ll,g,go+",
                true,
                false,
            ),
            (
                "133;A;term41=local;fish=3;abbreviations=list:ll,",
                true,
                true,
            ),
            ("133;A;term41=local;fish=4;abbreviations=1", true, true),
            ("133;A;term41=local;fish=5", false, false),
        ] {
            term.process(format!("\x1b]{start}\x07").as_bytes());
            assert!(!term.fish_abbreviation_may_match("ll"));
            term.process(b"$ \x1b]133;B;term41=local\x07");
            assert_eq!(term.fish_abbreviation_may_match("ll"), matching, "{start}");
            assert_eq!(
                term.fish_abbreviation_may_match("echo hi"),
                unrelated,
                "{start}"
            );
            assert_eq!(term.fish_abbreviation_may_match("hello git"), unrelated);
            term.process(b"\x1b]133;C;term41=local;fish-history-pending\x07");
            assert!(!term.fish_abbreviation_may_match("ll"));
        }
    }

    #[test]
    fn bash_history_requires_permission_from_the_matching_execution_marker() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        let mut previous = None;
        for (serial, execution, recorded) in [
            (1, "C;term41=local;bash-history=echo%20ordinary", true),
            (2, "C;term41=local;bash-history-filtered", false),
            (3, "C;term41=local", false),
            (4, "C;term41=local;unknown", false),
            (5, "C;term41=wrong;bash-history", false),
        ] {
            term.process(
                format!("\x1b]133;A;term41=local;bash={serial}\x07$ \x1b]133;B;term41=local\x07")
                    .as_bytes(),
            );
            let prompt = term.shell_prompt_id().unwrap();
            assert!(!term.shell_prompt_allows_history(prompt));
            term.process(format!("\x1b]133;{execution}\x07\x1b]133;D;0\x07").as_bytes());
            assert_eq!(term.shell_prompt_allows_history(prompt), recorded);
            assert_eq!(
                term.shell_prompt_history_matches(prompt, "echo ordinary"),
                recorded
            );
            assert!(!term.shell_prompt_history_matches(prompt, "!!"));
            assert!(!term.shell_prompt_history_matches(prompt, "!echo"));
            assert!(!term.shell_prompt_history_matches(prompt, "^ordinary^other^"));
            if serial == 5 {
                assert_eq!(term.last_executed_shell_prompt(), previous);
            } else {
                assert_eq!(term.last_executed_shell_prompt(), Some(prompt));
                previous = Some(prompt);
            }
        }
    }

    #[test]
    fn zsh_and_powershell_history_do_not_fall_back_to_a_bare_execution_marker() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        for (start, policy, record) in [
            ("A;term41=local;zsh=1", ";zsh-history=echo%20seed", true),
            ("A;term41=local;zsh=2", ";zsh-history-filtered", false),
            ("A;term41=local;zsh=3", "", false),
            ("A;term41=local;zsh=4", ";bash-history", false),
            ("A;term41=local;zsh=5", ";zsh-history;extra", false),
            ("A;term41=local;zsh=6", ";zsh-history", false),
            ("A;term41=local;zsh=7", ";zsh-history=", false),
            ("A;term41=local;zsh=8", ";zsh-history=%FF", false),
            (
                "A;term41=local;powershell=1",
                ";powershell-history-unknown",
                false,
            ),
            ("A;term41=local;powershell=2", "", false),
            ("A;term41=local;powershell=3", ";zsh-history", false),
            ("A", "", true),
        ] {
            term.process(format!("\x1b]133;{start}\x07$ \x1b]133;B;term41=local\x07").as_bytes());
            let prompt = term.shell_prompt_id().unwrap();
            term.process(
                b"\x1b]633;C;term41=local;zsh-history\x07\x1b]133;C;term41=wrong;zsh-history\x07",
            );
            assert_ne!(term.last_executed_shell_prompt(), Some(prompt));
            term.process(format!("\x1b]133;C;term41=local{policy}\x07\x1b]133;D;0\x07").as_bytes());
            assert_eq!(term.last_executed_shell_prompt(), Some(prompt));
            assert_eq!(term.shell_prompt_allows_history(prompt), record);
            if start.starts_with("A;term41=local;zsh=") {
                assert_eq!(
                    term.shell_prompt_history_matches(prompt, "echo seed"),
                    record
                );
                assert!(!term.shell_prompt_history_matches(prompt, "!!"));
            }
        }
    }

    #[test]
    fn fish_history_requires_an_authenticated_start_and_completion_for_the_submitted_prompt() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(
            b"\x1b]133;A;term41=local;zsh=1\x07$ \x1b]133;B;term41=local\x07\
          \x1b]133;C;term41=local;zsh-history=echo%20seed\x07\x1b]133;D;0\x07",
        );
        let start = "133;C;term41=local;fish-history-pending";
        let allow = "133;D;7;term41=local;fish-history";
        for (index, (report_disabled, execution, completion, allowed)) in [
            (false, start, allow, true),
            (false, start, allow, true),
            (
                false,
                start,
                "133;D;0;term41=local;fish-history-disabled",
                false,
            ),
            (true, start, allow, false),
            (false, start, "133;D;0;term41=wrong;fish-history", false),
            (
                false,
                start,
                "133;D;invalid;term41=local;fish-history",
                false,
            ),
            (false, start, "633;D;0;term41=local;fish-history", false),
            (
                false,
                start,
                "133;D;0;term41=local;fish-history;extra",
                false,
            ),
            (false, start, "133;D;0", false),
            (false, "133;C;term41=local", allow, false),
            (
                false,
                "133;C;term41=wrong;fish-history-pending",
                allow,
                false,
            ),
            (
                false,
                "633;C;term41=local;fish-history-pending",
                allow,
                false,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let report = if report_disabled {
                "\x1b]133;H;term41=local;disabled\x07"
            } else {
                ""
            };
            term.process(
                format!(
                    "\r\n\x1b]133;A;term41=local;fish={}\x07{report}$ \x1b]133;B;term41=local\x07",
                    index + 1,
                )
                .as_bytes(),
            );
            let prompt = term.shell_prompt_id().unwrap();
            assert_eq!(term.fish_prompt_awaiting_history(), None);
            term.process(format!("\x1b]{execution}\x07").as_bytes());
            assert_eq!(
                term.fish_prompt_awaiting_history(),
                (execution == start).then_some(prompt)
            );
            assert!(!term.shell_prompt_allows_history(prompt));
            if execution == start {
                assert_eq!(term.shell_prompt_awaiting_execution(), Some(prompt));
                assert_ne!(term.last_executed_shell_prompt(), Some(prompt));
            }
            if index == 1 {
                term.process(b"\x1b[?1049h\x1b]133;D;7;term41=local;fish-history\x07");
                assert_eq!(term.fish_prompt_awaiting_history(), Some(prompt));
                term.process(b"\x1b[?1049l");
                assert_eq!(term.fish_prompt_awaiting_history(), Some(prompt));
                assert!(!term.shell_prompt_allows_history(prompt));
            }
            term.effects.input_context_changed = false;
            term.process(format!("\x1b]{completion}\x07").as_bytes());
            assert_eq!(term.shell_prompt_allows_history(prompt), allowed);
            assert_eq!(
                term.shell_prompt_history_matches(prompt, "echo fish"),
                allowed
            );
            assert_eq!(term.shell_prompt_awaiting_execution(), None);
            assert_eq!(term.fish_prompt_awaiting_history(), None);
            if allowed {
                assert!(term.effects.input_context_changed);
                assert_eq!(term.last_executed_shell_prompt(), Some(prompt));
                assert!(
                    term.pane
                        .active
                        .grid
                        .rows
                        .iter()
                        .any(|row| row.marks.exit_status == Some(7))
                );
            }
            term.process(format!("\x1b]{allow}\x07").as_bytes());
            assert_eq!(term.shell_prompt_allows_history(prompt), allowed);
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_history_reports_require_a_hex_byte_and_a_local_path() {
        let path = PathBuf::from("/tmp/bash.history");
        assert_eq!(
            parse_history_file(b"bash-lines;file://localhost/tmp/bash.history"),
            Some(ShellHistoryFile::BashLines(path.clone())),
        );
        for (report, timestamp_marker) in [
            (
                b"bash-unframed;file://localhost/tmp/bash.history".as_slice(),
                b'#',
            ),
            (
                b"bash-unframed=3b;file://localhost/tmp/bash.history".as_slice(),
                b';',
            ),
        ] {
            assert_eq!(
                parse_history_file(report),
                Some(ShellHistoryFile::BashUnframed {
                    path: path.clone(),
                    timestamp_marker,
                }),
            );
        }
        assert_eq!(
            parse_history_file(b"bash=3b;file://localhost/tmp/bash.history"),
            Some(ShellHistoryFile::BashCustom {
                path,
                timestamp_marker: b';',
                history_lines: false,
            }),
        );
        for report in [
            b"bash=3;file://localhost/tmp/bash.history".as_slice(),
            b"bash=+3;file://localhost/tmp/bash.history",
            b"bash=3BB;file://localhost/tmp/bash.history",
            b"bash=3B;file://remote/tmp/bash.history",
            b"bash-unframed=ZZ;file://localhost/tmp/bash.history",
            b"bash-unframed;file://remote/tmp/bash.history",
        ] {
            assert_eq!(parse_history_file(report), None);
        }
    }
}
