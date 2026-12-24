use std::path::PathBuf;

use osc41::directory;
use osc41::directory::DirectoryAction;
use utils41::Instant;

use super::split_key_value;
use super::split_osc;
use crate::CommandMeta;
use crate::CommandMetas;
use crate::Row;
use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::hex;
use crate::metadata::RightPrompt;
use crate::screen::Screen;
use crate::screen::grid::Viewport;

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

enum FishAbbreviations {
    Any,
    LiteralNames(Box<str>),
}

fn parse_fish_abbreviations(capabilities: &[u8]) -> Option<FishAbbreviations> {
    let value = capabilities.strip_prefix(b"abbreviations=")?;
    let Some(names) = value.strip_prefix(b"list:") else {
        return Some(FishAbbreviations::Any);
    };
    if names.len() > 512 {
        return Some(FishAbbreviations::Any);
    }
    let Ok(names) = std::str::from_utf8(names) else {
        return Some(FishAbbreviations::Any);
    };
    let valid = names.split(',').all(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+'))
    });
    Some(if valid {
        FishAbbreviations::LiteralNames(names.into())
    } else {
        FishAbbreviations::Any
    })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum HookOutput {
    #[default]
    Unverified,
    Running,
    AwaitingHookFinish,
    Archived(Instant),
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
    pub(crate) accepted_history_text: Option<String>,
}

#[derive(Default)]
pub(crate) struct PendingExecution {
    output: HookOutput,
    pub(crate) execution_prompt: Option<(u64, Option<PromptShell>)>,
    fish_execution_allows_history: Option<bool>,
}

