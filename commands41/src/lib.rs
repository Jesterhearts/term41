#![forbid(unsafe_code)]

//! Command editor state and shell-oriented text transforms.
//!
//! The crate deliberately knows nothing about terminals, windows, or PTYs.
//! Callers translate their input events into [`EditorInput`], apply them to a
//! [`CommandEditor`], and render the returned [`CommandLineView`] however their
//! UI needs.

use std::path::PathBuf;

pub use utils41::command::CommandCompletion;
pub use utils41::command::SubcommandCompletion;
pub use utils41::command::has_unsupported_shell_controls;

mod completion;
mod editing;
mod history;
mod shell_lexer;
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
pub use shell_lexer::ShellSyntax;
pub use syntax::HighlightKind;
pub use syntax::HighlightSpan;
pub use syntax::highlight_shell;
pub use syntax::highlight_shell_with_syntax;
pub use vim::VimKey;
pub use vim::VimMode;

const DEFAULT_MAX_HISTORY: usize = 200;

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
    pub syntax: ShellSyntax,
    pub path_completion: PathCompletionSource,
}

pub use completion::path::PathCompletionCache;
pub use completion::path::PathCompletionContext;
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
            home_dir: None,
            max_history: DEFAULT_MAX_HISTORY,
            allow_multiline_history: true,
            syntax: ShellSyntax::default(),
            path_completion: PathCompletionSource::Inline,
        }
    }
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

#[derive(Debug, Clone, Default)]
pub(crate) struct TextBuffer {
    text: String,
    cursor: usize,
    selection: Option<EditorSelection>,
}

impl TextBuffer {
    fn update_checkpoint(
        &self,
        checkpoint: &mut Self,
    ) {
        copy_checkpoint_text(&mut checkpoint.text, &self.text);
        checkpoint.cursor = self.cursor;
        checkpoint.selection = self.selection;
    }
}

#[derive(Debug, Clone)]
pub struct CommandEditor {
    line: TextBuffer,
    history: history::EditorHistory,
    kill_buffer: String,
    undo: undo::UndoHistory,
    selection_revision: u64,
    vim_mode: VimMode,
    vim_pending: Option<vim::VimPending>,
    completion: completion::CompletionState,
}

impl Default for CommandEditor {
    fn default() -> Self {
        Self {
            line: TextBuffer::default(),
            history: history::EditorHistory::default(),
            kill_buffer: String::new(),
            undo: undo::UndoHistory::default(),
            selection_revision: 0,
            vim_mode: VimMode::Normal,
            vim_pending: None,
            completion: Default::default(),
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
            line,
            history,
            kill_buffer,
            undo,
            selection_revision,
            vim_mode,
            vim_pending,
            completion,
        } = self;
        line.update_checkpoint(&mut checkpoint.line);
        history.update_checkpoint(&mut checkpoint.history);
        copy_checkpoint_text(&mut checkpoint.kill_buffer, kill_buffer);
        checkpoint.undo.clone_from(undo);
        checkpoint.selection_revision = *selection_revision;
        checkpoint.vim_mode = *vim_mode;
        checkpoint.vim_pending.clone_from(vim_pending);
        completion.update_checkpoint(&mut checkpoint.completion);
    }

    pub fn is_vim_insert_mode(&self) -> bool {
        self.vim_mode == VimMode::Insert
    }

    /// Cancel an unfinished Vim command without changing the draft or mode.
    pub fn cancel_pending_vim_command(&mut self) {
        self.vim_pending = None;
    }

    pub fn selection(&self) -> Option<EditorSelection> {
        self.line.selection
    }

    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    /// Describe the directory lookup without touching the filesystem.
    pub fn path_completion_request(
        &self,
        context: PathCompletionContext<'_>,
    ) -> Option<PathCompletionRequest> {
        completion::path::editor_path_completion_request(&self.line.text, self.line.cursor, context)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.line.text.is_empty()
    }

    /// Return the byte length after replacing the current selection with an
    /// insert.
    pub fn len_after_insert(
        &self,
        inserted_bytes: usize,
    ) -> usize {
        let replaced_bytes = self.line.selection.map_or(0, |selection| {
            let (start, end) = selection.ordered();
            end - start
        });
        (self.line.text.len() - replaced_bytes).saturating_add(inserted_bytes)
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
        self.completion.set_displayed(&self.line, offer);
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
            text: self.line.text.clone(),
            cursor: self.line.cursor,
            cursor_style: match self.vim_mode {
                VimMode::Normal => CommandEditorCursorStyle::Block,
                VimMode::Insert => CommandEditorCursorStyle::Beam,
            },
            spans: highlight_shell_with_syntax(&self.line.text, settings.syntax),
            selection: self
                .line
                .selection
                .filter(|selection| !selection.is_empty()),
            completion,
            candidates,
            candidate_index,
        }
    }

    pub fn take_submission(&mut self) -> String {
        let command = std::mem::take(&mut self.line.text);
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
        self.completion.clear();
    }

    /// Drop completion state that can depend on history, preserving path
    /// selection.
    pub fn invalidate_history_completions(&mut self) {
        self.completion.invalidate_history();
    }

    pub fn clear(&mut self) {
        self.line.text.clear();
        self.line.cursor = 0;
        history::clear(&mut self.history);
        self.undo = undo::UndoHistory::default();
        editing::clear_selection(self);
        self.vim_mode = VimMode::Normal;
        self.vim_pending = None;
        self.completion.clear();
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
