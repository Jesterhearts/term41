use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;

use icu_properties::props::BinaryProperty;
use icu_properties::props::ExtendedPictographic;
pub(crate) use osc41::is_metadata_character;
use unicode_segmentation::UnicodeSegmentation;
use utils41::Instant;

use crate::ColorPalette;
use crate::Screen;
use crate::StatusDisplayKind;
use crate::Viewport;
use crate::screen;
use crate::screen::grid::Grid;
use crate::screen::grid::ReflowPosition;

/// Strip controls, format characters and Unicode line and paragraph separators
/// from a label, or replace each with the supplied marker. Preserve emoji
/// joiners within a grapheme and the three standard subdivision flag sequences.
pub fn single_line_display_text(
    text: &str,
    replacement: Option<char>,
) -> String {
    let mut output = String::with_capacity(text.len());
    for grapheme in text.graphemes(true) {
        if is_subdivision_flag(grapheme) {
            output.push_str(grapheme);
            continue;
        }
        let mut chars = grapheme.chars().peekable();
        while let Some(ch) = chars.next() {
            // Unicode rule GB11 keeps the following pictograph in this same
            // grapheme only when the joiner connects two pictographs.
            let emoji_joiner = ch == '\u{200d}'
                && chars
                    .peek()
                    .copied()
                    .is_some_and(ExtendedPictographic::for_char);
            if emoji_joiner || is_metadata_character(ch) {
                output.push(ch);
            } else if let Some(marker) = replacement {
                output.push(marker);
            }
        }
    }
    output
}

fn is_subdivision_flag(grapheme: &str) -> bool {
    // Only accept complete England, Scotland and Wales flags. Other tag
    // characters could carry arbitrary invisible text.
    matches!(
        grapheme,
        "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}"
            | "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}"
            | "\u{1f3f4}\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}"
    )
}

#[test]
fn labels_keep_emoji_but_filter_unrelated_joiners_and_tags() {
    let emoji = "👩🏽\u{200d}💻 👩\u{200d}❤\u{fe0f}\u{200d}👩 🇯🇵 1\u{fe0f}\u{20e3}";
    let flag = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
    for text in [emoji, flag] {
        assert_eq!(single_line_display_text(text, Some('?')), text);
    }
    assert_eq!(
        single_line_display_text("a\u{200d}💻\u{200d}b\u{e0067}👩\u{200d}", Some('?')),
        "a?💻?b?👩?"
    );
}

/// Current OSC 133 shell-integration phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellIntegrationPhase {
    /// No active shell-integration phase is known.
    #[default]
    None,
    /// Prompt text is being printed after `OSC 133;A`.
    Prompt,
    /// User command editing is active after `OSC 133;B`.
    Command,
    /// Command output is active after `OSC 133;C`.
    Output,
    /// The previous command has finished after `OSC 133;D`.
    Finished,
}

/// Per-prompt metadata recorded from OSC 133 / OSC 633 shell-integration
/// sequences. Keyed by the absolute row of the prompt (`A` mark) in
/// [`TerminalMetadata::command_metas`]. Enables command selection, rerun, text
/// extraction, and duration display in the gutter popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandMeta {
    pub(crate) observed_command: Option<ObservedCommand>,
    pub(crate) command_cells_overwritten: bool,
    /// Column where the user's command text begins (from OSC 133 `B`).
    /// `None` when the shell doesn't emit `B`.
    pub command_col: Option<u32>,
    /// Absolute row where OSC 133 `B` fired. Usually the same as the
    /// prompt row, but multi-line prompts can differ.
    pub command_row: Option<u64>,
    /// Absolute row where OSC 133 `C` fired (command output starts).
    pub output_row: Option<u64>,
    /// Column where command output begins (from OSC 133 `C`).
    /// `None` when the shell doesn't emit `C`.
    pub output_col: Option<u32>,
    /// When execution started (timestamped at `C`).
    pub started_at: Option<Instant>,
    /// When the command finished (timestamped at `D`).
    pub finished_at: Option<Instant>,
    /// Absolute row where OSC 133 `D` fired (command output ends).
    pub finished_row: Option<u64>,
    /// Column where OSC 133 `D` fired (command output ends).
    pub finished_col: Option<u32>,
    /// Command line reported by OSC 633 `E`. This is host-provided metadata,
    /// not terminal-observed text. Screen-extracted command text remains the
    /// preferred source; UI code may only display this as an annotation or
    /// use it as a lower-trust fallback when no observed command text exists.
    pub untrusted_command_line: Option<String>,
}

