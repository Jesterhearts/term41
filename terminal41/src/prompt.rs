//! Helpers for shell-integration prompt metadata.

use std::collections::HashMap;
use std::time::Duration;

use crate::CommandMeta;
use crate::Row;
use crate::Screen;
use crate::TerminalMetadata;
use crate::Viewport;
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
    let sanitized: String = command
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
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
struct TextPoint {
    row: u64,
    col: u32,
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

struct RenderedRowInfo<'a> {
    row: &'a crate::Row,
    rows: &'a std::collections::VecDeque<crate::Row>,
    local: usize,
    len: usize,
    archived_finish: Option<TextPoint>,
    archived_duration: Option<Duration>,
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
    let active_base = screen::active_block_document_base(screen);
    if let Some(prompt) = prompts_in_rows(
        active_base,
        &screen.grid.rows,
        screen::active_block_rendered_rows_len(screen),
        Some(screen.grid.total_popped as u64),
        start,
    )
    .next_back()
    {
        return Some(prompt);
    }
    let blocks: Vec<_> = screen::completed_document_blocks(screen)
        .take_while(|(base, _)| *base <= start)
        .collect();
    blocks.into_iter().rev().find_map(|(base, block)| {
        prompts_in_rows(
            base,
            &block.grid.rows,
            screen::command_block_rendered_rows_len(block),
            None,
            start,
        )
        .next_back()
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
    let mut base = screen.archive.row_base();
    for block in screen.archive.blocks() {
        let block_rows = screen::command_block_rendered_rows_len(block) as u64;
        if rendered_row < base + block_rows {
            let local = rendered_row.checked_sub(base)?;
            return Some(RenderedRowInfo {
                row: &block.grid.rows[local as usize],
                rows: &block.grid.rows,
                local: local as usize,
                len: block_rows as usize,
                archived_finish: block.finished.map(|point| TextPoint {
                    row: base + point.row as u64,
                    col: point.col as u32,
                }),
                archived_duration: block.duration,
            });
        }
        base += block_rows;
        if rendered_row == base {
            return None;
        }
        base += 1;
    }

    let active_base = base + screen.grid.total_popped as u64;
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

fn rendered_output_start_point(
    prompt: PromptRef,
    screen: &Screen,
) -> Option<TextPoint> {
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    for (offset, row) in info.prompt_rows().enumerate() {
        if row.output_start {
            return Some(TextPoint {
                row: prompt.rendered_row + offset as u64,
                col: row
                    .output_start_col
                    .unwrap_or_else(|| first_content_col(row)),
            });
        }
    }
    None
}

fn rendered_command_start_point(
    prompt: PromptRef,
    screen: &Screen,
) -> Option<TextPoint> {
    let info = rendered_row_info(screen, prompt.rendered_row)?;
    for (offset, row) in info.prompt_rows().enumerate() {
        if let Some(col) = valid_command_start_col(row) {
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

fn valid_command_start_col(row: &crate::Row) -> Option<u32> {
    let col = row.command_start_col?;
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

fn rendered_output_end_point(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<TextPoint> {
    let active_meta = prompt
        .active_abs_row
        .and_then(|prompt_abs| command_metas.get(&prompt_abs));
    let active_finish = command_finished_point(active_meta).map(|mut finished| {
        finished.row +=
            screen::active_block_document_base(screen) - screen.grid.total_popped as u64;
        finished
    });
    let mut info = rendered_row_info(screen, prompt.rendered_row)?;
    let mut finished = active_finish.or(info.archived_finish);
    let prompt_rows = info.prompt_rows().count();
    if info.local + prompt_rows < info.len {
        info.len = info.local + prompt_rows;
        let next_row = prompt.rendered_row + prompt_rows as u64;
        finished = finished.filter(|finish| finish.row < next_row);
    }
    let Some(finished) = finished else {
        return Some(block_text_end(prompt.rendered_row, info.following_rows()));
    };
    Some(trim_padding_before_finish(screen, finished))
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
    let start = rendered_command_start_point(prompt, screen)?;
    let end = rendered_output_start_point(prompt, screen)
        .map(|output| {
            if output.row > start.row && rendered_row_has_only_padding_before(screen, output) {
                text_point_from_row_start(output.row)
            } else {
                output
            }
        })
        .or_else(|| rendered_output_end_point(prompt, command_metas, screen))?;
    text_range(start, end)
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
    let start = rendered_output_start_point(prompt, screen)?;
    let end = rendered_output_end_point(prompt, command_metas, screen)?;
    text_range(start, end)
}

fn rendered_command_and_output_text_range(
    prompt: PromptRef,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<TextRange> {
    let start = rendered_command_start_point(prompt, screen)?;
    let end = rendered_output_end_point(prompt, command_metas, screen)?;
    text_range(start, end)
}

fn extract_rendered_range_text(
    screen: &Screen,
    range: TextRange,
) -> String {
    let Some(end_abs) = last_row_in_range(range) else {
        return String::new();
    };
    let Some(info) = rendered_row_info(screen, range.start.row) else {
        return String::new();
    };
    let mut out = String::new();
    for (offset, row) in info.following_rows().enumerate() {
        let rendered_row = range.start.row + offset as u64;
        if rendered_row > end_abs {
            break;
        }
        let cs = if rendered_row == range.start.row {
            range.start.col as usize
        } else if row.output_start && !info.rows[info.local + offset - 1].wrapped {
            let output_col = row
                .output_start_col
                .unwrap_or_else(|| first_content_col(row));
            let prefix = output_col.min(row.len()) as usize;
            if row_has_only_padding_before(row, prefix) {
                prefix
            } else {
                0
            }
        } else {
            0
        };
        let ce = if rendered_row == range.end.row {
            range.end.col as usize
        } else {
            row.cells.len()
        }
        .min(row.cells.len());
        if cs >= ce {
            if rendered_row < end_abs && !row.wrapped {
                out.push('\n');
            }
            continue;
        }
        append_prompt_row_text(row, &mut out, cs, ce);
        if rendered_row < end_abs && !row.wrapped {
            out.push('\n');
        }
    }
    out
}

/// Extract the command text associated with a prompt row.
pub fn command_text_at(
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) -> Option<String> {
    let meta = command_metas.get(&prompt_abs);
    let text = extract_range_text(screen, command_text_range(prompt_abs, meta, screen)?);
    if text.is_empty() { None } else { Some(text) }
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
    if let Some(text) = rendered_command_text(prompt, command_metas, screen) {
        return Some(text);
    }
    if let Some(prompt_abs) = prompt.active_abs_row
        && has_valid_command_start(command_metas.get(&prompt_abs), screen)
        && let Some(text) = command_text_at(prompt_abs, command_metas, screen)
    {
        return Some(text);
    }
    None
}

fn has_valid_command_start(
    meta: Option<&CommandMeta>,
    screen: &Screen,
) -> bool {
    meta.is_some_and(|meta| {
        meta.command_col.is_some_and(|col| {
            col > 0
                || meta
                    .command_row
                    .and_then(|row| selection::absolute_row_to_local(screen, row))
                    .and_then(|local| screen.grid.rows.get(local))
                    .is_some_and(|row| !row.prompt_start || row.content_len() == 0)
        })
    })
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
pub fn untrusted_command_line_at(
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
pub fn output_text_at(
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
pub fn command_and_output_text_at(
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
    if let Some(text) = rendered_command_and_output_text(prompt, command_metas, screen) {
        return Some(text);
    }
    if let Some(prompt_abs) = prompt.active_abs_row
        && let Some(text) = command_and_output_text_at(prompt_abs, command_metas, screen)
    {
        return Some(text);
    }
    None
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
pub fn command_duration_at(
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
) -> Option<Duration> {
    command_duration_at(prompt.active_abs_row?, command_metas)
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
    let command = command_block_command_for_prompt(prompt, command_metas, screen);
    let output = output_text_for_prompt(prompt, command_metas, screen);
    let command_and_output = command_and_output_text_for_prompt(prompt, command_metas, screen);
    let archived = prompt.active_abs_row.is_none();
    let duration = info
        .archived_duration
        .or_else(|| command_duration_for_prompt(prompt, command_metas));
    let exit_status = info.row.exit_status;
    let state = command_block_state(meta, exit_status, archived);

    CommandBlockView {
        prompt,
        command,
        output,
        command_and_output,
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
    if !rendered_row_matches_prompt(screen, prompt) {
        return None;
    }
    if let Some(text) = command_text_for_prompt(prompt, command_metas, screen) {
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
pub fn command_block_for_prompt(
    document: &CommandBlockDocument,
    prompt: PromptRef,
) -> Option<&CommandBlockView> {
    document.blocks.iter().find(|block| block.prompt == prompt)
}

/// Find the command block for the nearest prompt at or above a viewport row.
pub fn command_block_for_screen_row<'a>(
    document: &'a CommandBlockDocument,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
) -> Option<&'a CommandBlockView> {
    let prompt = find_prompt_ref_for_screen_row(screen, viewport, screen_row)?;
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
        .filter(move |(_, row)| row.prompt_start && keep(row.exit_status))
        .map(move |(local, _)| base + local as u64)
}

/// Build a read-only derived command block view for the nearest prompt at or
/// above a viewport row.
pub fn command_block_view_for_screen_row(
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    command_metas: &HashMap<u64, CommandMeta>,
) -> Option<CommandBlockView> {
    let prompt = find_prompt_ref_for_screen_row(screen, viewport, screen_row)?;
    Some(command_block_view_for_prompt(prompt, command_metas, screen))
}

/// Replace the current selection with the command text at a prompt row.
pub fn select_command_at(
    selection: &mut Option<Selection>,
    prompt_abs: u64,
    command_metas: &HashMap<u64, CommandMeta>,
    screen: &Screen,
) {
    let meta = command_metas.get(&prompt_abs);
    let Some(range) = command_text_range(prompt_abs, meta, screen) else {
        return;
    };
    let text = extract_range_text(screen, range);
    if text.trim().is_empty() {
        return;
    }
    let anchor = SelectionPoint {
        row: range.start.row,
        col: range.start.col,
    };
    let Some(head) = selection_head_for_range(screen, range) else {
        return;
    };
    let head = SelectionPoint {
        row: head.row,
        col: head.col,
    };
    *selection = Some(Selection {
        anchor,
        head,
        mode: SelectionMode::Exact,
        rendered: false,
        origin: anchor,
    });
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
    if text.trim().is_empty() {
        return false;
    }
    let anchor = SelectionPoint {
        row: range.start.row,
        col: range.start.col,
    };
    let Some(head) = selection_head_for_rendered_range(screen, range) else {
        return false;
    };
    *selection = Some(Selection {
        anchor,
        head,
        mode: SelectionMode::Exact,
        rendered: true,
        origin: anchor,
    });
    true
}

fn selection_head_for_range(
    screen: &Screen,
    range: TextRange,
) -> Option<TextPoint> {
    let end_abs = last_row_in_range(range)?;
    if range.end.col > 0 && range.end.row == end_abs {
        let col = selection::absolute_row_to_local(screen, end_abs)
            .map(|local| range.end.col.min(screen.grid.rows[local].len()))
            .unwrap_or(range.end.col);
        if col == 0 {
            return None;
        }
        return Some(TextPoint {
            row: end_abs,
            col: col - 1,
        });
    }
    let end_col = selection::absolute_row_to_local(screen, end_abs)
        .map(|local| screen.grid.rows[local].printed_len().saturating_sub(1) as u32)
        .unwrap_or(0);
    Some(TextPoint {
        row: end_abs,
        col: end_col,
    })
}

fn selection_head_for_rendered_range(
    screen: &Screen,
    range: TextRange,
) -> Option<SelectionPoint> {
    let end_abs = last_row_in_range(range)?;
    if range.end.col > 0 && range.end.row == end_abs {
        let col = rendered_row_info(screen, end_abs)
            .map(|info| range.end.col.min(info.row.len()))
            .unwrap_or(range.end.col);
        if col == 0 {
            return None;
        }
        return Some(SelectionPoint {
            row: end_abs,
            col: col - 1,
        });
    }
    let end_col = rendered_row_info(screen, end_abs)
        .map(|info| info.row.printed_len().saturating_sub(1) as u32)
        .unwrap_or(0);
    Some(SelectionPoint {
        row: end_abs,
        col: end_col,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::CommandBlockState;
    use super::CommandTextSource;
    use super::PromptRef;
    use super::command_and_output_text_at;
    use super::command_and_output_text_for_prompt;
    use super::command_block_document;
    use super::command_block_for_prompt;
    use super::command_block_for_screen_row;
    use super::command_block_view_for_prompt;
    use super::command_block_view_for_screen_row;
    use super::command_text_at;
    use super::command_text_for_prompt;
    use super::find_prompt_for_screen_row;
    use super::find_prompt_ref_for_screen_row;
    use super::next_command_block_after;
    use super::output_text_at;
    use super::output_text_for_prompt;
    use super::previous_command_block_matching;
    use super::select_command_at;
    use super::select_command_for_prompt;
    use crate::screen;
    use crate::selection;
    use crate::test_support::TestTerm;
    use crate::test_support::emit_prompt;
    use crate::view;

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
            &term.metadata.command_metas,
            &term.active,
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
            &term.metadata.command_metas,
            &term.active,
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
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);
        let view = command_block_view_for_screen_row(
            &term.active,
            &term.inner.viewport,
            1,
            &term.metadata.command_metas,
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
    fn stale_live_prompt_ref_does_not_use_archived_status_or_new_metadata() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out");
        let stale =
            command_block_document(&term.active, &term.metadata.command_metas).blocks[0].prompt;
        term.process(b"\r\n\x1b]133;D;9\x07\x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07");
        let document = command_block_document(&term.active, &term.metadata.command_metas);
        assert_eq!(document.blocks[0].exit_status, Some(9));
        assert_eq!(document.blocks[1].state, CommandBlockState::Running);
        assert_eq!(
            document.blocks[1].prompt.active_abs_row,
            stale.active_abs_row
        );

        let view = command_block_view_for_prompt(stale, &term.metadata.command_metas, &term.active);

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
            command_block_document(&term.active, &term.metadata.command_metas).blocks[0].state,
            CommandBlockState::Running
        );

        term.process(b"\r\n\x1b]133;A\x07$ ");

        let document = command_block_document(&term.active, &term.metadata.command_metas);
        let archived = &document.blocks[0];
        assert_eq!(archived.prompt.active_abs_row, None);
        assert_eq!(archived.output.as_deref(), Some("out"));
        assert_eq!(archived.exit_status, None);
        assert_eq!(archived.duration, None);
        assert_eq!(archived.state, CommandBlockState::Finished);
        assert_eq!(document.blocks[1].state, CommandBlockState::Editing);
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
    fn command_block_document_lists_completed_and_active_blocks() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\n\x1b]133;C\x07out\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07two");

        let document = command_block_document(&term.active, &term.metadata.command_metas);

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

        let document = command_block_document(&term.active, &term.metadata.command_metas);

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
            command_block_document(&term.active, &term.metadata.command_metas).blocks[0]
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
        let document = command_block_document(&term.active, &term.metadata.command_metas);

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
            super::command_duration_for_prompt(prompt, &term.metadata.command_metas),
            Some(duration)
        );

        term.process(b"\r\n\x1b]133;A\x07$ ");
        assert!(!term.metadata.command_metas.contains_key(&new_prompt));
        assert_eq!(
            term.active.archive.blocks().last().unwrap().duration,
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
    fn command_block_document_tracks_command_start_that_reflows_to_continuation_row() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07prompt: \x1b]133;B\x07abcdef");

        term.resize(7, 6);
        let document = command_block_document(&term.active, &term.metadata.command_metas);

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
        let document = command_block_document(&term.active, &term.metadata.command_metas);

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
    fn command_block_queries_find_blocks_by_prompt_screen_row_and_position() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07one\n\x1b]133;C\x07out\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07two");
        term.active.offset = screen::rendered_scrollback_len(&term.active, &term.inner.viewport);

        let document = command_block_document(&term.active, &term.metadata.command_metas);
        let first = &document.blocks[0];
        let second = &document.blocks[1];

        assert_eq!(
            command_block_for_prompt(&document, first.prompt).map(|block| block.prompt),
            Some(first.prompt)
        );
        assert_eq!(
            command_block_for_screen_row(&document, &term.active, &term.inner.viewport, 0)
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
