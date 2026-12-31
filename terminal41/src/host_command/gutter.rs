//! Worker-side gutter command-block popup command.

use std::sync::Arc;
use std::time::Duration;

use crate::TermSnapshot;
use crate::Terminal;
use crate::host_command::HostReply;
use crate::host_command::selection::LiveSelectionCopy;
use crate::host_command::selection::capture_live_selection_copy;
use crate::host_command::selection::is_output_frozen;
use crate::prompt::CommandBlockCommand;
use crate::prompt::command_block_view_for_screen_row;
use crate::prompt::rerun_text_for_prompt;

/// Request payload for opening the gutter command-block popup on the worker.
pub struct OpenGutterPopupRequest {
    pub presented: Option<Arc<TermSnapshot>>,
    pub output_synchronized_hint: bool,
    pub screen_row: u32,
    pub expected_geometry_generation: Option<u64>,
    pub clear_previous_selection: bool,
    pub reply: HostReply<OpenGutterPopupOutcome>,
}

/// Command-block contents extracted by [`crate::HostCommand::OpenGutterPopup`].
#[derive(Debug, Clone)]
pub struct GutterCommandBlock {
    pub rerun: Option<String>,
    pub command: Option<CommandBlockCommand>,
    pub command_and_output: Option<String>,
    pub output: Option<String>,
    pub duration: Option<Duration>,
    /// Live selection identity and text installed for this popup so gutter Copy
    /// can clear the popup's highlight on clipboard completion without a second
    /// worker round-trip.
    pub selection_clear: Option<LiveSelectionCopy>,
}

/// Outcome of opening the gutter command-block popup on the worker.
pub enum OpenGutterPopupOutcome {
    FrameStale,
    NoBlock,
    Opened(Box<GutterCommandBlock>),
}

pub(crate) fn execute_open_gutter_popup(
    terminal: &mut Terminal,
    request: OpenGutterPopupRequest,
) -> (HostReply<OpenGutterPopupOutcome>, OpenGutterPopupOutcome) {
    let OpenGutterPopupRequest {
        presented,
        output_synchronized_hint,
        screen_row,
        expected_geometry_generation,
        clear_previous_selection,
        reply,
    } = request;
    if is_output_frozen(terminal, presented.as_deref(), output_synchronized_hint) {
        return (reply, OpenGutterPopupOutcome::NoBlock);
    }
    if presented
        .as_ref()
        .is_some_and(|snapshot| !terminal.matches_render_snapshot(snapshot))
        || expected_geometry_generation
            .is_some_and(|expected| terminal.pane.geometry_generation != expected)
    {
        return (reply, OpenGutterPopupOutcome::FrameStale);
    }
    let Some(block) = command_block_view_for_screen_row(
        terminal.active(),
        terminal.viewport(),
        terminal.viewport_offset(),
        screen_row,
        &terminal.pane().metadata.command_metas,
    ) else {
        return (reply, OpenGutterPopupOutcome::NoBlock);
    };
    if clear_previous_selection {
        terminal.clear_selection();
    }
    let selection_clear = terminal
        .select_command_for_prompt(block.prompt)
        .then(|| capture_live_selection_copy(terminal))
        .flatten();
    let rerun = rerun_text_for_prompt(
        block.prompt,
        &terminal.pane().metadata.command_metas,
        terminal.active(),
    );
    (
        reply,
        OpenGutterPopupOutcome::Opened(Box::new(GutterCommandBlock {
            rerun,
            command: block.command,
            command_and_output: block.command_and_output,
            output: block.output,
            duration: block.duration,
            selection_clear,
        })),
    )
}