impl CommandMeta {
    pub(crate) fn new() -> Self {
        Self {
            observed_command: None,
            command_cells_overwritten: false,
            command_col: None,
            command_row: None,
            output_row: None,
            output_col: None,
            started_at: None,
            finished_at: None,
            finished_row: None,
            finished_col: None,
            untrusted_command_line: None,
        }
    }
}

pub(crate) use crate::screen::ObservedCommand;

/// Per-prompt metadata indexed by absolute row in the primary grid.
#[derive(Debug, Default)]
pub struct CommandMetas {
    entries: HashMap<u64, CommandMeta>,
    // No key precedes this row. Zero is valid even after an arbitrary edit.
    retained_from: u64,
}

impl std::ops::Deref for CommandMetas {
    type Target = HashMap<u64, CommandMeta>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for CommandMetas {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.retained_from = 0;
        &mut self.entries
    }
}

impl CommandMetas {
    /// Editing a command cannot change the row used to find it.
    pub fn get_mut(
        &mut self,
        row: &u64,
    ) -> Option<&mut CommandMeta> {
        self.entries.get_mut(row)
    }

    /// A prompt can reuse an earlier row after a grid reset.
    pub fn insert(
        &mut self,
        row: u64,
        meta: CommandMeta,
    ) -> Option<CommandMeta> {
        self.retained_from = self.retained_from.min(row);
        self.entries.insert(row, meta)
    }

    /// Start a new command block with its own absolute row numbering.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.retained_from = 0;
    }

    pub(crate) fn retire_before(
        &mut self,
        first: u64,
    ) {
        if first <= self.retained_from {
            return;
        }
        // Small evictions are common when output fills the scrollback.
        if first - self.retained_from < self.entries.len() as u64 {
            for row in self.retained_from..first {
                self.entries.remove(&row);
            }
        } else {
            self.entries.retain(|&row, _| row >= first);
        }
        self.retained_from = first;
    }
}

/// OSC 0/1/2 and the second parameter of CSI 22/23 t use the same targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TitleTarget {
    Both,
    Icon,
    Window,
}

