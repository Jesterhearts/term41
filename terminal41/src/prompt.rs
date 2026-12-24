//! Helpers for shell-integration prompt metadata.

mod command_document;

use std::collections::HashMap;
use std::time::Duration;

pub use self::command_document::CommandBlockCommand;
pub use self::command_document::CommandBlockDocument;
pub use self::command_document::CommandBlockState;
pub use self::command_document::CommandBlockView;
pub use self::command_document::CommandTextSource;
pub use self::command_document::command_block_command_for_prompt;
pub use self::command_document::command_block_document;
pub use self::command_document::command_block_for_prompt;
pub use self::command_document::command_block_for_screen_row;
pub use self::command_document::command_block_view_for_prompt;
pub use self::command_document::command_block_view_for_screen_row;
pub use self::command_document::next_command_block_after;
pub use self::command_document::previous_command_block_matching;
use crate::CommandMeta;
use crate::Row;
use crate::Screen;
use crate::TerminalMetadata;
use crate::Viewport;
use crate::metadata::ObservedCommand;
use crate::screen;
use crate::screen::grid::RowShift;
use crate::screen::row::CellSpace;
use crate::selection;
use crate::selection::Selection;
use crate::selection::SelectionMode;
use crate::selection::SelectionPoint;

pub(crate) fn shift_command_metadata(
    metadata: &mut TerminalMetadata,
    shift: &RowShift,
) {
    remap_command_metadata(metadata, |row| shift.map(row));
}

/// Move command metadata with its rows. Retained rows must have unique
/// destinations. A mapping of `None` drops metadata for that row.
pub(crate) fn remap_command_metadata(
    metadata: &mut TerminalMetadata,
    map: impl Fn(u64) -> Option<u64>,
) {
    metadata.current_prompt_row = metadata.current_prompt_row.and_then(&map);
    let mut moved = Vec::new();
    metadata.command_metas.retain(|&prompt, meta| {
        let Some(dest) = map(prompt) else {
            return false;
        };
        for (row, col) in [
            (&mut meta.command_row, &mut meta.command_col),
            (&mut meta.output_row, &mut meta.output_col),
            (&mut meta.finished_row, &mut meta.finished_col),
        ] {
            *row = row.and_then(&map);
            if row.is_none() {
                *col = None;
            }
        }
        if dest == prompt {
            return true;
        }
        moved.push((dest, std::mem::replace(meta, CommandMeta::new())));
        false
    });
    metadata.command_metas.extend(moved);
}

pub(crate) fn watch_command_cells(terminal: &mut crate::Terminal) {
    terminal.active.grid.command_cell_watch = if terminal.on_alt_screen {
        None
    } else {
        command_cell_watch(&terminal.active, &terminal.metadata)
    };
}

fn command_cell_watch(
    screen: &Screen,
    metadata: &TerminalMetadata,
) -> Option<crate::screen::grid::CommandCellWatch> {
    if !matches!(
        metadata.shell_integration_phase,
        crate::ShellIntegrationPhase::Output | crate::ShellIntegrationPhase::Finished
    ) {
        return None;
    }
    let prompt_row = prompt_row_for_archive(screen, metadata.current_prompt_row)?;
    let meta = metadata.command_metas.get(&prompt_row)?;
    if meta.command_cells_overwritten {
        return None;
    }
    let start = TextPoint {
        row: meta.command_row?,
        col: meta.command_col?,
    };
    let end = output_start_point(Some(meta)).or_else(|| command_finished_point(Some(meta)))?;
    text_range(start, end)?;
    Some(crate::screen::grid::CommandCellWatch {
        prompt_row,
        start,
        end,
        overwritten: false,
    })
}

pub(crate) fn prompt_row_for_archive(
    screen: &Screen,
    current: Option<u64>,
) -> Option<u64> {
    current.or_else(|| {
        let local = screen.grid.rows.previous_prompt(screen.grid.rows.len())?;
        Some((screen.grid.total_popped + local) as u64)
    })
}

pub(crate) fn invalidate_overwritten_command_cells(
    terminal: &mut crate::Terminal,
    prompt_row: u64,
) {
    let Some(meta) = terminal.metadata.command_metas.get_mut(&prompt_row) else {
        return;
    };
    meta.command_cells_overwritten = true;
    if let Some(local) = meta
        .command_row
        .and_then(|row| selection::absolute_row_to_local(&terminal.active, row))
    {
        terminal
            .active
            .grid
            .rows
            .edit_shell_marks(local, |row| row.command_start_col = None);
    }
}

pub(crate) fn format_indicator_status(
    current_directory: Option<&std::path::Path>,
    current_prompt_row: Option<u64>,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> String {
    let mut segments = path_segments(current_directory);
    if let Some(command) = running_command_text(current_prompt_row, command_metas, screen) {
        segments.push(command);
    }
    segments.join(" > ")
}

fn path_segments(path: Option<&std::path::Path>) -> Vec<String> {
    let Some(path) = path else {
        return Vec::new();
    };
    path.components()
        .map(|component| match component {
            std::path::Component::RootDir => "/".to_owned(),
            std::path::Component::Prefix(prefix) => prefix.as_os_str().to_string_lossy().into(),
            std::path::Component::CurDir => ".".to_owned(),
            std::path::Component::ParentDir => "..".to_owned(),
            std::path::Component::Normal(part) => part.to_string_lossy().into_owned(),
        })
        .collect()
}

fn running_command_text(
    current_prompt_row: Option<u64>,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let prompt_abs = current_prompt_row?;
    let meta = command_metas.get(&prompt_abs)?;
    let command_running = meta.started_at.is_some() && meta.finished_at.is_none();
    if !command_running {
        return None;
    }
    display_command_text_at(prompt_abs, command_metas, screen)
}

fn display_command_text_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    if let Some(prompt) = prompt_ref_for_active_abs(screen, prompt_abs)
        && let Some(command) = command_text_for_prompt(prompt, command_metas, screen)
    {
        return flatten_status_command_text(&command);
    }
    command_text_at(prompt_abs, command_metas, screen)
        .as_deref()
        .and_then(flatten_status_command_text)
        .or_else(|| {
            untrusted_command_line_at(prompt_abs, command_metas)
                .and_then(flatten_status_command_text)
        })
}

fn flatten_status_command_text(command: &str) -> Option<String> {
    let sanitized = crate::single_line_display_text(command, Some(' '));
    let flattened = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    (!flattened.is_empty()).then_some(flattened)
}

/// Find the nearest prompt marker at or above a viewport row.
pub fn find_prompt_for_screen_row(
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
) -> Option<u64> {
    let screen_row =
        selection::active_screen_row_at_viewport_row(screen, viewport, false, screen_row)?;
    let base = selection::active_viewport(screen, viewport).top_index(screen.grid.rows.len());
    let last = screen.grid.rows.len().checked_sub(1)?;
    let start = base.saturating_add(screen_row as usize).min(last);
    let popped = screen.grid.total_popped as u64;
    for i in (0..=start).rev() {
        if screen.grid.rows[i].prompt_start {
            return Some(popped + i as u64);
        }
    }
    None
}

fn find_next_prompt_after(
    screen: &Screen,
    after_abs: u64,
) -> Option<u64> {
    let popped = screen.grid.total_popped as u64;
    let start = after_abs.checked_sub(popped)? as usize + 1;
    for (i, row) in screen.grid.rows.iter().enumerate().skip(start) {
        if row.prompt_start {
            return Some(popped + i as u64);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextPoint {
    pub(crate) row: u64,
    pub(crate) col: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextRange {
    start: TextPoint,
    end: TextPoint,
}

/// Prompt marker resolved from the rendered command-block stream.
///
/// Row coordinates can change or be reused when the terminal updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptRef {
    /// Row in the rendered command-block document.
    pub rendered_row: u64,
    /// Absolute active-grid row when this prompt belongs to the live block.
    pub active_abs_row: Option<u64>,
}

struct RenderedRowInfo<'a> {
    row: &'a crate::Row,
    rows: &'a std::collections::VecDeque<crate::Row>,
    local: usize,
    len: usize,
    archived_finish: Option<TextPoint>,
    archived_duration: Option<Duration>,
    archived_command: Option<&'a ObservedCommand>,
}

impl<'a> RenderedRowInfo<'a> {
    fn following_rows(
        &self
    ) -> impl DoubleEndedIterator<Item = &'a crate::Row> + ExactSizeIterator {
        self.rows.range(self.local..self.len)
    }

    fn prompt_rows(&self) -> impl Iterator<Item = &'a Row> {
        std::iter::once(self.row).chain(
            self.following_rows()
                .skip(1)
                .take_while(|row| !row.prompt_start),
        )
    }
}

