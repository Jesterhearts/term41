#![forbid(unsafe_code)]

//! Command editor state and shell-oriented text transforms.
//!
//! The crate deliberately knows nothing about terminals, windows, or PTYs.
//! Callers translate their input events into [`EditorInput`], apply them to a
//! [`CommandEditor`], and render the returned [`CommandLineView`] however their
//! UI needs.

use std::path::PathBuf;

mod completion;
mod editing;
mod history;
mod shell_words;
mod syntax;
mod undo;
mod vim;

pub use editing::apply_input;
pub use editing::clear_selection;
pub use editing::select_range;
pub use editing::selected_text;
pub use editing::set_cursor;
pub use history::HistoryEntry;
pub use history::HistorySource;
pub use history::has_unsupported_shell_controls;
pub use syntax::HighlightKind;
pub use syntax::HighlightSpan;
pub use syntax::highlight_shell;
pub use vim::VimKey;
pub use vim::VimMode;

const DEFAULT_MAX_HISTORY: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PathCompletionSyntax {
    /// Use the configured shell escape character for path completions.
    #[default]
    ShellEscapes,
    /// Use Fish's quoting and backslash escapes.
    Fish,
    /// Require an open quote when a bare path would be expanded as a glob.
    Nushell,
}

/// Share unchanged completion and history slices across requests. Replacing
/// a slice or editing it with `Arc::make_mut` invalidates derived candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorSettings {
    pub completion_words: std::sync::Arc<[String]>,
    pub command_words: std::sync::Arc<[String]>,
    pub command_paths: std::sync::Arc<std::collections::BTreeMap<String, String>>,
    pub command_completions: std::sync::Arc<[CommandCompletion]>,
    pub history_entries: std::sync::Arc<[HistoryEntry]>,
    /// Keep the cursor on a character after pastes and IME commits in Vim
    /// normal mode.
    pub vim_mode: bool,
    pub current_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub max_history: usize,
    pub allow_multiline_history: bool,
    pub escape_character: char,
    pub path_completion_syntax: PathCompletionSyntax,
    pub path_completion: PathCompletionSource,
}