impl TitleTarget {
    pub(crate) fn parse(value: u16) -> Option<Self> {
        match value {
            0 => Some(Self::Both),
            1 => Some(Self::Icon),
            2 => Some(Self::Window),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) enum RightPrompt {
    #[default]
    None,
    Drawing {
        row: u64,
        col: u32,
    },
    Drawn {
        row: u64,
        cols: Range<u32>,
    },
}

impl RightPrompt {
    pub(crate) fn bounds(&self) -> Option<(u64, &Range<u32>)> {
        match self {
            Self::Drawn { row, cols } => Some((*row, cols)),
            Self::None | Self::Drawing { .. } => None,
        }
    }
}

/// Shell/app metadata derived from OSC and window-title sequences.
#[derive(Debug)]
pub struct TerminalMetadata {
    pub(crate) instance_id: u64,
    /// Last directory reported by the shell via OSC 7, OSC 633, or OSC 1337.
    /// This is untrusted metadata.
    pub current_directory: Option<Arc<Path>>,
    pub(crate) current_directory_is_local_uri: bool,
    pub(crate) directory_revision: u64,
    /// Untrusted session variables reported via OSC 1337 `SetUserVar`.
    pub user_vars: HashMap<String, String>,
    /// Title last reported by the foreground app via OSC 0 / OSC 2.
    pub current_title: Option<String>,
    /// Icon name reported via OSC 0 or OSC 1.
    pub icon_title: Option<String>,
    pub(crate) icon_title_stack: Vec<Option<String>>,
    /// Window title stack for CSI 22/23 t.
    pub title_stack: Vec<Option<String>>,
    /// Absolute row index of the most recent OSC 133 `A` (prompt-start) mark.
    pub current_prompt_row: Option<u64>,
    /// Per-prompt metadata (command column, output row, timing) keyed by the
    /// absolute row of the prompt's `A` mark.
    pub command_metas: CommandMetas,
    /// Authenticated right-prompt markers use the same absolute row IDs.
    pub(crate) right_prompt: RightPrompt,
    /// Most recent OSC 133 / OSC 633 phase. Used only as a compatibility hint;
    /// terminal semantics still come from explicit VT input.
    pub shell_integration_phase: ShellIntegrationPhase,
    pub(crate) shell_revision: u64,
}

impl Default for TerminalMetadata {
    fn default() -> Self {
        static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(0);
        Self {
            instance_id: NEXT_INSTANCE.fetch_add(1, Relaxed),
            current_directory: None,
            current_directory_is_local_uri: false,
            directory_revision: 0,
            user_vars: HashMap::new(),
            current_title: None,
            icon_title: None,
            icon_title_stack: Vec::new(),
            title_stack: Vec::new(),
            current_prompt_row: None,
            command_metas: CommandMetas::default(),
            right_prompt: RightPrompt::None,
            shell_integration_phase: ShellIntegrationPhase::None,
            shell_revision: 0,
        }
    }
}

#[test]
fn retiring_commands_handles_evictions_and_reused_row_numbers() {
    let mut commands = CommandMetas::default();
    for row in [0, 3, 5, 8] {
        commands.insert(row, CommandMeta::new());
    }
    for first in [1, 1, 5, 5] {
        commands.retire_before(first);
        assert!(commands.keys().all(|&row| row >= first));
        assert!(commands.contains_key(&5));
    }
    commands.insert(2, CommandMeta::new());
    assert_eq!(commands.retained_from, 2);
    commands.retire_before(5);
    assert_eq!(commands.len(), 2);
    commands.insert(1, CommandMeta::new());
    commands.retire_before(1);
    assert!(commands.contains_key(&1));
    commands.retire_before(2);
    assert!(!commands.contains_key(&1));
    commands.clear();
    assert_eq!(commands.retained_from, 0);
    assert!(commands.is_empty());
}

#[test]
fn shell_markers_preserve_the_eviction_boundary_until_the_grid_restarts() {
    let mut term = crate::test_support::TestTerm::new(20, 3, 1, 16, 8);
    term.process(b"\r\n\r\n\r\n\r\n\x1b]133;A\x07$ \x1b]133;B\x07\r");
    let first = term.pane.active.grid.total_popped as u64;
    assert!(first > 0);
    let prompt = term.pane.metadata.current_prompt_row.unwrap();
    // Dispatch before settlement so a redundant rescan cannot hide a reset.
    for marker in [
        b"133;A".as_slice(),
        b"133;B",
        b"633;E;echo",
        b"133;C",
        b"133;D;0",
    ] {
        use crate::osc::shell_integration::advance;
        use crate::osc::shell_integration::apply_transition;
        use crate::osc::shell_integration::parse_shell_marker;
        let marker = parse_shell_marker(marker).unwrap();
        let (pane, views) = term.inner.split_mut();
        let transition = advance(pane, &marker);
        apply_transition(pane, views, marker, transition, &mut term.effects);
        assert_eq!(term.pane.metadata.command_metas.retained_from, first);
    }
    let meta = &term.pane.metadata.command_metas[&prompt];
    assert_eq!(meta.untrusted_command_line.as_deref(), Some("echo"));
    assert!(meta.started_at.is_some() && meta.finished_at.is_some());

    // The next prompt needs live output to archive before it resets the grid.
    term.process(b"\r\n\r\n\r\n\r\noutput");
    assert!(!term.pane.metadata.command_metas.contains_key(&prompt));
    term.process(b"\x1b]133;A\x07");
    assert_eq!(term.pane.metadata.current_prompt_row, Some(0));
    assert!(term.pane.metadata.command_metas.contains_key(&0));
    assert_eq!(term.pane.metadata.command_metas.retained_from, 0);
}

struct CommandMetaPositions {
    original_prompt: u64,
    prompt: usize,
    command: Option<usize>,
    output: Option<usize>,
    finished: Option<usize>,
}

fn track_command_meta_positions(
    metadata: &TerminalMetadata,
    grid: &Grid,
    positions: &mut Vec<ReflowPosition>,
) -> Vec<CommandMetaPositions> {
    let mut track = |row: u64, col: u32| {
        let row = usize::try_from(row).ok()?.checked_sub(grid.total_popped)?;
        grid.rows.get(row)?;
        let index = positions.len();
        positions.push(ReflowPosition {
            row,
            col: col as usize,
        });
        Some(index)
    };
    metadata
        .command_metas
        .iter()
        .filter_map(|(&original_prompt, meta)| {
            let local = usize::try_from(original_prompt)
                .ok()?
                .checked_sub(grid.total_popped)?;
            let line = grid.rows.get(local)?;
            // Completed blocks have their own metadata and can have used
            // the same absolute rows before the live grid restarted.
            if !line.marks.prompt_start && metadata.current_prompt_row != Some(original_prompt) {
                return None;
            }
            Some(CommandMetaPositions {
                original_prompt,
                prompt: track(original_prompt, 0)?,
                command: meta
                    .command_row
                    .and_then(|row| track(row, meta.command_col.unwrap_or(0))),
                output: meta
                    .output_row
                    .and_then(|row| track(row, meta.output_col.unwrap_or(0))),
                finished: meta
                    .finished_row
                    .and_then(|row| track(row, meta.finished_col.unwrap_or(0))),
            })
        })
        .collect()
}

fn restore_command_meta_positions(
    metadata: &mut TerminalMetadata,
    mut tracked: Vec<CommandMetaPositions>,
    positions: &[ReflowPosition],
    grid: &Grid,
    popped_before: usize,
) {
    let resolve = |index: usize| {
        let position = positions[index];
        let absolute = position.row + popped_before;
        let row = grid.rows.get(absolute.checked_sub(grid.total_popped)?)?;
        Some((absolute as u64, (position.col as u32).min(row.len())))
    };
    let current = metadata.current_prompt_row.take();
    let mut original = std::mem::take(&mut metadata.command_metas);
    // If two prompts merge onto one row, prefer the current prompt, then the
    // later one.
    tracked.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.original_prompt));
    for tracked in tracked {
        let Some((prompt, _)) = resolve(tracked.prompt) else {
            continue;
        };
        let mut meta = original
            .remove(&tracked.original_prompt)
            .expect("tracked command metadata");
        (meta.command_row, meta.command_col) = tracked.command.and_then(resolve).unzip();
        (meta.output_row, meta.output_col) = tracked.output.and_then(resolve).unzip();
        (meta.finished_row, meta.finished_col) = tracked.finished.and_then(resolve).unzip();
        if current == Some(tracked.original_prompt) {
            metadata.current_prompt_row = Some(prompt);
            metadata.command_metas.insert(prompt, meta);
        } else {
            metadata.command_metas.entry(prompt).or_insert(meta);
        }
    }
}