/// Find the nearest prompt marker at or above a viewport row in the rendered
/// command-block stream.
pub fn find_prompt_ref_for_screen_row(
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
) -> Option<PromptRef> {
    let start =
        selection::rendered_document_row_at_viewport_row(screen, viewport, false, screen_row)?;
    find_prompt_ref_at_document_row(screen, start)
}

fn find_prompt_ref_at_document_row(
    screen: &Screen,
    start: u64,
) -> Option<PromptRef> {
    let active_base = screen::active_block_document_base(screen);
    if let Some(local) = start.checked_sub(active_base)
        && let Some(prompt) = screen.grid.rows.previous_prompt(
            local
                .saturating_add(1)
                .min(screen::active_block_rendered_rows_len(screen) as u64) as usize,
        )
    {
        return Some(PromptRef {
            rendered_row: active_base + prompt as u64,
            active_abs_row: Some(screen.grid.total_popped as u64 + prompt as u64),
        });
    }
    screen
        .archive
        .blocks_through(start)
        .rev()
        .find_map(|(base, block)| {
            let through = block
                .prompt_markers
                .partition_point(|&(local, _)| local as u64 <= start - base);
            let &(local, _) = block.prompt_markers.get(through.checked_sub(1)?)?;
            Some(PromptRef {
                rendered_row: base + local as u64,
                active_abs_row: None,
            })
        })
}

fn prompts_in_rows(
    base: u64,
    rows: &std::collections::VecDeque<crate::Row>,
    len: usize,
    active_abs_base: Option<u64>,
    through: u64,
) -> impl DoubleEndedIterator<Item = PromptRef> + '_ {
    let visible = through
        .checked_sub(base)
        .map_or(0, |offset| offset.saturating_add(1));
    let len = visible.min(len as u64) as usize;
    rows.iter()
        .take(len)
        .enumerate()
        .filter(|(_, row)| row.prompt_start)
        .map(move |(local, _)| PromptRef {
            rendered_row: base + local as u64,
            active_abs_row: active_abs_base.map(|abs| abs + local as u64),
        })
}

/// Return the absolute row where the command block ends.
pub fn command_end_abs(
    prompt_abs: u64,
    screen: &Screen,
) -> u64 {
    if let Some(next) = find_next_prompt_after(screen, prompt_abs) {
        next.saturating_sub(1)
    } else {
        (screen.grid.total_popped + screen.grid.rows.len() - 1) as u64
    }
}

fn text_point_from_row_start(row: u64) -> TextPoint {
    TextPoint { row, col: 0 }
}

fn wrapped_command_end(
    screen: &Screen,
    start_abs: u64,
) -> Option<TextPoint> {
    let rows = &screen.grid.rows;
    let start_local = selection::absolute_row_to_local(screen, start_abs)?;
    let mut end_local = start_local;
    while rows[end_local].wrapped && end_local + 1 < rows.len() {
        end_local += 1;
    }
    Some(TextPoint {
        row: start_abs + (end_local - start_local) as u64,
        col: rows[end_local].printed_len() as u32,
    })
}

fn command_start_point(
    prompt_abs: u64,
    meta: Option<&CommandMeta>,
) -> TextPoint {
    TextPoint {
        row: meta.and_then(|m| m.command_row).unwrap_or(prompt_abs),
        col: meta.and_then(|m| m.command_col).unwrap_or(0),
    }
}

fn output_start_point(meta: Option<&CommandMeta>) -> Option<TextPoint> {
    let meta = meta?;
    Some(TextPoint {
        row: meta.output_row?,
        col: meta.output_col.unwrap_or(0),
    })
}

fn command_finished_point(meta: Option<&CommandMeta>) -> Option<TextPoint> {
    let meta = meta?;
    Some(TextPoint {
        row: meta.finished_row?,
        col: meta.finished_col.unwrap_or(0),
    })
}

fn command_block_end_point(
    prompt_abs: u64,
    meta: Option<&CommandMeta>,
    screen: &Screen,
) -> TextPoint {
    if let Some(finished) = command_finished_point(meta) {
        return finished;
    }
    let popped = screen.grid.total_popped as u64;
    let end_abs = command_end_abs(prompt_abs, screen) + 1;
    let first_abs = prompt_abs.max(popped);
    if first_abs >= end_abs {
        return text_point_from_row_start(end_abs);
    }
    let local = (first_abs - popped) as usize..(end_abs - popped) as usize;
    block_text_end(first_abs, screen.grid.rows.range(local))
}

fn command_text_range(
    prompt_abs: u64,
    meta: Option<&CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let start = command_start_point(prompt_abs, meta);
    let end = if let Some(output) = output_start_point(meta) {
        output
    } else if let Some(finished) = command_finished_point(meta) {
        finished
    } else if let Some(next_prompt) = find_next_prompt_after(screen, prompt_abs) {
        text_point_from_row_start(next_prompt)
    } else {
        wrapped_command_end(screen, start.row)?
    };
    text_range(start, end)
}

fn command_and_output_text_range(
    prompt_abs: u64,
    meta: Option<&CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let start = command_start_point(prompt_abs, meta);
    let end = command_block_end_point(prompt_abs, meta, screen);
    text_range(start, end)
}

fn output_text_range(
    prompt_abs: u64,
    meta: Option<&CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let start = output_start_point(meta)?;
    let end = command_block_end_point(prompt_abs, meta, screen);
    text_range(start, end)
}

fn text_range(
    start: TextPoint,
    end: TextPoint,
) -> Option<TextRange> {
    (start.row < end.row || (start.row == end.row && start.col < end.col))
        .then_some(TextRange { start, end })
}

fn last_row_in_range(range: TextRange) -> Option<u64> {
    if range.end.col == 0 {
        range.end.row.checked_sub(1)
    } else {
        Some(range.end.row)
    }
    .filter(|&last| range.start.row <= last)
}

fn extract_range_text(
    screen: &Screen,
    range: TextRange,
) -> String {
    let Some(end_abs) = last_row_in_range(range) else {
        return String::new();
    };
    let popped = screen.grid.total_popped as u64;
    let mut out = String::new();
    for abs in range.start.row..=end_abs {
        let Some(local) = abs.checked_sub(popped).map(|l| l as usize) else {
            continue;
        };
        if local >= screen.grid.rows.len() {
            break;
        }
        let row = &screen.grid.rows[local];
        let cs = if abs == range.start.row {
            range.start.col as usize
        } else {
            0
        };
        let ce = if abs == range.end.row {
            range.end.col as usize
        } else {
            row.cells.len()
        }
        .min(row.cells.len());
        if cs >= ce {
            if abs < end_abs && !row.wrapped {
                out.push('\n');
            }
            continue;
        }
        append_prompt_row_text(row, &mut out, cs, ce);
        if abs < end_abs && !row.wrapped {
            out.push('\n');
        }
    }
    out
}

fn append_prompt_row_text(
    row: &Row,
    out: &mut String,
    start: usize,
    end: usize,
) {
    let end = row.wrap_end.map_or(end, |wrap_end| end.min(wrap_end));
    if start < end {
        row.append_text(out, start..end, !row.wrapped);
    }
}