pub use completion::path::PathCompletionCache;
pub use completion::path::PathCompletionRequest;
pub use completion::path::PathCompletionResult;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PathCompletionSource {
    #[default]
    Inline,
    Background(Option<std::sync::Arc<PathCompletionResult>>),
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            completion_words: Default::default(),
            command_words: Default::default(),
            command_paths: Default::default(),
            command_completions: Default::default(),
            history_entries: Default::default(),
            vim_mode: false,
            current_dir: None,
            home_dir: std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .or_else(|| {
                    cfg!(windows)
                        .then(|| std::env::var_os("USERPROFILE"))
                        .flatten()
                })
                .map(PathBuf::from),
            max_history: DEFAULT_MAX_HISTORY,
            allow_multiline_history: true,
            escape_character: '\\',
            path_completion_syntax: PathCompletionSyntax::default(),
            path_completion: PathCompletionSource::Inline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCompletion {
    pub command: String,
    pub subcommands: Vec<SubcommandCompletion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubcommandCompletion {
    pub name: String,
    pub arguments: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorSelection {
    pub anchor: usize,
    pub head: usize,
}

impl EditorSelection {
    pub fn ordered(self) -> (usize, usize) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLineView {
    pub text: String,
    pub cursor: usize,
    pub cursor_style: CommandEditorCursorStyle,
    pub spans: Vec<HighlightSpan>,
    pub selection: Option<EditorSelection>,
    pub completion: Option<String>,
    pub candidates: Vec<String>,
    pub candidate_index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandEditorCursorStyle {
    Beam,
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorInput {
    Insert(String),
    /// Insert clipboard text as a separate undo step.
    Paste(String),
    Vim(VimKey),
    Enter,
    Backspace,
    Delete,
    MoveLeft,
    MoveRight,
    MoveWordLeft,
    MoveWordRight,
    MoveHome,
    MoveEnd,
    MoveLineStart,
    MoveLineEnd,
    DeleteWordLeft,
    DeleteWordRight,
    KillToStart,
    KillToEnd,
    Yank,
    Undo,
    Redo,
    HistoryPrevious,
    HistoryNext,
    Complete,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOutcome {
    Ignored,
    CompletionPending,
    NoCompletion,
    Updated,
    /// The shell input buffer as it was submitted.
    Submitted(String),
    Canceled,
}

#[derive(Debug, Clone)]
pub struct CommandEditor {
    buffer: String,
    cursor: usize,
    history: history::EditorHistory,
    kill_buffer: String,
    undo: undo::UndoHistory,
    selection: Option<EditorSelection>,
    selection_revision: u64,
    vim_mode: VimMode,
    vim_pending: Option<vim::VimPending>,
    path_cycle: Option<completion::path::PathCompletionCycle>,
    completion_selection: Option<completion::CompletionSelection>,
    displayed_completion: Option<completion::DisplayedCompletion>,
    completion_catalog: std::cell::RefCell<completion::CommandCatalog>,
    completion_sources: completion::CompletionSources,
}

impl Default for CommandEditor {
    fn default() -> Self {
        Self {
            buffer: String::new(),
            cursor: 0,
            history: history::EditorHistory::default(),
            kill_buffer: String::new(),
            undo: undo::UndoHistory::default(),
            selection: None,
            selection_revision: 0,
            vim_mode: VimMode::Normal,
            vim_pending: None,
            path_cycle: None,
            completion_selection: None,
            displayed_completion: None,
            completion_catalog: Default::default(),
            completion_sources: Default::default(),
        }
    }
}

impl CommandEditor {
    /// Copy the current state into a rollback checkpoint, retaining the
    /// checkpoint's text allocations when the text is already current.
    pub fn update_checkpoint(
        &self,
        checkpoint: &mut Self,
    ) {
        let Self {
            buffer,
            cursor,
            history,
            kill_buffer,
            undo,
            selection,
            selection_revision,
            vim_mode,
            vim_pending,
            path_cycle,
            completion_selection,
            displayed_completion,
            completion_catalog,
            completion_sources,
        } = self;
        copy_checkpoint_text(&mut checkpoint.buffer, buffer);
        checkpoint.cursor = *cursor;
        history.update_checkpoint(&mut checkpoint.history);
        copy_checkpoint_text(&mut checkpoint.kill_buffer, kill_buffer);
        checkpoint.undo.clone_from(undo);
        checkpoint.selection = *selection;
        checkpoint.selection_revision = *selection_revision;
        checkpoint.vim_mode = *vim_mode;
        checkpoint.vim_pending.clone_from(vim_pending);
        checkpoint.path_cycle.clone_from(path_cycle);
        checkpoint
            .completion_selection
            .clone_from(completion_selection);
        match (&mut checkpoint.displayed_completion, displayed_completion) {
            (
                Some(old),
                Some(completion::DisplayedCompletion {
                    buffer,
                    cursor,
                    offer,
                }),
            ) => {
                copy_checkpoint_text(&mut old.buffer, buffer);
                old.cursor = *cursor;
                old.offer.clone_from(offer);
            }
            (old, current) => old.clone_from(current),
        }
        checkpoint.completion_catalog.clone_from(completion_catalog);
        checkpoint.completion_sources.clone_from(completion_sources);
    }

    pub fn is_vim_insert_mode(&self) -> bool {
        self.vim_mode == VimMode::Insert
    }

    /// Cancel an unfinished Vim command without changing the draft or mode.
    pub fn cancel_pending_vim_command(&mut self) {
        self.vim_pending = None;
    }

    pub fn selection(&self) -> Option<EditorSelection> {
        self.selection
    }

    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    /// Describe the directory lookup without touching the filesystem.
    pub fn path_completion_request(
        &self,
        settings: &EditorSettings,
    ) -> Option<PathCompletionRequest> {
        completion::path::editor_path_completion_request(&self.buffer, self.cursor, settings)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Return the byte length after replacing the current selection with an
    /// insert.
    pub fn len_after_insert(
        &self,
        inserted_bytes: usize,
    ) -> usize {
        let replaced_bytes = self.selection.map_or(0, |selection| {
            let (start, end) = selection.ordered();
            end - start
        });
        (self.buffer.len() - replaced_bytes).saturating_add(inserted_bytes)
    }

    pub fn view(
        &self,
        settings: &EditorSettings,
    ) -> CommandLineView {
        let offer = completion::completion_offer(self, settings);
        self.view_with_offer(settings, offer.as_ref())
    }

    /// Build the view to publish to the UI and retain the offer it shows.
    /// Subsequent completion input uses this offer while the line is unchanged.
    pub fn displayed_view(
        &mut self,
        settings: &EditorSettings,
    ) -> CommandLineView {
        completion::refresh_completion_display(self, settings);
        let offer = completion::completion_offer(self, settings);
        let view = self.view_with_offer(settings, offer.as_ref());
        self.displayed_completion = Some(completion::DisplayedCompletion {
            buffer: self.buffer.clone(),
            cursor: self.cursor,
            offer,
        });
        view
    }

    fn view_with_offer(
        &self,
        settings: &EditorSettings,
        offer: Option<&completion::CompletionOffer>,
    ) -> CommandLineView {
        let completion = completion::completion_preview(self, settings, offer);
        let (candidates, candidate_index) =
            completion::completion_candidate_view(self, settings, offer);
        CommandLineView {
            text: self.buffer.clone(),
            cursor: self.cursor,
            cursor_style: match self.vim_mode {
                VimMode::Normal => CommandEditorCursorStyle::Block,
                VimMode::Insert => CommandEditorCursorStyle::Beam,
            },
            spans: syntax::highlight_shell_with_escape(
                &self.buffer,
                settings.escape_character,
                settings.path_completion_syntax,
            ),
            selection: self.selection.filter(|selection| !selection.is_empty()),
            completion,
            candidates,
            candidate_index,
        }
    }

    pub fn take_submission(&mut self) -> String {
        let command = std::mem::take(&mut self.buffer);
        self.clear();
        command
    }

    pub fn record_submission(
        &mut self,
        command: &str,
        max_history: usize,
    ) {
        if !command.starts_with(char::is_whitespace) {
            history::push(&mut self.history, command, max_history);
        }
    }

    pub fn invalidate_completions(&mut self) {
        completion::clear_completion_state(self);
    }

    /// Drop completion state that can depend on history, preserving path
    /// selection.
    pub fn invalidate_history_completions(&mut self) {
        self.completion_selection = None;
        let offer = self
            .displayed_completion
            .as_ref()
            .and_then(|displayed| displayed.offer.as_ref());
        if !matches!(offer, Some(completion::CompletionOffer::Path(_))) {
            self.displayed_completion = None;
        }
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        history::clear(&mut self.history);
        self.undo = undo::UndoHistory::default();
        editing::clear_selection(self);
        self.vim_mode = VimMode::Normal;
        self.vim_pending = None;
        completion::clear_completion_state(self);
    }
}

fn copy_checkpoint_text(
    checkpoint: &mut String,
    text: &str,
) {
    if checkpoint.as_str() != text {
        checkpoint.clear();
        checkpoint.push_str(text);
    }
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