/// Resize both buffers to the host window, including their status lines.
pub(crate) fn resize_buffers(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    cols: u32,
    rows: u32,
    metadata: &mut TerminalMetadata,
    views: &mut [crate::ClientView],
) {
    let old_cols = viewport.cols;
    let old_total_rows = screen::total_rows(active, viewport);
    let (old_active_rows, new_active_rows) = screen::fit_resize_rows(active, old_total_rows, rows);
    let (old_stash_rows, new_stash_rows) = screen::fit_resize_rows(stash, old_total_rows, rows);

    if active.is_alternate {
        resize_screen(
            active,
            old_cols,
            old_active_rows,
            cols,
            new_active_rows,
            None,
            &mut [],
        );
        resize_screen(
            stash,
            old_cols,
            old_stash_rows,
            cols,
            new_stash_rows,
            Some(metadata),
            views,
        );
    } else {
        resize_screen(
            active,
            old_cols,
            old_active_rows,
            cols,
            new_active_rows,
            Some(metadata),
            views,
        );
        resize_screen(
            stash,
            old_cols,
            old_stash_rows,
            cols,
            new_stash_rows,
            None,
            &mut [],
        );
    }
    viewport.cols = cols;
    viewport.rows = new_active_rows;

    // Reflowing to a narrower window turns one stored row into several, so the
    // retained blocks can land over budget even though no new output arrived.
    let stash_viewport = Viewport {
        rows: new_stash_rows,
        cols,
        top: 0,
    };
    let active_trimmed = screen::trim_scrollback_blocks(active, viewport);
    let stash_trimmed = screen::trim_scrollback_blocks(stash, &stash_viewport);
    if !active.is_alternate && active_trimmed {
        let max = screen::rendered_scrollback_len(active, viewport);
        for view in views.iter_mut() {
            if view.viewport_offset != 0 {
                view.viewport_offset = view.viewport_offset.min(max);
            }
        }
    } else if active.is_alternate && stash_trimmed {
        let max = screen::rendered_scrollback_len(stash, &stash_viewport);
        for view in views.iter_mut() {
            if view.viewport_offset != 0 {
                view.viewport_offset = view.viewport_offset.min(max);
            }
        }
    }
}