fn rendered_row_info(
    screen: &Screen,
    rendered_row: u64,
) -> Option<RenderedRowInfo<'_>> {
    if let Some((base, block)) = screen.archive.blocks_from(rendered_row).next() {
        let block_rows = screen::command_block_rendered_rows_len(block) as u64;
        let local = rendered_row.checked_sub(base)? as usize;
        return Some(RenderedRowInfo {
            row: block.grid.rows.get(local)?,
            rows: &block.grid.rows,
            local,
            len: block_rows as usize,
            archived_finish: block.finished.map(|point| TextPoint {
                row: base + point.row as u64,
                col: point.col as u32,
            }),
            archived_duration: block.duration,
            archived_command: block
                .observed_command
                .as_ref()
                .filter(|observed| observed.prompt_row == local)
                .map(|observed| &observed.capture),
        });
    }

    let active_base = screen::active_block_document_base(screen);
    let local = rendered_row.checked_sub(active_base)? as usize;
    let active_rows = screen::active_block_rendered_rows_len(screen);
    if local >= active_rows {
        return None;
    }
    Some(RenderedRowInfo {
        row: &screen.grid.rows[local],
        rows: &screen.grid.rows,
        local,
        len: active_rows,
        archived_finish: None,
        archived_duration: None,
        archived_command: None,
    })
}

fn prompt_ref_for_active_abs(
    screen: &Screen,
    prompt_abs: u64,
) -> Option<PromptRef> {
    let popped = screen.grid.total_popped as u64;
    let local = prompt_abs.checked_sub(popped)? as usize;
    let row = screen.grid.rows.get(local)?;
    if !row.prompt_start {
        return None;
    }
    Some(PromptRef {
        rendered_row: screen::active_block_document_base(screen) + local as u64,
        active_abs_row: Some(prompt_abs),
    })
}

fn rendered_row_matches_prompt(
    screen: &Screen,
    prompt: PromptRef,
) -> bool {
    match prompt.active_abs_row {
        Some(abs) => prompt_ref_for_active_abs(screen, abs) == Some(prompt),
        None => {
            prompt.rendered_row < screen::active_block_document_base(screen)
                && rendered_row_info(screen, prompt.rendered_row)
                    .is_some_and(|info| info.row.prompt_start)
        }
    }
}

fn rendered_command_start_point(
    prompt: PromptRef,
    screen: &Screen,
) -> Option<TextPoint> {
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    for (offset, row) in info.prompt_rows().enumerate() {
        if let Some(col) = valid_command_start_col(row, row.command_start_col) {
            return Some(TextPoint {
                row: prompt.rendered_row + offset as u64,
                col,
            });
        }
    }
    None
}

fn first_content_col(row: &crate::Row) -> u32 {
    row.cells.iter().position(|cell| cell != " ").unwrap_or(0) as u32
}

fn output_start_col(row: &Row) -> u32 {
    row.output_start_col
        .unwrap_or_else(|| first_content_col(row))
}

fn valid_command_start_col(
    row: &Row,
    col: Option<u32>,
) -> Option<u32> {
    let col = col?;
    if col == 0 && row.prompt_start && row.content_len() > 0 {
        return None;
    }
    Some(col)
}

fn block_text_end<'a>(
    first_row: u64,
    mut rows: impl DoubleEndedIterator<Item = &'a Row> + ExactSizeIterator,
) -> TextPoint {
    // Keep the prompt row even when it contains only markers.
    let row_count = rows
        .rposition(|row| row.printed_len() > 0)
        .map_or(1, |last| last + 1);
    text_point_from_row_start(first_row + row_count as u64)
}

fn rendered_block_end(
    prompt: PromptRef,
    meta: Option<&CommandMeta>,
    screen: &Screen,
    info: &RenderedRowInfo<'_>,
    prompt_rows: usize,
) -> TextPoint {
    let active_finish = command_finished_point(meta).map(|mut finished| {
        finished.row +=
            screen::active_block_document_base(screen) - screen.grid.total_popped as u64;
        finished
    });
    let mut finished = active_finish.or(info.archived_finish);
    let end = info.local + prompt_rows;
    if end < info.len {
        let next_row = prompt.rendered_row + prompt_rows as u64;
        finished = finished.filter(|finish| finish.row < next_row);
    }
    let Some(finished) = finished else {
        return block_text_end(prompt.rendered_row, info.rows.range(info.local..end));
    };
    trim_padding_before_finish(screen, finished)
}

fn trim_padding_before_finish(
    screen: &Screen,
    finished: TextPoint,
) -> TextPoint {
    let Some(info) = rendered_row_info(screen, finished.row) else {
        return finished;
    };
    if !row_has_only_padding_before(info.row, finished.col as usize) {
        return finished;
    }
    // A line feed can leave the cursor partway across an empty line. Resizing
    // can wrap that padding if text was printed after the finish marker.
    let mut start = finished.row;
    for previous in info
        .rows
        .range(..info.local)
        .rev()
        .take_while(|row| row.wrapped)
    {
        if !row_has_only_padding_before(previous, previous.printed_len()) {
            return finished;
        }
        start -= 1;
    }
    text_point_from_row_start(start)
}

fn rendered_command_text_range(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let [_, command, _] = prompt_ranges(prompt, command_metas, screen)?;
    command
}

fn command_end_before_output(
    screen: &Screen,
    start: TextPoint,
    output: TextPoint,
) -> TextPoint {
    if output.row > start.row && rendered_row_has_only_padding_before(screen, output) {
        text_point_from_row_start(output.row)
    } else {
        output
    }
}

fn rendered_row_has_only_padding_before(
    screen: &Screen,
    point: TextPoint,
) -> bool {
    let wraps_from_previous = point
        .row
        .checked_sub(1)
        .and_then(|row| rendered_row_info(screen, row))
        .is_some_and(|previous| previous.row.wrapped);
    !wraps_from_previous
        && rendered_row_info(screen, point.row)
            .is_some_and(|info| row_has_only_padding_before(info.row, point.col as usize))
}

fn row_has_only_padding_before(
    row: &Row,
    col: usize,
) -> bool {
    row.cells
        .iter()
        .zip(&row.spaces)
        .take(col)
        .all(|(cell, space)| cell == " " && *space != CellSpace::Printed)
}

fn rendered_output_text_range(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let [_, _, output] = prompt_ranges(prompt, command_metas, screen)?;
    output
}

fn rendered_command_and_output_text_range(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let [combined, _, _] = prompt_ranges(prompt, command_metas, screen)?;
    combined
}