#[derive(Default)]
pub(crate) struct ActivePromptDraft {
    pub(crate) authenticated: bool,
    drawing_hooked_prompt: bool,
    prompt_serial: Option<(PromptShell, u64)>,
    pub(crate) bash_multiline_replay: bool,
    fish_abbreviations: Option<FishAbbreviations>,
    redrawing_prompt: bool,
    pending_directory: Option<(PathBuf, PathBuf)>,
    pub(crate) directory: Option<(PathBuf, PathBuf)>,
    pending_history: Option<ShellHistoryFile>,
    pub(crate) history: Option<ShellHistoryFile>,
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

enum MarkerObservation {
    Ignore,
    Apply,
    UnpromptedOutputStart,
    ArchivedFinish {
        id: u64,
        exit: i32,
        started: Instant,
    },
    AuthenticatedFinish(i32),
}

pub(crate) fn is_prompt_start_marker(bytes: &[u8]) -> bool {
    let (protocol, rest) = split_osc(bytes);
    matches!(protocol, b"133" | b"633") && split_osc(rest).0 == b"A"
}

pub(crate) fn is_private_prompt_marker(bytes: &[u8]) -> bool {
    let (protocol, rest) = split_osc(bytes);
    if protocol != b"133" {
        return false;
    }
    let (kind, args) = split_osc(rest);
    let token = match kind {
        b"A" | b"B" | b"C" | b"P" | b"H" => args,
        b"D" => split_osc(args).1,
        _ => return false,
    };
    token.starts_with(b"term41=")
}

/// Observe private markers before classifying ordinary OSC actions.
/// Return false when the marker has already been handled or must be ignored.
pub(crate) fn observe_wire_marker(
    terminal: &mut Terminal,
    bytes: &[u8],
    effects: &mut TerminalEffects,
) -> bool {
    if let Some(marker) = bytes.strip_prefix(b"133;R;") {
        if terminal.trusted_shell_prompt() {
            let before = terminal.metadata.right_prompt.clone();
            let row = current_absolute_row(&terminal.active, &terminal.viewport);
            terminal.shell_prompt_trust.observe_right_prompt(
                marker,
                (row, terminal.active.cursor.col),
                &mut terminal.metadata.right_prompt,
            );
            effects.input_context_changed |=
                terminal.metadata.right_prompt.bounds() != before.bounds();
        }
        return false;
    }
    let executed_prompt_before = terminal.last_executed_shell_prompt();
    match terminal.shell_prompt_trust.observe(
        bytes,
        &mut terminal.metadata,
        terminal.active.is_alternate,
    ) {
        MarkerObservation::Ignore => return false,
        MarkerObservation::Apply => {}
        MarkerObservation::ArchivedFinish { id, exit, started } => {
            effects.command_finished = Some(exit);
            terminal
                .active
                .archive
                .finish_last_prompt(id, exit, started.elapsed());
            terminal.snapshot.mark_all();
            return false;
        }
        MarkerObservation::UnpromptedOutputStart => terminal.metadata.current_prompt_row = None,
        MarkerObservation::AuthenticatedFinish(exit) => {
            effects.command_finished = Some(exit);
            record_authenticated_finish(
                &mut terminal.active,
                terminal.metadata.current_prompt_row,
                exit,
            );
        }
    }
    effects.input_context_changed |=
        terminal.last_executed_shell_prompt() != executed_prompt_before;
    true
}

impl ShellPromptTrust {
    pub(crate) fn fish_abbreviation_may_match(
        &self,
        draft: &str,
    ) -> bool {
        match &self.draft.fish_abbreviations {
            Some(FishAbbreviations::Any) => true,
            Some(FishAbbreviations::LiteralNames(names)) => {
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
            None => false,
        }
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
            .map(|(_, (prompt, _))| prompt)
    }

    /// Observe lifecycle markers separately from ordinary prompt decoration.
    fn observe(
        &mut self,
        bytes: &[u8],
        metadata: &mut crate::TerminalMetadata,
        on_alt_screen: bool,
    ) -> MarkerObservation {
        let (protocol, rest) = split_osc(bytes);
        if !matches!(protocol, b"133" | b"633") || on_alt_screen {
            return MarkerObservation::Apply;
        }
        let (kind, args) = split_osc(rest);
        let phase = metadata.shell_integration_phase;
        // A new prompt can belong to a nested shell. Until then, another
        // integration cannot move the hook's command or output boundaries.
        match (self.pending.output, kind) {
            (HookOutput::Archived(started), b"D") => {
                let (exit, args) = split_osc(args);
                if protocol == b"133"
                    && self.matches_token(split_osc(args).0)
                    && let Some(exit) = parse_exit_status(exit)
                {
                    self.pending.output = HookOutput::Unverified;
                    return MarkerObservation::ArchivedFinish {
                        id: self.config.prompt_id,
                        exit,
                        started,
                    };
                }
                return MarkerObservation::Ignore;
            }
            (HookOutput::Archived(_), b"B" | b"C") => self.pending.output = HookOutput::Unverified,
            (HookOutput::Finished | HookOutput::AwaitingHookFinish, b"C")
                if protocol == b"133" && self.matches_token(split_osc(args).0) =>
            {
                // A prompt theme can replace the prompt while the command
                // hooks keep running. Never reuse the completed prompt row.
                metadata.right_prompt = RightPrompt::None;
                self.reset_prompt();
                return MarkerObservation::UnpromptedOutputStart;
            }
            (
                HookOutput::Running | HookOutput::AwaitingHookFinish | HookOutput::Finished,
                b"B" | b"C",
            )
            | (HookOutput::Finished, b"D") => return MarkerObservation::Ignore,
            _ => {}
        }
        if self.draft.drawing_hooked_prompt
            && phase == ShellIntegrationPhase::Prompt
            && protocol == b"133"
            && matches!(kind, b"A" | b"B")
            && !args.starts_with(b"term41=")
        {
            return MarkerObservation::Ignore;
        }
        if protocol == b"133" && matches!(kind, b"P" | b"H") {
            self.observe_prompt_metadata(kind, args, metadata);
            return MarkerObservation::Apply;
        }
        let Some(action) = parse_lifecycle(kind, args) else {
            return MarkerObservation::Apply;
        };
        metadata.right_prompt = RightPrompt::None;
        let hook_protocol = protocol == b"133";
        match action {
            ShellIntegrationAction::CommandStart => {
                self.observe_command_start(hook_protocol, phase, args)
            }
            ShellIntegrationAction::PromptStart => {
                self.observe_prompt_start(hook_protocol, metadata, args)
            }
            ShellIntegrationAction::OutputStart => self.observe_output_start(hook_protocol, args),
            ShellIntegrationAction::CommandFinished { .. } => {
                self.observe_command_finish(hook_protocol, phase, args)
            }
        }
    }

    fn observe_prompt_metadata(
        &mut self,
        kind: &[u8],
        args: &[u8],
        metadata: &crate::TerminalMetadata,
    ) {
        let (token, value) = split_osc(args);
        if !self.matches_token(token) {
            return;
        }
        if kind == b"H" {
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
        args: &[u8],
    ) -> MarkerObservation {
        let authenticated = hook_protocol
            && (phase == ShellIntegrationPhase::Prompt
                || phase == ShellIntegrationPhase::Command && self.draft.authenticated)
            && self.matches_token(args);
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
        if let Some(directory) = draft.pending_directory.take() {
            draft.directory = Some(directory);
        }
        if let Some(history) = draft.pending_history.take() {
            draft.history = Some(history);
        }
        let shell = draft
            .prompt_serial
            .map(|(shell, _)| shell)
            .or(match draft.history {
                Some(ShellHistoryFile::Zsh(_)) => Some(PromptShell::Zsh),
                Some(ShellHistoryFile::PowerShell(_)) => Some(PromptShell::PowerShell),
                _ => None,
            });
        self.pending.execution_prompt = Some((self.config.prompt_id, shell));
        MarkerObservation::Apply
    }

    fn observe_prompt_start(
        &mut self,
        hook_protocol: bool,
        metadata: &crate::TerminalMetadata,
        args: &[u8],
    ) -> MarkerObservation {
        let (token, shell_serial) = split_osc(args);
        let (shell_serial, capabilities) = split_osc(shell_serial);
        let serial = (hook_protocol && self.matches_token(token))
            .then(|| parse_prompt_serial(shell_serial))
            .flatten();
        // A second precmd hook can emit D,A before our hook runs.
        // Accept a late finish until the new command starts.
        self.pending.output = if self.pending.output == HookOutput::AwaitingHookFinish
            && serial.is_none()
            && let Some(started) = metadata
                .current_prompt_row
                .and_then(|row| metadata.command_metas.get(&row))
                .and_then(|meta| meta.started_at)
        {
            HookOutput::Archived(started)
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
        draft.fish_abbreviations = matches!(serial, Some((PromptShell::Fish, _)))
            .then(|| parse_fish_abbreviations(capabilities))
            .flatten();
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
        args: &[u8],
    ) -> MarkerObservation {
        let history_enabled = self.draft.history != Some(ShellHistoryFile::Disabled);
        self.draft = ActivePromptDraft::default();
        self.pending.output = HookOutput::Unverified;
        let (token, history) = split_osc(args);
        if !hook_protocol || !self.matches_token(token) {
            return MarkerObservation::Apply;
        }
        let Some((prompt, shell)) = self.pending.execution_prompt else {
            self.pending = PendingExecution::default();
            return MarkerObservation::Apply;
        };
        self.pending.output = HookOutput::Running;
        if shell == Some(PromptShell::Fish) && history == b"fish-history-pending" {
            self.pending.fish_execution_allows_history =
                Some(self.pending.fish_execution_allows_history.unwrap_or(true) && history_enabled);
            return MarkerObservation::Apply;
        }
        self.pending.execution_prompt = None;
        self.pending.fish_execution_allows_history = None;
        self.history.accepted_history_text = match shell {
            Some(PromptShell::Bash) => history.strip_prefix(b"bash-history="),
            Some(PromptShell::Zsh) => history
                .strip_prefix(b"zsh-history=")
                .filter(|command| !command.is_empty()),
            _ => None,
        }
        .and_then(|command| percent_encoding::percent_decode(command).decode_utf8().ok())
        .map(|command| command.into_owned());
        let record_history = match shell {
            Some(PromptShell::Bash | PromptShell::Zsh) => {
                self.history.accepted_history_text.is_some()
            }
            Some(PromptShell::Fish | PromptShell::PowerShell) => false,
            None => history.is_empty(),
        };
        self.history.executed_prompt = Some((prompt, history_enabled && record_history));
        MarkerObservation::Apply
    }

    fn observe_command_finish(
        &mut self,
        hook_protocol: bool,
        phase: ShellIntegrationPhase,
        args: &[u8],
    ) -> MarkerObservation {
        let (exit, args) = split_osc(args);
        let (token, policy) = split_osc(args);
        if hook_protocol
            && phase == ShellIntegrationPhase::Output
            && self.matches_token(token)
            && let Some(exit) = parse_exit_status(exit)
        {
            if let Some(history_enabled) = self.pending.fish_execution_allows_history
                && let Some((prompt, Some(PromptShell::Fish))) = self.pending.execution_prompt
            {
                self.history.accepted_history_text = None;
                self.history.executed_prompt =
                    Some((prompt, history_enabled && policy == b"fish-history"));
            }
            self.reset_prompt();
            self.pending.output = HookOutput::Finished;
            return MarkerObservation::AuthenticatedFinish(exit);
        }
        // An invalid finish cancels pending history permission. The hook can
        // still report the actual end of execution.
        self.draft = ActivePromptDraft::default();
        self.pending = PendingExecution {
            output: if self.pending.output == HookOutput::Unverified {
                HookOutput::Unverified
            } else {
                HookOutput::AwaitingHookFinish
            },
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

    fn observe_right_prompt(
        &self,
        marker: &[u8],
        (row, col): (u64, u32),
        right_prompt: &mut RightPrompt,
    ) {
        let (edge, token) = split_osc(marker);
        if !self.draft.authenticated || !self.matches_token(token) {
            return;
        }
        *right_prompt = match (edge, &*right_prompt) {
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
            _ => return,
        };
    }
}

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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
                term.active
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

#[cfg(all(test, unix))]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ShellIntegrationAction {
    PromptStart,
    CommandStart,
    OutputStart,
    CommandFinished { exit: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum VscodeShellIntegrationAction {
    Lifecycle(ShellIntegrationAction),
    SetDirectory(DirectoryAction),
    SetCommandLine(String),
}

pub(super) fn parse_osc_133(rest: &[u8]) -> Option<ShellIntegrationAction> {
    let (kind, args) = split_osc(rest);
    parse_lifecycle(kind, args)
}

pub(super) fn parse_osc_633(rest: &[u8]) -> Option<VscodeShellIntegrationAction> {
    let (kind, args) = split_osc(rest);
    if let Some(action) = parse_lifecycle(kind, args) {
        return Some(VscodeShellIntegrationAction::Lifecycle(action));
    }

    match kind {
        b"P" => parse_osc_633_property(args),
        b"E" => parse_osc_633_command_line(args).map(VscodeShellIntegrationAction::SetCommandLine),
        _ => None,
    }
}

/// Record the verified status separately from the raw shell report.
/// Later unauthenticated D markers must not recolor a completed prompt.
pub(crate) fn record_authenticated_finish(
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

pub(super) fn apply(
    terminal: &mut Terminal,
    action: ShellIntegrationAction,
) {
    if terminal.active.is_alternate {
        return;
    }
    if matches!(
        action,
        ShellIntegrationAction::PromptStart | ShellIntegrationAction::CommandFinished { .. }
    ) {
        super::pointer::reset_main(&mut terminal.modes);
    }
    let Terminal {
        active: screen,
        selection,
        selected_text_baseline,
        viewport,
        shell_prompt_trust: trust,
        metadata,
        modes,
        kitty_keyboard,
        activity,
        ..
    } = terminal;
    let crate::TerminalMetadata {
        current_prompt_row,
        shell_integration_phase,
        command_metas,
        ..
    } = metadata;
    match action {
        ShellIntegrationAction::PromptStart => {
            if trust.draft.drawing_hooked_prompt && !trust.draft.redrawing_prompt {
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
            if selection
                .as_ref()
                .is_some_and(|current| current.ordered().1.row >= active_base)
                && matches!(
                    transition,
                    crate::screen::CommandBlockTransition::Archived(_)
                )
            {
                selected_text_baseline.rebase_rows(active_base, popped);
            }
            update_selection_after_prompt(selection, transition, active_base, popped);
            if !matches!(transition, crate::screen::CommandBlockTransition::Unchanged) {
                command_metas.clear();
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
            *shell_integration_phase = ShellIntegrationPhase::Output;
            // An ordinary C can precede the hook. Archived text extraction
            // finds the first marked row, so retire the superseded mark.
            if (trust.pending.output == HookOutput::Running
                || trust.pending.execution_prompt.is_some())
                && let Some(previous) = current_prompt_row.and_then(|abs| command_metas.get(&abs))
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
                screen
                    .grid
                    .rows
                    .edit_shell_marks(local, |row| row.marks.exit_status = Some(exit));
            }
            if trust.pending.output == HookOutput::AwaitingHookFinish {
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
    crate::prompt::refresh_command_cell_watch(&mut terminal.active, &terminal.metadata);
}

fn update_selection_after_prompt(
    selection: &mut Option<crate::selection::Selection>,
    transition: crate::screen::CommandBlockTransition,
    active_base: u64,
    popped: u64,
) {
    let Some(current) = selection.as_mut() else {
        return;
    };
    let end = current.ordered().1.row.max(current.origin.row);
    use crate::screen::CommandBlockTransition;
    match transition {
        CommandBlockTransition::Reset if end >= active_base => *selection = None,
        CommandBlockTransition::Archived(rows) if end >= active_base + rows as u64 => {
            *selection = None;
        }
        CommandBlockTransition::Archived(_) => {
            for point in [&mut current.anchor, &mut current.head, &mut current.origin] {
                if point.row >= active_base {
                    point.row -= popped;
                }
            }
        }
        _ => {}
    }
}

fn parse_lifecycle(
    kind: &[u8],
    args: &[u8],
) -> Option<ShellIntegrationAction> {
    match kind {
        b"A" => Some(ShellIntegrationAction::PromptStart),
        b"B" => Some(ShellIntegrationAction::CommandStart),
        b"C" => Some(ShellIntegrationAction::OutputStart),
        b"D" => Some(ShellIntegrationAction::CommandFinished {
            exit: parse_shell_integration_exit(args),
        }),
        _ => None,
    }
}

fn parse_osc_633_property(args: &[u8]) -> Option<VscodeShellIntegrationAction> {
    let (property, _) = split_osc(args);
    let (key, value) = split_key_value(property)?;
    if key != b"Cwd" {
        return None;
    }
    // Leave room for both OSC escapes and URI percent encoding. The directory
    // parser enforces its own limit on the resulting path.
    const MAX_ENCODED_DIRECTORY_BYTES: usize = 64 * 1024;
    if value.len() > MAX_ENCODED_DIRECTORY_BYTES {
        return None;
    }
    let decoded = decode_osc_633_value(value, true)?;
    directory::parse_absolute_or_file(&decoded).map(VscodeShellIntegrationAction::SetDirectory)
}

#[cfg(all(test, unix))]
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
            term.metadata.current_directory.as_deref(),
            Some(Path::new(expected))
        );
        term.process(b"\x1b]633;P;Cwd=/tmp/bad\\x00path\x07");
        assert_eq!(
            term.metadata.current_directory.as_deref(),
            Some(Path::new(expected))
        );
    }
}

#[cfg(test)]
#[test]
fn inserting_and_deleting_lines_moves_prompt_metadata_with_the_marks() {
    let mut term = crate::test_support::TestTerm::new(20, 6, 10, 16, 8);
    term.process(b"\x1b[2;1H\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07output");
    term.process(b"\x1b[1;1H\x1b[2L");
    assert_eq!(term.metadata.current_prompt_row, Some(3));
    let meta = &term.metadata.command_metas[&3];
    assert_eq!((meta.command_row, meta.command_col), (Some(3), Some(2)));
    assert_eq!((meta.output_row, meta.output_col), (Some(4), Some(0)));
    term.process(b"\x1b[2;1H\x1b]133;D;1\x07");
    assert_eq!(term.visible_row(0).marks.exit_status, None);
    assert_eq!(term.visible_row(1).marks.exit_status, None);
    assert!(term.visible_row(3).marks.prompt_start);
    assert_eq!(term.visible_row(3).marks.exit_status, Some(1));

    term.process(b"\x1b[M");
    assert_eq!(term.metadata.current_prompt_row, Some(2));
    let meta = &term.metadata.command_metas[&2];
    assert_eq!(meta.command_row, Some(2));
    assert_eq!(meta.output_row, Some(3));
    assert_eq!(meta.finished_row, None);
    assert_eq!(term.visible_row(2).marks.exit_status, Some(1));

    term.process(b"\x1b[3;1H\x1b[4L\x1b]133;D;2\x07");
    assert_eq!(term.metadata.current_prompt_row, None);
    assert_eq!(term.visible_row(2).marks.exit_status, None);
}

fn parse_osc_633_command_line(args: &[u8]) -> Option<String> {
    let (command_line, _) = split_osc(args);
    decode_osc_633_command_line(command_line)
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
fn parse_shell_integration_exit(args: &[u8]) -> i32 {
    let (first, _) = split_osc(args);
    parse_exit_status(first).unwrap_or(0)
}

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