pub(crate) fn set_default_status_display(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    palette: &ColorPalette,
    default_status_display: &mut StatusDisplayKind,
    status_display: StatusDisplayKind,
    metadata: Option<&mut TerminalMetadata>,
    views: &mut [crate::ClientView],
) {
    *default_status_display = status_display;
    let total_rows = screen::total_rows(active, viewport);
    let cols = viewport.cols;
    if active.is_alternate {
        viewport.rows = apply_status_display_mode(
            active,
            total_rows,
            cols,
            status_display,
            palette,
            None,
            &mut [],
        );
        apply_status_display_mode(
            stash,
            total_rows,
            cols,
            status_display,
            palette,
            metadata,
            views,
        );
    } else {
        viewport.rows = apply_status_display_mode(
            active,
            total_rows,
            cols,
            status_display,
            palette,
            metadata,
            views,
        );
        apply_status_display_mode(
            stash,
            total_rows,
            cols,
            status_display,
            palette,
            None,
            &mut [],
        );
    }
}

pub(crate) fn apply_status_display_mode(
    screen: &mut Screen,
    total_rows: u32,
    cols: u32,
    status_display: StatusDisplayKind,
    palette: &ColorPalette,
    metadata: Option<&mut TerminalMetadata>,
    views: &mut [crate::ClientView],
) -> u32 {
    let old_rows = total_rows.saturating_sub(screen::status_line_rows(screen));
    let new_rows = screen::set_status_display(
        screen,
        total_rows,
        cols,
        status_display,
        palette.status_line_fg(),
        palette.status_line_bg(),
    );
    if new_rows != old_rows {
        resize_screen(screen, cols, old_rows, cols, new_rows, metadata, views);
    }
    new_rows
}