fn prompt_ranges(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<[Option<TextRange>; 3]> {
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    let meta = prompt
        .active_abs_row
        .and_then(|row| command_metas.get(&row));
    Some(rendered_command_block_ranges(prompt, meta, screen, &info))
}

fn rendered_command_block_ranges(
    prompt: PromptRef,
    meta: Option<&CommandMeta>,
    screen: &Screen,
    info: &RenderedRowInfo<'_>,
) -> [Option<TextRange>; 3] {
    let mut command = None;
    let mut output = None;
    let mut row_count = 0;
    for (offset, row) in info.prompt_rows().enumerate() {
        let rendered_row = prompt.rendered_row + offset as u64;
        if command.is_none()
            && let Some(col) = valid_command_start_col(row, row.command_start_col)
        {
            command = Some(TextPoint {
                row: rendered_row,
                col,
            });
        }
        if output.is_none() && row.output_start {
            output = Some(TextPoint {
                row: rendered_row,
                col: output_start_col(row),
            });
        }
        row_count = offset + 1;
    }
    if command.is_none() && output.is_none() {
        return [None; 3];
    }

    let end = rendered_block_end(prompt, meta, screen, info, row_count);
    let command_range = command.and_then(|start| {
        let end = output.map_or(end, |output| {
            command_end_before_output(screen, start, output)
        });
        text_range(start, end)
    });
    let output_range = output.and_then(|start| text_range(start, end));
    let combined_range = command.and_then(|start| text_range(start, end));
    [combined_range, command_range, output_range]
}

fn extract_rendered_range_text(
    screen: &Screen,
    range: TextRange,
) -> String {
    let [text] = extract_rendered_ranges(screen, [Some(range)]);
    text
}

// The first range is the combined text when there are multiple ranges.
// Reuse its decoded bytes where the other ranges request the same columns.
fn extract_rendered_ranges<const N: usize>(
    screen: &Screen,
    ranges: [Option<TextRange>; N],
) -> [String; N] {
    let mut texts = std::array::from_fn(|_| String::new());
    let ranges = ranges.map(|range| {
        let range = range?;
        Some((range, last_row_in_range(range)?))
    });
    let Some(first_row) = ranges
        .iter()
        .flatten()
        .map(|(range, _)| range.start.row)
        .min()
    else {
        return texts;
    };
    let last_row = ranges
        .iter()
        .flatten()
        .map(|(_, last)| *last)
        .max()
        .unwrap_or(first_row);
    let Some(info) = rendered_row_info(screen, first_row) else {
        return texts;
    };
    for (offset, row) in info.following_rows().enumerate() {
        let rendered_row = first_row + offset as u64;
        if rendered_row > last_row {
            break;
        }
        let continued = offset > 0 && info.rows[info.local + offset - 1].wrapped;
        let default_start = std::cell::LazyCell::new(|| rendered_row_text_start(row, continued));
        let mut decoded: Option<((usize, usize), std::ops::Range<usize>)> = None;
        for (index, bounds) in ranges.iter().enumerate() {
            let Some((range, last)) = bounds else {
                continue;
            };
            if !(range.start.row..=*last).contains(&rendered_row) {
                continue;
            }
            let start = if rendered_row == range.start.row {
                range.start.col as usize
            } else {
                *default_start
            };
            let end = if rendered_row == range.end.row {
                (range.end.col as usize).min(row.cells.len())
            } else {
                row.cells.len()
            };
            let (earlier, current) = texts.split_at_mut(index);
            let text = &mut current[0];
            let byte_start = text.len();
            if let Some((columns, bytes)) = &decoded
                && *columns == (start, end)
            {
                text.push_str(&earlier[0][bytes.clone()]);
            } else {
                append_prompt_row_text(row, text, start, end);
                if index == 0 {
                    decoded = Some(((start, end), byte_start..text.len()));
                }
            }
            if rendered_row < *last && !row.wrapped {
                text.push('\n');
            }
        }
    }
    texts
}

fn rendered_row_text_start(
    row: &Row,
    continued: bool,
) -> usize {
    if row.output_start && !continued {
        let prefix = output_start_col(row).min(row.len()) as usize;
        if row_has_only_padding_before(row, prefix) {
            return prefix;
        }
    }
    0
}

/// Extract the command text associated with a prompt row.
pub(crate) fn command_text_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let meta = command_metas.get(&prompt_abs);
    let text = extract_range_text(screen, command_text_range(prompt_abs, meta, screen)?);
    if text.is_empty() { None } else { Some(text) }
}

pub(crate) fn capture_observed_command(
    screen: &Screen,
    prompt_abs: u64,
    output: TextPoint,
) -> ObservedCommand {
    let capture = || {
        let prompt = prompt_ref_for_active_abs(screen, prompt_abs)?;
        let start = rendered_command_start_point(prompt, screen)?;
        let offset = screen::active_block_document_base(screen) - screen.grid.total_popped as u64;
        let output = TextPoint {
            row: output.row + offset,
            ..output
        };
        let range = text_range(start, command_end_before_output(screen, start, output))?;
        let text = extract_rendered_range_text(screen, range);
        let authenticated = rendered_row_info(screen, prompt.rendered_row)?
            .row
            .authenticated_prompt
            .is_some();
        let rerunnable = authenticated && command_cells_can_rerun(screen, range, &text).is_some();
        Some(ObservedCommand {
            text: (!text.is_empty()).then_some(text),
            rerunnable,
        })
    };
    // Record empty captures too. A second C marker must not adopt output.
    capture().unwrap_or(ObservedCommand {
        text: None,
        rerunnable: false,
    })
}

fn observed_command<'a>(
    prompt: PromptRef,
    command_metas: &'a HashMap<u64, CommandMeta>,
    info: &RenderedRowInfo<'a>,
) -> Option<&'a ObservedCommand> {
    match prompt.active_abs_row {
        Some(row) => command_metas.get(&row)?.observed_command.as_ref(),
        None => info.archived_command,
    }
}

/// Return authenticated command text. Once output starts, use only the
/// visible text observed before output could rewrite the command cells.
pub fn rerun_text_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    if !rendered_row_matches_prompt(screen, prompt) {
        return None;
    }
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    info.row.authenticated_prompt?;
    if let Some(capture) = observed_command(prompt, command_metas, &info) {
        return capture.rerunnable.then(|| capture.text.clone()).flatten();
    }
    let prompt_abs = prompt.active_abs_row?;
    if command_metas.get(&prompt_abs)?.finished_at.is_some() {
        return None;
    }
    let range = rendered_command_text_range(prompt, command_metas, screen)?;
    let text = extract_rendered_range_text(screen, range);
    command_cells_can_rerun(screen, range, &text)?;
    Some(text)
}

fn command_cells_can_rerun(
    screen: &Screen,
    range: TextRange,
    text: &str,
) -> Option<()> {
    let info = rendered_row_info(screen, range.start.row)?;
    let last = last_row_in_range(range)?;
    for index in range.start.row..=last {
        let row = info
            .rows
            .get(info.local + (index - range.start.row) as usize)?;
        let start = if index == range.start.row {
            range.start.col as usize
        } else {
            0
        };
        let end = if index == range.end.row {
            range.end.col as usize
        } else {
            row.wrapped_text_limit()
        };
        if row
            .attrs
            .get(start..end)?
            .iter()
            .any(|attrs| attrs.contains(font41::attrs::CellAttrs::HIDDEN))
        {
            return None;
        }
    }
    // Bracketed paste strips end markers, including a CSI byte at the
    // end of a UTF-8 character. Never preview text that paste would alter.
    if text.chars().any(|ch| ch.is_control() && ch != '\n')
        || text.as_bytes().windows(5).any(|bytes| bytes == b"\x9b201~")
    {
        return None;
    }
    (!text.trim().is_empty()).then_some(())
}

/// Extract the command text associated with a rendered prompt.
pub fn command_text_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    if !rendered_row_matches_prompt(screen, prompt) {
        return None;
    }
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    if let Some(capture) = observed_command(prompt, command_metas, &info) {
        return capture.text.clone();
    }
    if let Some(text) = rendered_command_text(prompt, command_metas, screen) {
        return Some(text);
    }
    active_command_text_fallback(prompt, command_metas, screen)
}

fn active_command_text_fallback(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let prompt_abs = prompt.active_abs_row?;
    if !has_valid_command_start(command_metas.get(&prompt_abs), screen) {
        return None;
    }
    command_text_at(prompt_abs, command_metas, screen)
}

fn has_valid_command_start(
    meta: Option<&CommandMeta>,
    screen: &Screen,
) -> bool {
    let Some(meta) = meta.filter(|meta| !meta.command_cells_overwritten) else {
        return false;
    };
    meta.command_row
        .and_then(|row| selection::absolute_row_to_local(screen, row))
        .and_then(|local| screen.grid.rows.get(local))
        .and_then(|row| valid_command_start_col(row, meta.command_col))
        .is_some()
}

fn rendered_command_text(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let text = extract_rendered_range_text(
        screen,
        rendered_command_text_range(prompt, command_metas, screen)?,
    );
    if text.is_empty() { None } else { Some(text) }
}

/// Return the OSC 633 `E` command-line metadata associated with a prompt row.
pub(crate) fn untrusted_command_line_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
) -> Option<&str> {
    command_metas
        .get(&prompt_abs)?
        .untrusted_command_line
        .as_deref()
        .filter(|text| !text.is_empty())
}

/// Extract command output associated with a prompt row.
pub(crate) fn output_text_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let meta = command_metas.get(&prompt_abs);
    let text = extract_range_text(screen, output_text_range(prompt_abs, meta, screen)?);
    if text.is_empty() { None } else { Some(text) }
}

/// Extract command output associated with a rendered prompt.
pub fn output_text_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    if !rendered_row_matches_prompt(screen, prompt) {
        return None;
    }
    if let Some(text) = rendered_output_text(prompt, command_metas, screen) {
        return Some(text);
    }
    if let Some(prompt_abs) = prompt.active_abs_row
        && let Some(text) = output_text_at(prompt_abs, command_metas, screen)
    {
        return Some(text);
    }
    None
}

fn rendered_output_text(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let text = extract_rendered_range_text(
        screen,
        rendered_output_text_range(prompt, command_metas, screen)?,
    );
    if text.is_empty() { None } else { Some(text) }
}

/// Extract command text plus output associated with a prompt row.
pub(crate) fn command_and_output_text_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let meta = command_metas.get(&prompt_abs);
    let text = extract_range_text(
        screen,
        command_and_output_text_range(prompt_abs, meta, screen)?,
    );
    if text.is_empty() { None } else { Some(text) }
}

/// Extract command text plus output associated with a rendered prompt.
pub fn command_and_output_text_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    if !rendered_row_matches_prompt(screen, prompt) {
        return None;
    }
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    let combined = rendered_command_and_output_text(prompt, command_metas, screen);
    if let Some(capture) = observed_command(prompt, command_metas, &info) {
        if combined.is_some()
            && rendered_command_text(prompt, command_metas, screen).as_deref()
                == capture.text.as_deref()
        {
            return combined;
        }
        let output = output_text_for_prompt(prompt, command_metas, screen);
        return join_captured_command_and_output(capture, output.as_deref());
    }
    combined.or_else(|| command_and_output_text_at(prompt.active_abs_row?, command_metas, screen))
}

fn join_captured_command_and_output(
    capture: &ObservedCommand,
    output: Option<&str>,
) -> Option<String> {
    match (capture.text.as_deref(), output) {
        (Some(command), Some(output)) if !command.ends_with('\n') => {
            Some(format!("{command}\n{output}"))
        }
        (Some(command), Some(output)) => Some(format!("{command}{output}")),
        (Some(text), None) | (None, Some(text)) => Some(text.to_owned()),
        (None, None) => None,
    }
}

fn rendered_command_and_output_text(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let text = extract_rendered_range_text(
        screen,
        rendered_command_and_output_text_range(prompt, command_metas, screen)?,
    );
    if text.is_empty() { None } else { Some(text) }
}

/// Return the recorded runtime for a completed command.
pub(crate) fn command_duration_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
) -> Option<Duration> {
    let meta = command_metas.get(&prompt_abs)?;
    let start = meta.started_at?;
    let end = meta.finished_at?;
    Some(end.duration_since(start))
}

/// Return the recorded runtime for a completed rendered command.
pub fn command_duration_for_prompt(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<Duration> {
    if !rendered_row_matches_prompt(screen, prompt) {
        return None;
    }
    match prompt.active_abs_row {
        Some(row) => command_duration_at(row, command_metas),
        None => rendered_row_info(screen, prompt.rendered_row)?.archived_duration,
    }
}

pub(crate) fn navigation_prompt_rows<'a>(
    screen: &'a Screen,
    keep: impl Fn(Option<i32>) -> bool + Copy + 'a,
) -> impl Iterator<Item = u64> + 'a {
    screen::completed_document_blocks(screen)
        .flat_map(move |(base, block)| {
            block
                .prompt_markers
                .iter()
                .filter(move |&&(_, status)| keep(status))
                .map(move |&(row, _)| base + row as u64)
        })
        .chain(navigation_rows(
            screen::active_block_document_base(screen),
            &screen.grid.rows,
            screen::active_block_rendered_rows_len(screen),
            keep,
        ))
}

fn navigation_rows<'a>(
    base: u64,
    rows: &'a std::collections::VecDeque<Row>,
    len: usize,
    keep: impl Fn(Option<i32>) -> bool + 'a,
) -> impl Iterator<Item = u64> + 'a {
    rows.iter()
        .take(len)
        .enumerate()
        .filter(move |(_, row)| row.prompt_start && keep(row.command_exit_status()))
        .map(move |(local, _)| base + local as u64)
}

/// Replace the current selection with the command text at a prompt row.
pub(crate) fn select_command_at(
    selection: &mut Option<Selection>,
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) {
    let meta = command_metas.get(&prompt_abs);
    let Some(range) = command_text_range(prompt_abs, meta, screen) else {
        return;
    };
    select_text_range(
        selection,
        range,
        &extract_range_text(screen, range),
        false,
        |row| selection::absolute_row_to_local(screen, row).map(|local| &screen.grid.rows[local]),
    );
}

/// Replace the current selection with the command text at a rendered prompt.
pub fn select_command_for_prompt(
    selection: &mut Option<Selection>,
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) {
    if !rendered_row_matches_prompt(screen, prompt) {
        return;
    }
    if select_rendered_command_for_prompt(selection, prompt, command_metas, screen) {
        return;
    }
    if let Some(prompt_abs) = prompt.active_abs_row
        && has_valid_command_start(command_metas.get(&prompt_abs), screen)
        && command_metas[&prompt_abs]
            .observed_command
            .as_ref()
            .is_none_or(|capture| {
                command_text_at(prompt_abs, command_metas, screen) == capture.text
            })
    {
        select_command_at(selection, prompt_abs, command_metas, screen);
    }
}

fn select_rendered_command_for_prompt(
    selection: &mut Option<Selection>,
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> bool {
    let Some(range) = rendered_command_text_range(prompt, command_metas, screen) else {
        return false;
    };
    let text = extract_rendered_range_text(screen, range);
    let Some(info) = rendered_row_info(screen, prompt.rendered_row) else {
        return false;
    };
    if observed_command(prompt, command_metas, &info)
        .is_some_and(|capture| capture.text.as_deref() != Some(&text))
    {
        return false;
    }
    select_text_range(selection, range, &text, true, |row| {
        rendered_row_info(screen, row).map(|info| info.row)
    })
}

fn select_text_range<'a>(
    selection: &mut Option<Selection>,
    range: TextRange,
    text: &str,
    rendered: bool,
    lookup: impl FnOnce(u64) -> Option<&'a Row>,
) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let anchor = SelectionPoint {
        row: range.start.row,
        col: range.start.col,
    };
    let Some(head) = selection_head(range, lookup) else {
        return false;
    };
    *selection = Some(Selection {
        anchor,
        head,
        mode: SelectionMode::Exact,
        rendered,
        origin: anchor,
    });
    true
}