pub(crate) fn resize_screen(
    screen: &mut Screen,
    old_cols: u32,
    old_rows: u32,
    new_cols: u32,
    new_rows: u32,
    metadata: Option<&mut TerminalMetadata>,
    views: &mut [crate::ClientView],
) {
    let track_erased_sized =
        old_cols == new_cols && new_rows < old_rows && screen.grid.edits.track_mutated_rows;
    let popped_before = screen.grid.total_popped;
    let scrolling = !screen::page_memory_active(screen);
    let mut positions = Vec::new();
    let tracked = if old_cols != new_cols && scrolling {
        metadata
            .as_deref()
            .map(|meta| track_command_meta_positions(meta, &screen.grid, &mut positions))
    } else {
        None
    };
    if tracked.is_some() {
        // The old span uses pre-reflow coordinates. Rebuild it after the
        // metadata has been mapped to the new rows.
        screen.grid.edits.command_cells = None;
    }
    let page_map = match &mut *views {
        [] => screen::resize_screen(
            screen,
            old_cols,
            old_rows,
            new_cols,
            new_rows,
            &mut positions,
            &mut [],
            track_erased_sized,
        ),
        [single] => {
            let mut target = screen::ResizeScrollTarget {
                offset: single.viewport_offset,
                saved_reading: single.saved_primary_reading,
            };
            let page_map = screen::resize_screen(
                screen,
                old_cols,
                old_rows,
                new_cols,
                new_rows,
                &mut positions,
                std::slice::from_mut(&mut target),
                track_erased_sized,
            );
            single.viewport_offset = target.offset;
            page_map
        }
        many => {
            let mut targets: Vec<screen::ResizeScrollTarget> = many
                .iter()
                .map(|view| screen::ResizeScrollTarget {
                    offset: view.viewport_offset,
                    saved_reading: view.saved_primary_reading,
                })
                .collect();
            let page_map = screen::resize_screen(
                screen,
                old_cols,
                old_rows,
                new_cols,
                new_rows,
                &mut positions,
                &mut targets,
                track_erased_sized,
            );
            for (view, target) in many.iter_mut().zip(targets) {
                view.viewport_offset = target.offset;
            }
            page_map
        }
    };
    if !screen.is_alternate {
        let new_vp = Viewport {
            rows: new_rows,
            cols: new_cols,
            top: 0,
        };
        for view in views.iter_mut() {
            if view.saved_primary_reading.is_some() {
                view.saved_primary_reading = (view.viewport_offset != 0)
                    .then(|| screen::reading_position(screen, &new_vp, view.viewport_offset))
                    .flatten();
            }
        }
    }
    if let Some(metadata) = metadata {
        if let Some(tracked) = tracked {
            restore_command_meta_positions(
                metadata,
                tracked,
                &positions,
                &screen.grid,
                popped_before,
            );
            crate::prompt::refresh_command_cell_watch(screen, metadata);
        } else if let Some(map) = page_map {
            remap_page_metadata(screen, metadata, map);
        } else if scrolling {
            metadata
                .command_metas
                .retire_before(screen.grid.total_popped as u64);
        }
    }
}

pub(crate) fn resize_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
    lines_per_page: u32,
    metadata: Option<&mut TerminalMetadata>,
) {
    let map = screen::resize_page_memory(screen, viewport, lines_per_page);
    if let (Some(metadata), Some(map)) = (metadata, map) {
        remap_page_metadata(screen, metadata, map);
    }
}

fn remap_page_metadata(
    screen: &mut Screen,
    metadata: &mut TerminalMetadata,
    map: screen::PageRowMap,
) {
    let popped = screen.grid.total_popped as u64;
    let map_row = |absolute: u64| {
        let Some(local) = absolute.checked_sub(popped) else {
            return Some(absolute);
        };
        map.map(usize::try_from(local).ok()?)
            .map(|row| popped + row as u64)
    };
    crate::prompt::remap_command_metadata(metadata, map_row);
    match &mut metadata.right_prompt {
        RightPrompt::None => {}
        RightPrompt::Drawing { row, .. } | RightPrompt::Drawn { row, .. } => {
            if let Some(mapped) = map_row(*row) {
                *row = mapped;
            } else {
                metadata.right_prompt = RightPrompt::None;
            }
        }
    }
    crate::prompt::refresh_command_cell_watch(screen, metadata);
}