fn selection_head<'a>(
    range: TextRange,
    lookup: impl FnOnce(u64) -> Option<&'a Row>,
) -> Option<SelectionPoint> {
    let row = last_row_in_range(range)?;
    let last = lookup(row);
    let col = if range.end.col > 0 {
        last.map_or(range.end.col, |last| range.end.col.min(last.len()))
            .checked_sub(1)?
    } else {
        last.map_or(0, |last| last.printed_len().saturating_sub(1) as u32)
    };
    Some(SelectionPoint { row, col })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::CommandBlockState;
    use super::TextPoint;
    use super::TextRange;
    use super::command_and_output_text_at;
    use super::command_and_output_text_for_prompt;
    use super::command_block_document;
    use super::command_text_at;
    use super::command_text_for_prompt;
    use super::find_prompt_for_screen_row;
    use super::find_prompt_ref_for_screen_row;
    use super::output_text_at;
    use super::output_text_for_prompt;
    use super::previous_command_block_matching;
    use super::select_command_at;
    use super::select_command_for_prompt;
    use super::selection_head;
    use crate::screen;
    use crate::selection;
    use crate::test_support::TestTerm;
    use crate::test_support::emit_prompt;
    use crate::view;

    #[test]
    fn command_selection_head_clips_explicit_ends_and_preserves_printed_spaces() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"cmd  ");
        let last = &term.inner.active.grid.rows[0];
        for (end, expected_col) in [
            (TextPoint { row: 0, col: 20 }, 7),
            (TextPoint { row: 1, col: 0 }, 4),
        ] {
            let range = TextRange {
                start: TextPoint { row: 0, col: 0 },
                end,
            };
            let head = selection_head(range, |row| {
                assert_eq!(row, 0);
                Some(last)
            })
            .unwrap();
            assert_eq!((head.row, head.col), (0, expected_col));
        }
    }

    #[test]
    fn indicator_status_formats_path_and_running_command() {
        let mut term = TestTerm::new(16, 4, 100, 16, 8);
        term.metadata.current_directory = Some(PathBuf::from("/tmp/project"));
        term.process(b"\x1b[1$~");
        term.process(b"\x1b]133;A\x07");
        term.process(b"$ ");
        term.process(b"\x1b]133;B\x07");
        term.process(b"cargo test");
        term.process(b"\x1b]133;C\x07");

        assert_eq!(
            term.indicator_status_text().as_deref(),
            Some("/ > tmp > project > cargo test")
        );
    }

    #[test]
    fn indicator_status_omits_command_when_not_running() {
        let mut term = TestTerm::new(16, 4, 100, 16, 8);
        term.metadata.current_directory = Some(PathBuf::from("/tmp/project"));
        term.process(b"\x1b[1$~");
        term.process(b"\x1b]133;A\x07");
        term.process(b"$ ");
        term.process(b"\x1b]133;B\x07");
        term.process(b"cargo test");
        term.process(b"\x1b]133;C\x07");
        term.process(b"\x1b]133;D;0\x07");

        assert_eq!(
            term.indicator_status_text().as_deref(),
            Some("/ > tmp > project")
        );
    }

    #[test]
    fn status_command_flattens_separators_and_format_characters() {
        assert_eq!(
            super::flatten_status_command_text("echo\u{2028}a\u{2029}b\u{202e}c").as_deref(),
            Some("echo a b c")
        );
    }

    #[test]
    fn indicator_status_prefers_observed_command_text() {
        let mut term = TestTerm::new(24, 4, 100, 16, 8);
        term.metadata.current_directory = Some(PathBuf::from("/tmp/project"));
        term.process(b"\x1b[1$~");
        term.process(b"\x1b]633;A\x07");
        term.process(b"$ ");
        term.process(b"\x1b]633;B\x07");
        term.process(b"screen text");
        term.process(b"\x1b]633;E;cargo\\x20test\\x20--workspace\x07");
        term.process(b"\x1b]633;C\x07");

        assert_eq!(
            term.indicator_status_text().as_deref(),
            Some("/ > tmp > project > screen text")
        );
    }

    #[test]
    fn indicator_status_tracks_running_command_after_resize_wrap() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.metadata.current_directory = Some(PathBuf::from("/tmp/project"));
        term.process(b"\x1b[1$~");
        term.process(b"\x1b]133;A\x07");
        term.process(b"$ ");
        term.process(b"\x1b]133;B\x07");
        term.process(b"abcdefghijkl");
        term.process(b"\r\n\x1b]133;C\x07");

        term.resize(8, 4);

        assert_eq!(
            term.indicator_status_text().as_deref(),
            Some("/ > tmp > project > abcdefghijkl")
        );
    }

    #[test]
    fn command_and_output_text_use_same_line_osc_133_columns() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07");
        term.process(b"$ ");
        term.process(b"\x1b]133;B\x07");
        term.process(b"cargo");
        term.process(b"\x1b]133;C\x07");
        term.process(b"out");
        term.process(b"\x1b]133;D;0\x07");

        assert_eq!(
            command_text_at(0, &term.metadata.command_metas, &term.active).as_deref(),
            Some("cargo")
        );
        assert_eq!(
            output_text_at(0, &term.metadata.command_metas, &term.active).as_deref(),
            Some("out")
        );
        assert_eq!(
            command_and_output_text_at(0, &term.metadata.command_metas, &term.active).as_deref(),
            Some("cargoout")
        );
    }

    #[test]
    fn unfinished_command_text_and_selection_follow_soft_wraps() {
        let mut term = TestTerm::new(8, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        let metas = &term.metadata.command_metas;

        assert_eq!(
            command_text_at(0, metas, &term.active).as_deref(),
            Some("abcdefghijk")
        );
        let mut selected = None;
        select_command_at(&mut selected, 0, metas, &term.active);
        assert_eq!(
            selection::selection_text(selected.as_ref(), &term.active).as_deref(),
            Some("abcdefghijk")
        );
    }

    #[test]
    fn running_command_output_ignores_unused_screen_rows() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
        let prompt = super::prompt_ref_for_active_abs(&term.active, 0).unwrap();

        for (output, expected) in [("", None), ("first\r\n\r\nlast\r\n", Some("first\n\nlast"))] {
            term.process(output.as_bytes());
            let metas = &term.metadata.command_metas;
            assert_eq!(output_text_at(0, metas, &term.active).as_deref(), expected);
            assert_eq!(
                output_text_for_prompt(prompt, metas, &term.active).as_deref(),
                expected
            );
        }
    }

    #[test]
    fn page_memory_keeps_command_markers_with_their_own_prompt() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b[V\x1b]133;A\x07first\r\n");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07run\x1b]133;C\x07result\r\n");
        term.process(b"\x1b]133;A\x07third");
        assert!(screen::page_memory_active(term.active()));

        let document = command_block_document(&term.active, &term.metadata.command_metas);
        assert_eq!(document.blocks.len(), 3);
        assert_eq!(document.blocks[0].command, None);
        assert_eq!(document.blocks[0].output, None);
        let mut selected = None;
        select_command_for_prompt(
            &mut selected,
            document.blocks[0].prompt,
            &term.metadata.command_metas,
            &term.active,
        );
        assert!(selected.is_none());
        let second = &document.blocks[1];
        assert_eq!(second.command.as_ref().unwrap().text, "run");
        assert_eq!(second.output.as_deref(), Some("result"));
        assert_eq!(second.command_and_output.as_deref(), Some("runresult"));
    }

    #[test]
    fn copy_stops_at_command_finish_in_active_and_archived_blocks() {
        for (output, expected, combined) in [
            ("result", Some("result"), "runresult"),
            ("result\r\n", Some("result"), "runresult"),
            ("result\n", Some("result"), "runresult"),
            ("", None, "run"),
        ] {
            let mut term = TestTerm::new(20, 6, 100, 16, 8);
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07prev\x1b]133;C\x07done\x1b]133;D;0\x07");
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07run\x1b]133;C\x07");
            term.process(output.as_bytes());
            term.process(b"\x1b]133;D;0\x07after\r\nbackground");

            for archived in [false, true] {
                if archived {
                    term.process(b"\r\n\x1b]133;A\x07$ next");
                }
                for cols in [20, 7, 20] {
                    term.resize(cols, 6);
                    let document =
                        command_block_document(&term.active, &term.metadata.command_metas);
                    let block = &document.blocks[1];
                    assert_eq!(block.prompt.active_abs_row.is_none(), archived);
                    assert_eq!(
                        block.output.as_deref(),
                        expected,
                        "width {cols}, archived {archived}"
                    );
                    assert_eq!(block.command_and_output.as_deref(), Some(combined));
                }
            }
        }
    }

    #[test]
    fn erasing_the_first_output_line_preserves_command_and_output_boundaries() {
        let mut term = TestTerm::new(40, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07old");
        term.process(b"\r\x1b[2Knew\r\n\x1b]133;D;0\x07");

        for archived in [false, true] {
            if archived {
                term.process(b"\x1b]133;A\x07$ next");
            }
            let metas = &term.metadata.command_metas;
            let document = command_block_document(&term.active, metas);
            let prompt = document.blocks[0].prompt;
            assert_eq!(prompt.active_abs_row.is_none(), archived);
            assert_eq!(
                command_text_for_prompt(prompt, metas, &term.active).as_deref(),
                Some("run")
            );
            assert_eq!(
                output_text_for_prompt(prompt, metas, &term.active).as_deref(),
                Some("new")
            );
        }
    }

    #[test]
    fn growing_a_multiline_prompt_replaces_its_old_command_start() {
        let mut term = TestTerm::new(40, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07header\r\n$ \x1b]133;B\x07run");
        term.process(b"\r\x1b[A\x1b]133;A\x07header\r\nextra\r\n$ \x1b]133;B\x07run");

        let metas = &term.metadata.command_metas;
        let document = command_block_document(&term.active, metas);
        let prompt = document.blocks[0].prompt;
        assert_eq!(
            command_text_for_prompt(prompt, metas, &term.active).as_deref(),
            Some("run")
        );
        let mut selected = None;
        select_command_for_prompt(&mut selected, prompt, metas, &term.active);
        assert_eq!(
            selection::selection_text(selected.as_ref(), &term.active).as_deref(),
            Some("run")
        );
    }

    #[test]
    fn command_text_and_selection_stop_at_finish_without_output_marker() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdef\x1b]133;D;0\x07after");

        for archived in [false, true] {
            if archived {
                term.process(b"\r\n\x1b]133;A\x07$ next");
            }
            for cols in [20, 6] {
                term.resize(cols, 6);
                let document = command_block_document(&term.active, &term.metadata.command_metas);
                let block = &document.blocks[0];
                assert_eq!(block.prompt.active_abs_row.is_none(), archived);
                assert_eq!(block.command.as_ref().unwrap().text, "abcdef");
                assert_eq!(block.output, None);

                let mut selected = None;
                select_command_for_prompt(
                    &mut selected,
                    block.prompt,
                    &term.metadata.command_metas,
                    &term.active,
                );
                assert_eq!(
                    selection::selection_text(selected.as_ref(), &term.active).as_deref(),
                    Some("abcdef")
                );
            }
        }
    }

    #[test]
    fn stale_active_prompt_does_not_copy_from_reused_absolute_row() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07");
        let old =
            command_block_document(&term.active, &term.metadata.command_metas).blocks[0].prompt;

        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07new\x1b]133;C\x07output");
        let document = command_block_document(&term.active, &term.metadata.command_metas);
        let new = &document.blocks[1];
        assert_eq!(old.active_abs_row, new.prompt.active_abs_row);
        assert_ne!(old.rendered_row, new.prompt.rendered_row);
        assert_eq!(new.output.as_deref(), Some("output"));

        let metas = &term.metadata.command_metas;
        assert_eq!(output_text_for_prompt(old, metas, &term.active), None);
        assert_eq!(
            command_and_output_text_for_prompt(old, metas, &term.active),
            None
        );
    }

    #[test]
    fn command_selection_keeps_printed_trailing_spaces() {
        for (command, expected) in [("run  \r\n", "run  "), ("run\r\n  ", "run\n  ")] {
            let mut term = TestTerm::new(20, 4, 100, 16, 8);
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");
            term.process(command.as_bytes());
            term.process(b"\x1b]133;C\x07out");

            let mut selected = None;
            select_command_at(&mut selected, 0, &term.metadata.command_metas, &term.active);
            assert_eq!(
                selection::selection_text(selected.as_ref(), &term.active).as_deref(),
                Some(expected)
            );

            for archived in [false, true] {
                if archived {
                    term.process(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ next");
                }
                let document = command_block_document(&term.active, &term.metadata.command_metas);
                let mut selected = None;
                select_command_for_prompt(
                    &mut selected,
                    document.blocks[0].prompt,
                    &term.metadata.command_metas,
                    &term.active,
                );
                assert!(
                    selected
                        .as_ref()
                        .is_some_and(|selection| selection.rendered)
                );
                assert_eq!(
                    selection::selection_text(selected.as_ref(), &term.active).as_deref(),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn select_command_at_stops_at_same_line_output_column() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07cargo\x1b]133;C\x07out");

        let mut selection = None;
        select_command_at(
            &mut selection,
            0,
            &term.metadata.command_metas,
            &term.active,
        );

        let selection = selection.expect("command selected");
        assert_eq!(selection.anchor.row, 0);
        assert_eq!(selection.anchor.col, 2);
        assert_eq!(selection.head.row, 0);
        assert_eq!(selection.head.col, 6);
    }

    #[test]
    fn find_prompt_for_screen_row_ignores_completed_block_output_rows() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        emit_prompt(&mut term, "$ a", 1, 0);
        term.process(b"\x1b]133;A\x07$ b");
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);

        assert!(term.active.archive.blocks()[0].grid.rows[1].output_start);
        assert_eq!(
            find_prompt_for_screen_row(&term.active, &term.inner.viewport, 1),
            None
        );
    }

    #[test]
    fn find_prompt_for_screen_row_finds_active_command_output_rows() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ a\x1b]133;B\x07\n\x1b]133;C\x07out");

        assert!(term.active.grid.rows[1].output_start);
        assert_eq!(
            find_prompt_for_screen_row(&term.active, &term.inner.viewport, 3),
            Some(0)
        );
    }

    #[test]
    fn find_prompt_ref_for_screen_row_finds_completed_block_output_rows() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07ab\n\x1b]133;C\x07out0\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ b");
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);

        let prompt = find_prompt_ref_for_screen_row(&term.active, &term.inner.viewport, 1)
            .expect("completed block prompt");

        assert_eq!(prompt.rendered_row, 0);
        assert_eq!(prompt.active_abs_row, None);
        assert_eq!(
            command_text_for_prompt(prompt, &term.metadata.command_metas, &term.active).as_deref(),
            Some("ab")
        );
        assert_eq!(
            output_text_for_prompt(prompt, &term.metadata.command_metas, &term.active).as_deref(),
            Some("out0")
        );
        assert_eq!(
            command_and_output_text_for_prompt(prompt, &term.metadata.command_metas, &term.active)
                .as_deref(),
            Some("ab\nout0")
        );
    }

    #[test]
    fn rendered_prompt_lookup_includes_marker_rows_and_falls_back_to_the_archive() {
        let mut term = TestTerm::new(12, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ two\r\nlive text");

        // Move the live marker below the first live row to exercise the
        // archive fallback for a click before it.
        term.active
            .grid
            .rows
            .edit_shell_marks(0, |row| row.prompt_start = false);
        term.active
            .grid
            .rows
            .edit_shell_marks(1, |row| row.prompt_start = true);
        let archived_row = term.active.archive.row_base();
        let active_row = screen::active_block_document_base(&term.active);
        let archived = Some(super::PromptRef {
            rendered_row: archived_row,
            active_abs_row: None,
        });
        let live = Some(super::PromptRef {
            rendered_row: active_row + 1,
            active_abs_row: Some(term.active.grid.total_popped as u64 + 1),
        });
        for row in [archived_row, active_row - 1, active_row] {
            assert_eq!(
                super::find_prompt_ref_at_document_row(&term.active, row),
                archived
            );
        }
        assert_eq!(
            super::find_prompt_ref_at_document_row(&term.active, active_row + 1),
            live
        );
    }

    #[test]
    fn select_command_for_prompt_selects_completed_block_command_row() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07ab\n\x1b]133;C\x07out0\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ b");
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);
        let prompt = find_prompt_ref_for_screen_row(&term.active, &term.inner.viewport, 1)
            .expect("completed block prompt");

        let mut selected = None;
        select_command_for_prompt(
            &mut selected,
            prompt,
            &term.metadata.command_metas,
            &term.active,
        );

        let selected = selected.expect("rendered command selection");
        assert!(selected.rendered);
        assert_eq!(
            selection::selection_text(Some(&selected), &term.active).as_deref(),
            Some("ab")
        );
    }

    #[test]
    fn command_text_for_prompt_requires_command_start_marker() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ ab\n\x1b]133;C\x07out0\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ next");
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);
        let prompt = find_prompt_ref_for_screen_row(&term.active, &term.inner.viewport, 1)
            .expect("completed block prompt");

        assert_eq!(
            command_text_for_prompt(prompt, &term.metadata.command_metas, &term.active),
            None
        );
    }

    #[test]
    fn command_text_for_prompt_rejects_prompt_start_column_marker() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07\x1b]133;B\x07$ ab\n\x1b]133;C\x07out0\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ next");
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);
        let prompt = find_prompt_ref_for_screen_row(&term.active, &term.inner.viewport, 1)
            .expect("completed block prompt");

        assert_eq!(
            command_text_for_prompt(prompt, &term.metadata.command_metas, &term.active),
            None
        );
    }

    #[test]
    fn select_command_for_prompt_requires_a_valid_command_start_marker() {
        for marker in ["", "\x1b]133;B\x07"] {
            let mut term = TestTerm::new(20, 4, 100, 16, 8);
            term.process(b"\x1b]133;A\x07");
            term.process(marker.as_bytes());
            term.process(b"$ prompt\x1b]133;C\x07output");
            let document = command_block_document(&term.active, &term.metadata.command_metas);

            let mut selected = None;
            select_command_for_prompt(
                &mut selected,
                document.blocks[0].prompt,
                &term.metadata.command_metas,
                &term.active,
            );

            assert!(selected.is_none());
        }
    }

    #[test]
    fn wrapped_command_text_distinguishes_spaces_from_wide_glyph_padding() {
        for command in ["echo hello", "echo\u{754c}"] {
            let mut term = TestTerm::new(7, 4, 100, 16, 8);
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");
            term.process(command.as_bytes());
            term.process(b"\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
            for archived in [false, true] {
                if archived {
                    term.process(b"\x1b]133;A\x07$ next");
                }
                let document = command_block_document(&term.active, &term.metadata.command_metas);
                assert_eq!(document.blocks[0].command.as_ref().unwrap().text, command);
            }
        }
    }

    #[test]
    fn fallback_command_text_and_duration_follow_width_reflow() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.process(b"\x1b[2;1H\x1b]133;A\x07prompt: \x1b]133;B\x07abc\r\n\x1b]133;C\x07result\x1b]133;D;0\x07");
        // Fill the line above the prompt after the prompt has started its
        // block.
        term.process(b"\x1b7\x1b[1;1H1234567890\x1b8");
        let old_prompt = term.metadata.current_prompt_row.unwrap();
        let duration =
            super::command_duration_at(old_prompt, &term.metadata.command_metas).unwrap();
        let command_row = selection::absolute_row_to_local(&term.active, old_prompt).unwrap();
        term.active.grid.rows[command_row].command_start_col = None;

        term.resize(7, 8);
        let new_prompt = term.metadata.current_prompt_row.unwrap();
        assert_ne!(new_prompt, old_prompt);
        let document = command_block_document(&term.active, &term.metadata.command_metas);
        let prompt = document.blocks[0].prompt;
        assert_eq!(prompt.active_abs_row, Some(new_prompt));
        assert_eq!(
            command_text_for_prompt(prompt, &term.metadata.command_metas, &term.active).as_deref(),
            Some("abc"),
        );
        let mut selected = None;
        select_command_for_prompt(
            &mut selected,
            prompt,
            &term.metadata.command_metas,
            &term.active,
        );
        assert_eq!(
            selection::selection_text(selected.as_ref(), &term.active).as_deref(),
            Some("abc")
        );
        assert_eq!(
            super::command_duration_for_prompt(prompt, &term.metadata.command_metas, &term.active),
            Some(duration)
        );

        term.process(b"\r\n\x1b]133;A\x07$ ");
        assert!(!term.metadata.command_metas.contains_key(&new_prompt));
        assert_eq!(
            term.active.archive.blocks().back().unwrap().duration,
            Some(duration)
        );
    }

    #[test]
    fn prompt_navigation_survives_merging_with_a_preceding_wrap() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.process(b"\x1b[2;1H\x1b]133;A\x07$ \x1b]133;B\x07abc\x1b]133;D;7\x07");
        term.resize(7, 8);
        // Wrap from the previous row into the established prompt.
        term.process(b"\x1b[1;1H1234567$");

        for width in [7, 20, 7, 20] {
            term.resize(width, 8);
            let absolute = term.metadata.current_prompt_row.unwrap();
            let local = selection::absolute_row_to_local(&term.active, absolute).unwrap();
            let row = &term.active.grid.rows[local];
            assert!(row.prompt_start, "width {width}");
            assert_eq!(row.exit_status, Some(7), "width {width}");
            let document = command_block_document(&term.active, &term.metadata.command_metas);
            assert_eq!(document.blocks.len(), 1, "width {width}");
            assert_eq!(
                previous_command_block_matching(&document, u64::MAX, |block| {
                    block.state == CommandBlockState::Failed
                })
                .map(|block| block.prompt.active_abs_row),
                Some(Some(absolute))
            );
        }
    }

    #[test]
    fn narrowing_moves_a_prompt_pulled_into_a_short_wrap() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.process(b"\x1b[2;1H\x1b]133;A\x07$ \x1b]133;B\x07abc\x1b]133;D;7\x07");
        term.process("\x1b[1;1H1234567890123456789界".as_bytes());
        assert_eq!(term.visible_row(0).wrap_end, Some(19));

        term.resize(7, 8);
        let absolute = term.metadata.current_prompt_row.unwrap();
        let row = &term.active.grid.rows[absolute as usize];
        assert_eq!(row.cells(), &["5", "6", "7", "8", "9", "界", ""]);
        assert!(row.prompt_start);
        assert_eq!(row.exit_status, Some(7));
    }

    #[test]
    fn width_reflow_clears_selection_and_advances_its_revision() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.process(b"selected text");
        let anchor = selection::SelectionPoint { row: 0, col: 0 };
        term.set_selection(Some(selection::Selection {
            anchor,
            head: selection::SelectionPoint { row: 0, col: 7 },
            mode: selection::SelectionMode::Char,
            rendered: false,
            origin: anchor,
        }));
        let revision = term.selection_revision();
        term.resize(20, 9);
        assert_eq!(term.selection_revision(), revision);
        assert!(term.has_selection());
        term.resize(7, 9);
        assert_eq!(term.selection_revision(), revision.wrapping_add(1));
        assert!(term.selection().is_none());
    }

    #[test]
    fn select_command_for_prompt_tracks_active_command_rows_after_resize_wrap() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\n\x1b]133;C\x07running");
        term.resize(8, 6);
        let document = command_block_document(&term.active, &term.metadata.command_metas);
        let prompt = document.blocks[1].prompt;

        let mut selected = None;
        select_command_for_prompt(
            &mut selected,
            prompt,
            &term.metadata.command_metas,
            &term.active,
        );

        let selected = selected.expect("active rendered command selection");
        assert!(selected.rendered);
        assert_eq!(
            selection::selection_text(Some(&selected), &term.active).as_deref(),
            Some("abcdefghijk")
        );
    }

    #[test]
    fn scroll_to_prev_prompt_moves_viewport() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ a", 3, 0);
        emit_prompt(&mut term, "$ b", 3, 0);
        emit_prompt(&mut term, "$ c", 3, 0);
        let before = term.active.offset;
        let viewport = term.inner.viewport;
        let document = command_block_document(&term.inner.active, &term.metadata.command_metas);
        view::scroll_to_prev_prompt(&mut term.inner.active, &viewport, &document);
        assert!(term.active.offset > before);
    }

    #[test]
    fn scroll_to_prev_prompt_silent_with_no_marks() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"plain\noutput\nwithout\nshell integration\n");
        let before = term.active.offset;
        let viewport = term.inner.viewport;
        let document = command_block_document(&term.inner.active, &term.metadata.command_metas);
        view::scroll_to_prev_prompt(&mut term.inner.active, &viewport, &document);
        assert_eq!(term.active.offset, before);
    }

    #[test]
    fn scroll_to_next_prompt_walks_forward() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ a", 3, 0);
        emit_prompt(&mut term, "$ b", 3, 0);
        emit_prompt(&mut term, "$ c", 3, 0);
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.viewport);
        let start = term.active.offset;
        let viewport = term.inner.viewport;
        let document = command_block_document(&term.inner.active, &term.metadata.command_metas);
        view::scroll_to_next_prompt(&mut term.inner.active, &viewport, &document);
        assert!(term.active.offset < start);
    }

    #[test]
    fn scroll_to_next_prompt_silent_at_last_prompt() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ only", 3, 0);
        let before = term.active.offset;
        let viewport = term.inner.viewport;
        let document = command_block_document(&term.inner.active, &term.metadata.command_metas);
        view::scroll_to_next_prompt(&mut term.inner.active, &viewport, &document);
        assert_eq!(term.active.offset, before);
    }
}
