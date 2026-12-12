pub(crate) mod grid;
pub(crate) mod hyperlink;
pub(crate) mod palette_sync;
pub(crate) mod row;

use std::collections::BTreeMap;
use std::collections::VecDeque;

use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;

use crate::ColorPalette;
use crate::charset::CharsetState;
use crate::charset::UserPreferredSupplementalSet;
use crate::color::ColorSource;
use crate::image::PlacedImage;
use crate::image::clear_in_range;
use crate::image::restore_image_positions;
use crate::image::track_image_positions;
use crate::metadata::TerminalMetadata;
use crate::metadata::restore_command_meta_positions;
use crate::metadata::track_command_meta_positions;
use crate::mode;
use crate::screen::grid::AttrChangeExtent;
use crate::screen::grid::Cursor;
use crate::screen::grid::Grid;
use crate::screen::grid::Viewport;
use crate::screen::hyperlink::HyperlinkId;
use crate::screen::row::CellSpace;
use crate::screen::row::LineAttr;
use crate::screen::row::Row;

pub(super) const MIN_MAIN_ROWS: u32 = 1;

#[derive(Debug)]
pub struct CommandBlock {
    pub grid: Grid,
    pub images: BTreeMap<u64, PlacedImage>,
    pub duration: Option<std::time::Duration>,
    pub(crate) prompt_markers: Vec<(usize, Option<i32>)>,
}

/// Snapshot of cursor position and active colors, used by DECSC/DECRC
/// (ESC 7 / ESC 8) and the `?1048`/`?1049` private modes.
#[derive(Debug, Clone, Copy)]
pub struct SavedCursor {
    pub cursor: Cursor,
    pub fg: Srgb<u8>,
    pub(crate) fg_index: ColorSource,
    pub bg: Srgb<u8>,
    pub(crate) bg_index: ColorSource,
    pub attrs: CellAttrs,
    pub underline_color: Option<Srgb<u8>>,
    pub(crate) underline_index: ColorSource,
    pub origin_mode: bool,
    pub autowrap: bool,
    pub charset: CharsetState,
}

#[derive(Debug, Clone)]
pub struct PageMemory {
    /// Total number of lines in each logical page.
    pub lines_per_page: u32,
    /// Local row index of each page's first row inside `grid.rows`.
    pub page_starts: Vec<usize>,
    /// Currently displayed page.
    pub active_page: u32,
    /// Top visible line within the active page.
    pub display_top: u32,
}

impl PageMemory {
    pub fn page_count(&self) -> u32 {
        self.page_starts.len() as u32
    }

    pub fn active_page_start(&self) -> usize {
        self.page_starts
            .get(self.active_page as usize)
            .or_else(|| self.page_starts.last())
            .copied()
            .unwrap_or_default()
    }
}

/// Which display surface receives host output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDisplay {
    /// Main terminal screen.
    Main,
    /// Host-writable status line.
    Status,
}

/// Status-line display mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusDisplayKind {
    /// No status line is visible.
    None,
    /// Emulator-owned indicator line.
    Indicator,
    /// Host-writable status line.
    HostWritable,
}

#[derive(Clone, Debug)]
pub(crate) struct PrintedCell {
    pub(crate) text: SmolStr,
    pub(crate) width: usize,
}

#[derive(Debug)]
pub struct StatusLine {
    pub row: Row,
    pub cursor: Cursor,
    pub(crate) saved_cursor: Option<Cursor>,
    pub fg: Srgb<u8>,
    pub(crate) fg_index: ColorSource,
    pub bg: Srgb<u8>,
    pub(crate) bg_index: ColorSource,
    pub attrs: CellAttrs,
    pub underline_color: Option<Srgb<u8>>,
    pub(crate) underline_index: ColorSource,
    pub current_hyperlink: Option<HyperlinkId>,
    pub(crate) last_char: Option<PrintedCell>,
}

impl StatusLine {
    fn new(
        cols: u32,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) -> Self {
        Self {
            row: Row::new(cols, fg, bg),
            cursor: Cursor::default(),
            saved_cursor: None,
            fg,
            fg_index: ColorSource::Default,
            bg,
            bg_index: ColorSource::Default,
            attrs: CellAttrs::default(),
            underline_color: None,
            underline_index: ColorSource::Direct,
            current_hyperlink: None,
            last_char: None,
        }
    }
}

/// State for a single screen buffer (primary or alt). The terminal holds
/// two of these - an `active` and a `stash` - and swaps between them with
/// a single [`std::mem::swap`] on the alt-screen mode transitions.
#[derive(Debug)]
pub struct Screen {
    /// Backing rows, including visible rows and scrollback.
    pub(crate) grid: Grid,
    /// Completed primary-screen command blocks. The writable active block is
    /// `grid`; alternate screens keep this empty and behave as a single block.
    pub(crate) scrollback_blocks: Vec<CommandBlock>,
    pub(crate) completed_block_rows: usize,
    pub(crate) archived_kitty_anchors:
        parking_lot::Mutex<Option<crate::lifecycle_ops::ArchivedKittyAnchors>>,
    pub(crate) kitty_placements: image41::kitty::KittyPlacementLookup,
    pub(crate) is_alternate: bool,
    /// Rendered-document row number of the first row of the first retained
    /// command block.
    ///
    /// Rendered rows are stable identities that selections and search spans
    /// hold onto, so evicting an old block must not renumber the blocks behind
    /// it. Each eviction advances this base by the rows the block occupied,
    /// leaving every surviving row's number untouched.
    pub(crate) rendered_row_base: u64,
    /// Whether `grid` is an explicit shell-integration command block.
    pub(crate) active_command_block_started: bool,
    /// Cursor position within the active visible display.
    pub(crate) cursor: Cursor,
    /// Current foreground color for new cell writes.
    pub(crate) fg: Srgb<u8>,
    pub(crate) fg_index: ColorSource,
    /// Current background color for new cell writes.
    pub(crate) bg: Srgb<u8>,
    pub(crate) bg_index: ColorSource,
    /// Current text attributes (bold/italic/strikethrough) applied to new cell
    /// writes. Managed via SGR - updated by `apply_sgr`, snapshotted into
    /// `SavedCursor` on DECSC.
    pub(crate) attrs: CellAttrs,
    /// Current underline color override. `None` = use foreground color.
    pub(crate) underline_color: Option<Srgb<u8>>,
    pub(crate) underline_index: ColorSource,
    /// Top row of the scroll region (0-indexed, inclusive).
    pub(crate) scroll_top: u32,
    /// Bottom row of the scroll region (0-indexed, inclusive).
    pub(crate) scroll_bottom: u32,
    /// Left column of the horizontal margin region (0-indexed, inclusive).
    /// Only active when DECLRMM (mode 69) is set.
    pub(crate) left_margin: u32,
    /// Right column of the horizontal margin region (0-indexed, inclusive).
    /// Only active when DECLRMM (mode 69) is set.
    pub(crate) right_margin: u32,
    /// Viewport scroll-back offset. 0 = viewing the live terminal,
    /// positive = scrolled into history. Alt screens keep this at 0 since
    /// their grid has no scrollback.
    pub(crate) offset: u32,
    /// Images placed on this screen, keyed by terminal-local image id.
    pub(crate) images: BTreeMap<u64, PlacedImage>,
    pub(crate) image_cell_size: (u32, u32),
    pub(crate) inline_image_budget: crate::image::InlineImageBudget,
    pub(crate) defer_palette_rows: bool,
    pub(crate) palette_rows_dirty: bool,
    /// Saved cursor slot for DECSC/DECRC and related private modes.
    pub(crate) saved_cursor: Option<SavedCursor>,
    /// Hyperlink id currently associated with new cell writes (set by OSC 8).
    /// Lives on the screen, not the terminal, so a link span open on the
    /// primary screen doesn't bleed into the alt screen and vice versa.
    pub(crate) current_hyperlink: Option<HyperlinkId>,
    /// DECTCEM (`?25`) cursor visibility. `true` by default (xterm's initial
    /// state); an app hides the cursor with `CSI ? 25 l` and restores it with
    /// `CSI ? 25 h`. Per-screen so an alt-screen full-screen TUI that hides
    /// the cursor doesn't leave the primary screen hidden on exit.
    pub(crate) cursor_visible: bool,
    /// Last character placed by `put_char` or `put_ascii_run`, used by REP
    /// (`CSI Ps b`) to repeat the preceding graphic character.
    pub(crate) last_char: Option<PrintedCell>,
    /// Whether the last negotiated text write can still be extended.
    pub(crate) grapheme_continuation: bool,
    /// Per-column tab stops. `tab_stops[c]` is `true` when column `c` is a
    /// tab stop. Defaults to every 8 columns (8, 16, 24, ...).
    pub(crate) tab_stops: Vec<bool>,
    /// DECOM - when set, cursor addressing (CUP, VPA) is relative to the
    /// scroll region rather than the full screen. Homes the cursor on toggle.
    pub(crate) origin_mode: bool,
    /// `true` when DECNRCM is active and NRC designations should replace
    /// their ASCII positions.
    pub(crate) nrc_mode: bool,
    /// Current user-preferred supplemental set for `<` designations and
    /// DECRQUPSS reporting.
    pub(crate) upss: UserPreferredSupplementalSet,
    /// Designated sets plus GL/GR invocation state for DEC/ISO-2022-style
    /// character-set handling.
    pub(crate) charset: CharsetState,
    /// DECAWM (`?7`) - when true (default), printing past the right margin
    /// wraps to the next line. When false, the cursor stays at the right
    /// margin and overwrites the last column.
    pub(crate) autowrap: bool,
    /// DECCKM (`?1`) - when true, unmodified arrow keys send SS3 form
    /// (ESC O A/B/C/D) instead of CSI form (ESC [ A/B/C/D). Modified
    /// arrows still use the CSI modifier form. Default is false (normal
    /// cursor keys).
    pub(crate) app_cursor_keys: bool,
    /// DECSACE - whether DECCARA/DECRARA operate on a stream of character
    /// positions or on the full rectangular area.
    pub(crate) attr_change_extent: AttrChangeExtent,
    /// DECKPAM / DECKPNM - when true (application keypad mode), the
    /// numeric keypad sends SS3 sequences instead of their normal
    /// characters. Set by ESC = (DECKPAM) or DECNKM (`?66 h`); cleared
    /// by ESC > (DECKPNM) or DECNKM (`?66 l`).
    pub(crate) app_keypad: bool,
    /// VT420 page-memory state. `None` keeps the legacy "visible rows are
    /// the live tail of the grid" behavior. When present, the visible
    /// screen is an explicit slice of rows within page memory.
    pub(crate) page_memory: Option<PageMemory>,
    /// `DECSASD` - which display surface receives host output.
    pub(crate) active_display: ActiveDisplay,
    /// `DECSSDT` - whether the status line is absent, emulator-owned, or
    /// host-writable.
    pub(crate) status_display: StatusDisplayKind,
    /// Dedicated one-row status-line storage. Present whenever
    /// `status_display != None`.
    pub(crate) status_line: Option<StatusLine>,
    /// True when the physical height shared by both screens is one row.
    status_line_hidden: bool,
}

impl Screen {
    pub(super) fn new(
        cols: u32,
        rows: u32,
        scrollback_limit: u32,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
        _status_fg: Srgb<u8>,
        _status_bg: Srgb<u8>,
    ) -> Self {
        let mut grid_rows = VecDeque::with_capacity(rows as usize);
        for _ in 0..rows {
            grid_rows.push_back(Row::new(cols, fg, bg));
        }
        Self {
            grid: Grid {
                rows: grid_rows,
                scrollback_limit,
                total_popped: 0,
                last_popped_wrapped: false,
                sized_text_changed: false,
                combined_predecessor_row: None,
                scrolled_rows: Vec::new(),
                selection_edit: None,
                default_fg: fg,
                default_fg_source: ColorSource::Default,
                default_bg: bg,
                default_bg_source: ColorSource::Default,
            },
            scrollback_blocks: Vec::new(),
            completed_block_rows: 0,
            archived_kitty_anchors: parking_lot::Mutex::new(None),
            kitty_placements: Default::default(),
            is_alternate: false,
            rendered_row_base: 0,
            active_command_block_started: false,
            cursor: Cursor::default(),
            fg,
            fg_index: ColorSource::Default,
            bg,
            bg_index: ColorSource::Default,
            attrs: CellAttrs::default(),
            underline_color: None,
            underline_index: ColorSource::Direct,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            left_margin: 0,
            right_margin: cols.saturating_sub(1),
            offset: 0,
            images: BTreeMap::new(),
            image_cell_size: (1, 1),
            inline_image_budget: crate::image::InlineImageBudget::default(),
            defer_palette_rows: false,
            palette_rows_dirty: false,
            saved_cursor: None,
            current_hyperlink: None,
            cursor_visible: true,
            last_char: None,
            grapheme_continuation: false,
            tab_stops: init_tab_stops(cols),
            origin_mode: false,
            nrc_mode: false,
            upss: UserPreferredSupplementalSet::DecSupplemental,
            charset: CharsetState::new(),
            autowrap: true,
            app_cursor_keys: false,
            attr_change_extent: AttrChangeExtent::Stream,
            app_keypad: false,
            page_memory: None,
            active_display: ActiveDisplay::Main,
            status_display: StatusDisplayKind::None,
            status_line: None,
            status_line_hidden: false,
        }
    }
}

pub(super) fn status_line_visible(screen: &Screen) -> bool {
    !screen.status_line_hidden && screen.status_line.is_some()
}

pub(super) fn status_line_writable(screen: &Screen) -> bool {
    screen.status_display == StatusDisplayKind::HostWritable && screen.status_line.is_some()
}

pub(super) fn status_line_rows(screen: &Screen) -> u32 {
    u32::from(status_line_visible(screen))
}

pub(super) fn configured_status_line_rows(screen: &Screen) -> u32 {
    u32::from(screen.status_line.is_some())
}

/// Keep the status line's mode and content when it cannot fit beside the main
/// display.
pub(super) fn fit_status_line(
    screen: &mut Screen,
    total_rows: u32,
) -> u32 {
    let total_rows = total_rows.max(MIN_MAIN_ROWS);
    screen.status_line_hidden = total_rows == MIN_MAIN_ROWS;
    total_rows - status_line_rows(screen)
}

pub(super) fn ensure_status_line(
    screen: &mut Screen,
    cols: u32,
    fg: Srgb<u8>,
    bg: Srgb<u8>,
) -> &mut StatusLine {
    screen
        .status_line
        .get_or_insert_with(|| StatusLine::new(cols, fg, bg))
}

pub(super) fn resize_status_line(
    screen: &mut Screen,
    cols: u32,
) {
    let Some(status) = screen.status_line.as_mut() else {
        return;
    };
    status
        .row
        .resize_styled(cols, status.fg, status.fg_index, status.bg, status.bg_index);
    status.cursor.col = status.cursor.col.min(cols.saturating_sub(1));
}

pub(super) fn set_status_display(
    screen: &mut Screen,
    total_rows: u32,
    cols: u32,
    status_display: StatusDisplayKind,
    status_fg: Srgb<u8>,
    status_bg: Srgb<u8>,
) -> u32 {
    screen.status_display = status_display;
    match status_display {
        StatusDisplayKind::None => {
            screen.status_line = None;
            screen.active_display = ActiveDisplay::Main;
        }
        StatusDisplayKind::Indicator | StatusDisplayKind::HostWritable => {
            resize_status_line(screen, cols);
            let status = ensure_status_line(screen, cols, status_fg, status_bg);
            status.fg = status_fg;
            status.fg_index = ColorSource::Default;
            status.bg = status_bg;
            status.bg_index = ColorSource::Default;
            if status_display != StatusDisplayKind::HostWritable
                && screen.active_display == ActiveDisplay::Status
            {
                screen.active_display = ActiveDisplay::Main;
            }
        }
    }
    fit_status_line(screen, total_rows)
}

pub(super) fn screen_viewport(
    screen: &Screen,
    viewport: &Viewport,
) -> Viewport {
    let mut view = Viewport {
        rows: viewport.rows,
        cols: viewport.cols,
        top: screen
            .grid
            .rows
            .len()
            .saturating_sub(viewport.rows as usize),
    };
    if let Some(page) = screen.page_memory.as_ref() {
        view.top = page.active_page_start() + page.display_top as usize;
    }
    view
}

pub(super) fn active_row_index(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    visible_row_index(screen, viewport, screen.cursor.row)
}

pub(super) fn visible_row_index(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> usize {
    screen_viewport(screen, viewport).top_index(screen.grid.rows.len()) + row as usize
}

/// Start a command block. Return whether the old grid's prompt metadata is
/// invalid.
pub(super) fn start_command_block(
    screen: &mut Screen,
    viewport: &Viewport,
    selection: &mut Option<crate::selection::Selection>,
    duration: Option<std::time::Duration>,
) -> bool {
    if page_memory_active(screen) {
        return false;
    }
    if active_block_is_unfinished_prompt_or_command(screen) {
        // Readline can repaint only the prompt and skip over command cells
        // already on screen. A prompt marker must not erase those cells.
        if !cursor_is_on_prompt_row(screen, viewport) {
            if selection.as_ref().is_some_and(|selection| {
                !selection.rendered
                    || selection.ordered().1.row >= active_block_document_base(screen)
            }) {
                *selection = None;
            }
            reset_active_command_block(screen, viewport);
            return true;
        }
        return false;
    }
    if !active_block_has_pty_backed_content(screen, viewport) {
        clear_command_block_metadata(&mut screen.grid);
        screen.active_command_block_started = true;
        return true;
    }
    let replacement = Grid {
        rows: VecDeque::from([Row::new_styled(
            viewport.cols,
            screen.grid.default_fg,
            screen.grid.default_fg_source,
            screen.grid.default_bg,
            screen.grid.default_bg_source,
        )]),
        scrollback_limit: screen.grid.scrollback_limit,
        total_popped: 0,
        last_popped_wrapped: false,
        sized_text_changed: false,
        combined_predecessor_row: None,
        scrolled_rows: Vec::new(),
        selection_edit: None,
        default_fg: screen.grid.default_fg,
        default_fg_source: screen.grid.default_fg_source,
        default_bg: screen.grid.default_bg,
        default_bg_source: screen.grid.default_bg_source,
    };
    let completed_rows = active_block_rows_with_image_anchors(
        screen,
        viewport,
        &screen.kitty_placements.read(),
        || None,
    );
    screen.grid.ensure_row_count(completed_rows, viewport.cols);
    grid::sized::erase_split_at(&mut screen.grid, completed_rows);
    if screen.grid.selection_text_changed()
        || selection.as_ref().is_some_and(|selection| {
            let end = selection.ordered().1.row.max(selection.origin.row);
            !selection.rendered || end >= active_block_document_base(screen) + completed_rows as u64
        })
    {
        *selection = None;
    }
    if let Some(selection) = selection.as_mut().filter(|s| s.rendered) {
        rebase_archived_selection(screen, selection);
    }
    screen.grid.selection_edit = None;
    let mut completed = std::mem::replace(&mut screen.grid, replacement);
    completed.rows.truncate(completed_rows);
    let images = completed_block_images(&mut screen.images, completed_rows);
    let prompt_markers = command_block_prompt_markers(&completed);
    screen.scrollback_blocks.push(CommandBlock {
        grid: completed,
        images,
        duration,
        prompt_markers,
    });
    screen.completed_block_rows += completed_rows + 1;
    *screen.archived_kitty_anchors.get_mut() = None;
    trim_scrollback_blocks(screen, viewport);
    screen.active_command_block_started = true;
    screen.cursor.row = 0;
    screen.cursor.col = 0;
    true
}

fn rebase_archived_selection(
    screen: &Screen,
    selection: &mut crate::selection::Selection,
) {
    let first_active_row = active_block_document_base(screen);
    for point in [
        &mut selection.anchor,
        &mut selection.head,
        &mut selection.origin,
    ] {
        if point.row >= first_active_row {
            // Archived rows no longer carry the live grid's recycling offset.
            point.row -= screen.grid.total_popped as u64;
        }
    }
}

fn cursor_is_on_prompt_row(
    screen: &Screen,
    viewport: &Viewport,
) -> bool {
    screen
        .grid
        .rows
        .get(active_row_index(screen, viewport))
        .is_some_and(|row| row.prompt_start)
}

/// Evict whole command blocks from the front of the document once the budget
/// has no room left for them.
///
/// The active grid enforces the same budget on itself, but completed blocks
/// live outside it -- without this a long session accumulates every command it
/// ever ran. Blocks are dropped whole because a block is one prompt/command/
/// output unit; half a block is not something the user can read or rerun.
///
/// A block is only surplus when the rows behind it already fill the budget on
/// their own. Evicting on "retained exceeds the budget" instead spends whole
/// blocks to reclaim a handful of rows, and because the active grid is allowed
/// to fill the entire budget by itself that check is true the moment any one
/// command's output reaches the limit: the next prompt then closes that command
/// into a block and immediately evicts it along with everything behind it,
/// leaving a screen with no scrollback at all. Waiting until a block is fully
/// surplus keeps the configured limit a floor the user actually gets, at the
/// cost of retaining up to one extra block's worth of rows above it.
///
/// Retention is measured in stored rows rather than rendered rows so this stays
/// O(blocks) and can run on every processed batch: stored rows are what the
/// budget is actually about, and scanning each grid for its last row of content
/// would put a full grid walk on the PTY path.
pub(super) fn trim_scrollback_blocks(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    let max_rows = viewport.rows as usize + screen.grid.scrollback_limit as usize;
    let mut retained = retained_budget_rows(screen, viewport);
    let mut evicted_blocks = 0;
    let mut evicted_rows = 0_u64;
    for block in &screen.scrollback_blocks {
        let block_rows = command_block_rendered_rows_len(block) + 1;
        if retained.saturating_sub(block_rows) < max_rows {
            break;
        }
        retained -= block_rows;
        evicted_rows += block_rows as u64;
        evicted_blocks += 1;
    }
    if evicted_blocks == 0 {
        return;
    }
    screen.scrollback_blocks.drain(..evicted_blocks);
    screen.completed_block_rows -= evicted_rows as usize;
    *screen.archived_kitty_anchors.get_mut() = None;
    screen.rendered_row_base += evicted_rows;
    if screen.offset != 0 {
        screen.offset = screen.offset.min(rendered_scrollback_len(screen, viewport));
    }
}

fn retained_budget_rows(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    let grid_rows = match &screen.page_memory {
        Some(page) => {
            page.page_starts.first().copied().unwrap_or_default() + viewport.rows as usize
        }
        None => screen.grid.rows.len(),
    };
    screen.completed_block_rows + grid_rows
}

fn active_block_is_unfinished_prompt_or_command(screen: &Screen) -> bool {
    screen.active_command_block_started
        && grid_has_command_start(&screen.grid)
        && !grid_has_command_boundary(&screen.grid)
}

fn grid_has_command_start(grid: &Grid) -> bool {
    grid.rows.iter().any(|row| row.command_start_col.is_some())
}

fn grid_has_command_boundary(grid: &Grid) -> bool {
    grid.rows
        .iter()
        .any(|row| row.output_start || row.exit_status.is_some())
}

fn reset_active_command_block(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    screen.grid.rows.clear();
    screen.grid.rows.push_back(Row::new_styled(
        viewport.cols,
        screen.grid.default_fg,
        screen.grid.default_fg_source,
        screen.grid.default_bg,
        screen.grid.default_bg_source,
    ));
    screen.grid.total_popped = 0;
    screen.grid.last_popped_wrapped = false;
    screen.images.clear();
    screen.active_command_block_started = true;
    screen.cursor.row = 0;
    screen.cursor.col = 0;
    screen.offset = 0;
}

pub(super) fn clear_command_history_blocks(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    if page_memory_active(screen) {
        return;
    }
    screen.scrollback_blocks.clear();
    screen.completed_block_rows = 0;
    *screen.archived_kitty_anchors.get_mut() = None;
    screen.offset = 0;
    screen.cursor.row = screen.cursor.row.min(viewport.rows.saturating_sub(1));
}

pub(super) fn retain_images(
    screen: &mut Screen,
    mut keep: impl FnMut(&PlacedImage) -> bool,
) {
    for block in &mut screen.scrollback_blocks {
        block.images.retain(|_, img| keep(img));
    }
    screen.images.retain(|_, img| keep(img));
}

pub(crate) fn rendered_rows_len_for_viewport(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    screen.completed_block_rows + active_block_rendered_rows_len_for_viewport(screen, viewport)
}

pub(super) fn cursor_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
) -> u32 {
    if on_alt_screen || page_memory_active(screen) {
        return screen.cursor.row.min(viewport.rows.saturating_sub(1));
    }

    let rendered_len = rendered_rows_len_for_viewport(screen, viewport) as u32;
    let visible_rows = rendered_len.min(viewport.rows).max(1);
    let row_offset = viewport.rows.saturating_sub(visible_rows);
    let rendered_top = rendered_len.saturating_sub(visible_rows);
    let rendered_cursor =
        rendered_active_block_top(screen).saturating_add(active_row_index(screen, viewport) as u32);
    row_offset
        + rendered_cursor
            .saturating_sub(rendered_top)
            .min(visible_rows - 1)
}

/// Cursor reports use the same grid coordinates as cursor addressing.
pub(super) fn cursor_report_row(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen.cursor.row.min(viewport.rows.saturating_sub(1))
}

pub(super) fn cursor_within_horizontal_margins(screen: &Screen) -> bool {
    let col = screen.cursor.col;
    col >= screen.left_margin
        && (col <= screen.right_margin
            || (col == screen.right_margin + 1 && screen.last_char.is_some()))
}

pub(super) fn scroll_up_in_margin_rectangle(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    grid::scroll_up_in_rect(
        &mut screen.grid,
        viewport,
        &mut screen.images,
        screen.scroll_top,
        screen.scroll_bottom,
        screen.left_margin,
        screen.right_margin,
        1,
    );
}

fn rendered_active_block_top(screen: &Screen) -> u32 {
    screen
        .scrollback_blocks
        .iter()
        .map(command_block_rendered_rows_len)
        .map(|rows| rows as u32 + 1)
        .sum()
}

pub(super) fn rendered_scrollback_len(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    rendered_rows_len_for_viewport(screen, viewport).saturating_sub(viewport.rows as usize) as u32
}

pub(crate) struct ReadingPosition {
    top: u32,
    archived_rows: u64,
    active_rows_popped: usize,
}

pub(crate) fn reading_position(
    screen: &Screen,
    viewport: &Viewport,
) -> Option<ReadingPosition> {
    if screen.offset == 0 {
        return None;
    }
    Some(ReadingPosition {
        top: rendered_scrollback_len(screen, viewport).saturating_sub(screen.offset),
        archived_rows: screen.rendered_row_base,
        active_rows_popped: screen.grid.total_popped,
    })
}

pub(crate) fn restore_reading_position(
    screen: &mut Screen,
    viewport: &Viewport,
    position: Option<ReadingPosition>,
) -> bool {
    let Some(position) = position.filter(|_| screen.offset != 0) else {
        return false;
    };
    let archived_evictions = screen
        .rendered_row_base
        .saturating_sub(position.archived_rows);
    let mut top = position.top.saturating_sub(archived_evictions as u32);
    let active_start = screen.completed_block_rows as u32;
    if top >= active_start {
        let active_evictions = screen
            .grid
            .total_popped
            .saturating_sub(position.active_rows_popped);
        top = active_start + (top - active_start).saturating_sub(active_evictions as u32);
    }
    let offset = rendered_scrollback_len(screen, viewport).saturating_sub(top);
    let changed = screen.offset != offset;
    screen.offset = offset;
    changed
}

fn active_block_has_pty_backed_content(
    screen: &Screen,
    viewport: &Viewport,
) -> bool {
    grid_has_pty_backed_content(&screen.grid)
        || extend_rows_for_images(
            screen,
            viewport,
            &screen.kitty_placements.read(),
            || None,
            0,
        ) > 0
}

/// Rendered-document row number of the first row of the active block.
///
/// Completed blocks occupy `rendered_row_base ..` in order, each followed by a
/// separator row; `total_popped` then carries the active grid's own recycling
/// so its rows keep their identity as it scrolls.
pub(super) fn active_block_document_base(screen: &Screen) -> u64 {
    screen.rendered_row_base
        + completed_block_rendered_rows_len(screen)
        + screen.grid.total_popped as u64
}

/// Retained command blocks and the document row where each starts.
pub(super) fn completed_document_blocks(
    screen: &Screen
) -> impl Iterator<Item = (u64, &CommandBlock)> {
    screen
        .scrollback_blocks
        .iter()
        .scan(screen.rendered_row_base, |base, block| {
            let start = *base;
            *base += command_block_rendered_rows_len(block) as u64 + 1;
            Some((start, block))
        })
}

/// Translate a local row -- a zero-based index into the rows the screen still
/// retains -- into the document row that names it.
///
/// The two spaces only coincide on a screen that has never evicted a block and
/// whose active grid has never recycled a row. Anything that walks the visible
/// document counts locally; anything that records a position (prompt refs,
/// selections, search spans) records document rows.
pub(super) fn document_row_for_local_row(
    screen: &Screen,
    viewport: &Viewport,
    local_row: usize,
) -> Option<u64> {
    let mut remaining = local_row;
    let mut document_row = screen.rendered_row_base;
    for block in &screen.scrollback_blocks {
        let block_rows = command_block_rendered_rows_len(block);
        if remaining < block_rows {
            return Some(document_row + remaining as u64);
        }
        remaining -= block_rows;
        document_row += block_rows as u64;
        if remaining == 0 {
            return Some(document_row);
        }
        remaining -= 1;
        document_row += 1;
    }
    (remaining < active_block_rendered_rows_len_for_viewport(screen, viewport))
        .then(|| active_block_document_base(screen) + remaining as u64)
}

/// Inverse of [`document_row_for_local_row`]: `None` once the document row has
/// been evicted or has not been written yet.
pub(super) fn local_row_for_document_row(
    screen: &Screen,
    viewport: &Viewport,
    document_row: u64,
) -> Option<usize> {
    let mut local_row = 0_usize;
    let mut block_base = screen.rendered_row_base;
    if document_row < block_base {
        return None;
    }
    for block in &screen.scrollback_blocks {
        let block_rows = command_block_rendered_rows_len(block) as u64;
        if document_row < block_base + block_rows {
            return Some(local_row + (document_row - block_base) as usize);
        }
        block_base += block_rows;
        local_row += block_rows as usize;
        if document_row == block_base {
            return Some(local_row);
        }
        block_base += 1;
        local_row += 1;
    }
    let local = document_row.checked_sub(active_block_document_base(screen))? as usize;
    (local < active_block_rendered_rows_len_for_viewport(screen, viewport))
        .then_some(local_row + local)
}

/// Rendered rows occupied by the retained completed blocks, separators
/// included.
pub(super) fn completed_block_rendered_rows_len(screen: &Screen) -> u64 {
    screen.completed_block_rows as u64
}

pub(crate) fn command_block_rendered_rows_len(block: &CommandBlock) -> usize {
    block.grid.rows.len()
}

pub(super) fn active_block_rendered_rows_len(screen: &Screen) -> usize {
    grid_content_rows_len(&screen.grid)
        .max(screen.cursor.row as usize + 1)
        .max(1)
        .min(screen.grid.rows.len())
}

pub(crate) fn active_block_rendered_rows_len_for_viewport(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    let index = screen.kitty_placements.read();
    let anchors = std::cell::LazyCell::new(|| {
        crate::lifecycle_ops::virtual_placement_anchors(screen, viewport.cols, &index)
    });
    active_block_rows_with_image_anchors(screen, viewport, &index, || Some(&anchors))
}

pub(super) fn active_block_rows_with_image_anchors<'a>(
    screen: &Screen,
    viewport: &Viewport,
    index: &image41::kitty::KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a crate::image::VirtualAnchors>,
) -> usize {
    let cursor_row = active_row_index(screen, viewport).saturating_add(1);
    let rows = grid_content_rows_len(&screen.grid)
        .max(cursor_row)
        .max(1)
        .min(screen.grid.rows.len());
    extend_rows_for_images(screen, viewport, index, virtual_anchors, rows)
}

fn extend_rows_for_images<'a>(
    screen: &Screen,
    viewport: &Viewport,
    index: &image41::kitty::KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a crate::image::VirtualAnchors>,
    mut extent: usize,
) -> usize {
    if screen.images.is_empty() || page_memory_active(screen) {
        return extent;
    }
    let bottom = screen.grid.rows.len().max(viewport.rows as usize);
    for image in screen.images.values() {
        if extent >= bottom {
            break;
        }
        if image.display_width == 0 || image.display_height == 0 {
            continue;
        }
        let Some((row, col)) = crate::image::positioned_anchor(
            image,
            &screen.images,
            index,
            &virtual_anchors,
            screen.completed_block_rows,
        ) else {
            continue;
        };
        if row >= bottom as i64 {
            continue;
        }
        let col = crate::image::image_screen_column(&screen.grid.rows, row, col);
        let Some(rows) = image.layout_extent(col, viewport.cols, screen.image_cell_size) else {
            continue;
        };
        let image_bottom = row.saturating_add(rows);
        extent = extent.max(image_bottom.clamp(0, bottom as i64) as usize);
    }
    extent
}

fn grid_has_pty_backed_content(grid: &Grid) -> bool {
    grid.rows.iter().any(row_has_pty_backed_content)
}

fn clear_command_block_metadata(grid: &mut Grid) {
    for row in &mut grid.rows {
        row.prompt_start = false;
        row.output_start = false;
        row.exit_status = None;
    }
}

fn completed_block_images(
    images: &mut BTreeMap<u64, PlacedImage>,
    completed_rows: usize,
) -> BTreeMap<u64, PlacedImage> {
    let virtual_descendants = crate::image::keep_virtual_descendants(images);
    let mut completed = std::mem::replace(images, virtual_descendants);
    // A relative image belongs to its parent's block even if its offset draws
    // it over the separator or a later block.
    completed.retain(|_, image| image.relative_to.is_some() || image.row < completed_rows);
    crate::image::prune_missing_parents(&mut completed);
    completed
}

fn grid_content_rows_len(grid: &Grid) -> usize {
    grid.rows
        .iter()
        .rposition(row_has_visible_content)
        .map_or(0, |row| row + 1)
}

fn row_has_pty_backed_content(row: &Row) -> bool {
    !row.sized_text.is_empty()
        || row.cells.iter().any(|cell| cell != " ")
        || row.spaces.contains(&CellSpace::Printed)
        || row.exit_status.is_some()
        || row.links.iter().any(Option::is_some)
}

fn row_has_visible_content(row: &Row) -> bool {
    row_has_pty_backed_content(row)
        || row.prompt_start
        || row.output_start
        || row.has_visible_paint()
}

pub(super) fn page_count_for_lines(lines_per_page: u32) -> u32 {
    (144 / lines_per_page.max(1)).max(1)
}

pub(super) fn page_memory_active(screen: &Screen) -> bool {
    screen.page_memory.is_some()
}

pub(super) fn activate_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
    lines_per_page: u32,
) {
    let lines_per_page = lines_per_page.max(viewport.rows).max(1);
    if screen.page_memory.is_some() {
        resize_page_memory(screen, viewport, lines_per_page);
        if let Some(page) = screen.page_memory.as_mut() {
            page.display_top = page
                .display_top
                .min(lines_per_page.saturating_sub(viewport.rows));
        }
        return;
    }

    let view = screen_viewport(screen, viewport);
    let page_count = page_count_for_lines(lines_per_page) as usize;
    let page0_start = view.top_index(screen.grid.rows.len());
    let required_tail_rows = page_count * lines_per_page as usize;
    let current_tail_rows = screen.grid.rows.len().saturating_sub(page0_start);
    if current_tail_rows < required_tail_rows {
        let missing = required_tail_rows - current_tail_rows;
        for _ in 0..missing {
            screen.grid.rows.push_back(Row::new_styled(
                viewport.cols,
                screen.grid.default_fg,
                screen.grid.default_fg_source,
                screen.grid.default_bg,
                screen.grid.default_bg_source,
            ));
        }
    }
    let page_starts = (0..page_count)
        .map(|idx| page0_start + idx * lines_per_page as usize)
        .collect();
    screen.page_memory = Some(PageMemory {
        lines_per_page,
        page_starts,
        active_page: 0,
        display_top: 0,
    });
    screen.offset = 0;
}

/// Drop page memory and return the grid to ordinary scrollback storage.
///
/// Page memory is the terminal's power-up-off state here, so a hard reset has
/// to be able to get back to it -- while it is active, viewport scrolling is
/// disabled entirely and nothing else ever clears it. Activation padded the
/// grid out to the full page span, so that padding leaves with it; otherwise
/// the leftover page storage would surface as scrollback the user never wrote.
pub(super) fn deactivate_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    let Some(page) = screen.page_memory.take() else {
        return;
    };
    let page0_start = page.page_starts.first().copied().unwrap_or(0);
    let keep = page0_start + viewport.rows as usize;
    if screen.grid.rows.len() > keep {
        clear_in_range(&mut screen.images, keep, screen.grid.rows.len());
        grid::sized::erase_split_at(&mut screen.grid, keep);
        screen
            .grid
            .record_scrolled_rows(keep..screen.grid.rows.len());
        screen.grid.rows.truncate(keep);
    }
    while screen.grid.rows.len() < viewport.rows as usize {
        screen.grid.rows.push_back(Row::new_styled(
            viewport.cols,
            screen.grid.default_fg,
            screen.grid.default_fg_source,
            screen.grid.default_bg,
            screen.grid.default_bg_source,
        ));
    }
    screen.cursor.row = screen.cursor.row.min(viewport.rows.saturating_sub(1));
    screen.offset = 0;
    let limit = screen.grid.scrollback_limit;
    crate::feature::apply_scrollback_limit(screen, viewport, limit);
}

pub(super) fn resize_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
    lines_per_page: u32,
) {
    let lines_per_page = lines_per_page.max(viewport.rows).max(1);
    let Some(page) = screen.page_memory.as_mut() else {
        activate_page_memory(screen, viewport, lines_per_page);
        return;
    };

    let page_count = page_count_for_lines(lines_per_page) as usize;
    let active_page = page.active_page.min(page_count.saturating_sub(1) as u32);
    let display_top = page
        .display_top
        .min(lines_per_page.saturating_sub(viewport.rows));
    let page0_start = page.page_starts.first().copied().unwrap_or(0);
    let old_stride = page.lines_per_page as usize;
    let new_stride = lines_per_page as usize;
    let retained_pages = page_count.min(page.page_starts.len());
    if old_stride != new_stride {
        let retained_rows = old_stride.min(new_stride);
        for &start in &page.page_starts[..retained_pages] {
            grid::sized::erase_split_at(&mut screen.grid, start + retained_rows);
        }

        let grid = &mut screen.grid;
        let first_moved_row = page0_start + retained_rows;
        grid.record_scrolled_rows(first_moved_row..grid.rows.len());
        let mut old_rows = grid.rows.split_off(page0_start);
        for index in 0..page_count {
            if index < retained_pages {
                grid.rows.extend(old_rows.drain(..retained_rows));
                old_rows.drain(..old_stride - retained_rows);
            }
            grid.rows
                .resize_with(page0_start + (index + 1) * new_stride, || {
                    Row::new_styled(
                        viewport.cols,
                        grid.default_fg,
                        grid.default_fg_source,
                        grid.default_bg,
                        grid.default_bg_source,
                    )
                });
        }
        crate::image::retain_image_roots(&mut screen.images, |image| {
            let Some(offset) = image.row.checked_sub(page0_start) else {
                return true;
            };
            let index = offset / old_stride;
            let line = offset % old_stride;
            if index >= retained_pages || line >= retained_rows {
                return false;
            }
            image.row = page0_start + index * new_stride + line;
            true
        });
    }
    page.lines_per_page = lines_per_page;
    page.page_starts = (0..page_count)
        .map(|idx| page0_start + idx * lines_per_page as usize)
        .collect();
    page.active_page = active_page;
    page.display_top = display_top;
}

pub(super) fn page_rows(screen: &Screen) -> Option<u32> {
    screen.page_memory.as_ref().map(|page| page.lines_per_page)
}

pub(super) fn ensure_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    if screen.page_memory.is_none() {
        activate_page_memory(screen, viewport, viewport.rows);
    }
}

pub(super) fn page_viewport(
    screen: &Screen,
    viewport: &Viewport,
    page_number: u16,
) -> Option<Viewport> {
    let page_number = page_number.max(1) as usize;
    let Some(page) = screen.page_memory.as_ref() else {
        return (page_number == 1).then_some(screen_viewport(screen, viewport));
    };
    let page_index = page_number - 1;
    let page_start = *page.page_starts.get(page_index)?;
    Some(Viewport {
        rows: page.lines_per_page,
        cols: viewport.cols,
        top: page_start,
    })
}

pub(super) fn scroll_page_down(
    screen: &mut Screen,
    viewport: &Viewport,
    lines: u32,
) {
    let Some(page) = screen.page_memory.as_mut() else {
        return;
    };
    let max_top = page.lines_per_page.saturating_sub(viewport.rows);
    page.display_top = (page.display_top + lines).min(max_top);
}

pub(super) fn scroll_full_viewport_up(
    screen: &mut Screen,
    viewport: &Viewport,
    lines: u32,
) {
    if let Some(page) = &screen.page_memory {
        let remaining = page
            .lines_per_page
            .saturating_sub(viewport.rows + page.display_top);
        let advance = lines.min(remaining);
        scroll_page_down(screen, viewport, advance);
        let lines = lines - advance;
        if lines == 0 {
            return;
        }
        let view = screen_viewport(screen, viewport);
        // At the end of a page, eject rows within the view without shifting
        // the backing indices of the other pages.
        grid::scroll_up_in_region(
            &mut screen.grid,
            &view,
            &mut screen.images,
            0,
            view.rows - 1,
            lines,
        );
    } else {
        let popped_before = screen.grid.total_popped;
        for _ in 0..lines {
            screen.grid.push_visible_row(viewport);
        }
        crate::image::rebase_images_after_front_trim(
            &mut screen.images,
            screen.grid.total_popped - popped_before,
        );
    }
}

/// Create the default tab-stop pattern: a stop every 8 columns
/// (i.e. columns 8, 16, 24, ...). Column 0 is never a stop.
pub(super) fn init_tab_stops(cols: u32) -> Vec<bool> {
    let mut stops = vec![false; cols as usize];
    let mut c = 8;
    while c < cols as usize {
        stops[c] = true;
        c += 8;
    }
    stops
}

/// Save the active screen's cursor and colors into its DECSC slot
/// (ESC 7 / `?1048h`).
pub(super) fn save_cursor_slot(screen: &mut Screen) {
    screen.saved_cursor = Some(SavedCursor {
        cursor: screen.cursor,
        fg: screen.fg,
        fg_index: screen.fg_index,
        bg: screen.bg,
        bg_index: screen.bg_index,
        attrs: screen.attrs,
        underline_color: screen.underline_color,
        underline_index: screen.underline_index,
        origin_mode: screen.origin_mode,
        autowrap: screen.autowrap,
        charset: screen.charset,
    });
}

/// Restore the active screen's cursor and colors from its DECSC slot
/// (ESC 8 / `?1048l`). An empty slot restores the default cursor state.
pub(super) fn restore_cursor_slot(
    screen: &mut Screen,
    viewport: &Viewport,
    palette: &ColorPalette,
) {
    match screen.saved_cursor {
        Some(saved) => {
            screen.cursor.row = if saved.origin_mode {
                saved
                    .cursor
                    .row
                    .clamp(screen.scroll_top, screen.scroll_bottom)
            } else {
                saved.cursor.row.min(viewport.rows.saturating_sub(1))
            };
            ensure_cursor_row_exists(screen, viewport);
            let row = screen.grid.rows.get(active_row_index(screen, viewport));
            let cols = row.map_or(viewport.cols, |row| {
                row.line_attr.display_cols(viewport.cols)
            });
            screen.cursor.col = if saved.origin_mode {
                let right = screen.right_margin.min(cols.saturating_sub(1));
                saved.cursor.col.clamp(screen.left_margin.min(right), right)
            } else {
                insertion_column(saved.cursor.col, cols, row)
            };
            screen.fg = saved.fg;
            screen.fg_index = saved.fg_index;
            screen.bg = saved.bg;
            screen.bg_index = saved.bg_index;
            screen.attrs = saved.attrs;
            screen.underline_color = saved.underline_color;
            screen.underline_index = saved.underline_index;
            screen.origin_mode = saved.origin_mode;
            screen.autowrap = saved.autowrap;
            screen.charset = saved.charset;
        }
        None => {
            screen.cursor = Cursor::default();
            screen.origin_mode = false;
            screen.fg = palette.fg;
            screen.fg_index = ColorSource::Default;
            screen.bg = palette.bg;
            screen.bg_index = ColorSource::Default;
            screen.attrs = CellAttrs::default();
            screen.underline_color = None;
            screen.underline_index = ColorSource::Direct;
            screen.charset = CharsetState::new();
        }
    }
}

/// Clear every cell of the visible area. Leaves any scrollback untouched.
/// Also drops images anchored to visible rows - an alt-screen transition
/// that left sixel images behind would render them on top of the fresh
/// screen the app is about to draw.
pub(super) fn clear_visible(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    let view = screen_viewport(screen, viewport);
    let first_visible = view.top_index(screen.grid.rows.len());
    let end = (first_visible + view.rows as usize).min(screen.grid.rows.len());
    let fg = screen.grid.default_fg;
    let fg_source = screen.grid.default_fg_source;
    let bg = screen.grid.default_bg;
    let bg_source = screen.grid.default_bg_source;
    grid::sized::erase_split_at(&mut screen.grid, first_visible);
    grid::sized::erase_split_at(&mut screen.grid, end);
    for local in first_visible..end {
        screen.grid.track_selection_row(local);
        let row = &mut screen.grid.rows[local];
        row.clear_styled(fg, fg_source, bg, bg_source);
        row.wrapped = false;
        row.line_attr = LineAttr::Normal;
    }
    clear_in_range(&mut screen.images, first_visible, end);
    if let Some(status) = screen.status_line.as_mut() {
        status.row.clear_styled(fg, fg_source, bg, bg_source);
        status.row.wrapped = false;
        status.row.line_attr = LineAttr::Normal;
        status.cursor = Cursor::default();
    }
}

fn reset_alt_entry_state(screen: &mut Screen) {
    screen.cursor = Cursor::default();
    screen.fg = screen.grid.default_fg;
    screen.fg_index = screen.grid.default_fg_source;
    screen.bg = screen.grid.default_bg;
    screen.bg_index = screen.grid.default_bg_source;
    screen.attrs = CellAttrs::default();
    screen.underline_color = None;
    screen.underline_index = ColorSource::Direct;
    screen.current_hyperlink = None;
    screen.cursor_visible = true;
    screen.last_char = None;
}

pub(super) fn ensure_cursor_row_exists(
    screen: &mut Screen,
    viewport: &Viewport,
) -> u64 {
    if page_memory_active(screen) {
        return 0;
    }

    let mut inserted = 0;
    let target = active_row_index(screen, viewport).min(
        screen
            .grid
            .rows
            .len()
            .saturating_sub(viewport.rows as usize)
            + viewport.rows.saturating_sub(1) as usize,
    );
    while target >= screen.grid.rows.len() {
        screen.grid.rows.push_back(Row::new_styled(
            viewport.cols,
            screen.grid.default_fg,
            screen.grid.default_fg_source,
            screen.grid.default_bg,
            screen.grid.default_bg_source,
        ));
        inserted += 1;
    }
    inserted
}

/// Switch between the primary and alt screens. Idempotent: a no-op if the
/// target screen is already active.
fn switch_screen(
    target_alt: bool,
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    on_alt: &mut bool,
) {
    if *on_alt == target_alt {
        return;
    }
    let total_rows = viewport.rows + status_line_rows(active);
    std::mem::swap(active, stash);
    *on_alt = target_alt;
    viewport.rows = total_rows.saturating_sub(status_line_rows(active));
    let view = screen_viewport(active, viewport);
    active
        .grid
        .ensure_row_count(view.top + view.rows as usize, view.cols);
    // Incoming screen's offset is preserved; most apps don't care, and it
    // gives primary back its scroll position on 1049l if the user had
    // scrolled back before the app hijacked the terminal.
}

/// Handle a DECSET/DECRST private mode. `enable` is true for `h` (set),
/// false for `l` (reset). Only the alt-screen family (47/1047/1048/1049)
/// is currently recognized; unknown modes are ignored.
pub(super) fn set_private_mode(
    mode: mode::PrivateMode,
    enable: bool,
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    on_alt: &mut bool,
    palette: &ColorPalette,
) {
    match mode {
        mode::PrivateMode::Decckm => active.app_cursor_keys = enable,
        // DECCOLM is handled in csi_dispatch where mutable viewport
        // access is available for the resize.
        mode::PrivateMode::Decom => {
            active.origin_mode = enable;
            // Entering/leaving origin mode homes the cursor per DEC spec.
            active.cursor.row = if enable { active.scroll_top } else { 0 };
            active.cursor.col = if enable { active.left_margin } else { 0 };
        }
        mode::PrivateMode::Decawm => {
            if enable && !active.autowrap {
                active.cursor.col = crate::parser::visible_cursor_column(active, viewport);
            }
            active.autowrap = enable;
        }
        mode::PrivateMode::Decnkm => active.app_keypad = enable,
        mode::PrivateMode::Dectcem => active.cursor_visible = enable,
        // DECLRMM does not need action here - the `declrmm` bool lives
        // on TerminalModes and is handled at the csi_dispatch level.
        mode::PrivateMode::AltScreen => switch_screen(enable, active, stash, viewport, on_alt),
        mode::PrivateMode::AltScreenClear => {
            // xterm clears the alt buffer when leaving via 1047l so stale
            // content isn't re-shown the next time it's entered.
            if !enable && *on_alt {
                clear_visible(active, viewport);
            }
            switch_screen(enable, active, stash, viewport, on_alt);
            if enable && *on_alt {
                clear_visible(active, viewport);
                reset_alt_entry_state(active);
            }
        }
        mode::PrivateMode::SaveCursor => {
            if enable {
                save_cursor_slot(active);
            } else {
                restore_cursor_slot(active, viewport, palette);
            }
        }
        mode::PrivateMode::AltScreenSave => {
            if enable {
                // Save into primary's DECSC slot before swapping, so the
                // slot rides with primary into the stash and is there for
                // the round trip.
                if !*on_alt {
                    save_cursor_slot(active);
                }
                switch_screen(true, active, stash, viewport, on_alt);
                active.grid.default_fg = palette.fg;
                active.grid.default_fg_source = ColorSource::Default;
                active.grid.default_bg = palette.bg;
                active.grid.default_bg_source = ColorSource::Default;
                clear_visible(active, viewport);
                reset_alt_entry_state(active);
            } else if *on_alt {
                clear_visible(active, viewport);
                switch_screen(false, active, stash, viewport, on_alt);
                restore_cursor_slot(active, viewport, palette);
            }
        }
        _ => {}
    }
}

/// Resize a single screen to new dimensions.
///
/// Reflows scrolling grids on width changes and moves the cursor with the
/// text. Page-memory rows keep their addressed positions and clip at the new
/// width. The cursor stays in the viewport and the scroll region is reset.
pub(super) fn resize_screen(
    screen: &mut Screen,
    old_cols: u32,
    old_rows: u32,
    new_cols: u32,
    new_rows: u32,
    metadata: Option<&mut TerminalMetadata>,
) {
    screen.grapheme_continuation = false;
    resize_status_line(screen, new_cols);
    grid::sized::erase_outside_size(&mut screen.grid, usize::MAX, new_rows);
    for block in &mut screen.scrollback_blocks {
        grid::sized::erase_outside_size(&mut block.grid, usize::MAX, new_rows);
    }
    *screen.archived_kitty_anchors.get_mut() = None;

    let old_viewport = Viewport {
        rows: old_rows,
        cols: old_cols,
        top: 0,
    };
    let top = reading_position(screen, &old_viewport).map(|position| position.top as usize);
    let mut active_top = top.and_then(|row| row.checked_sub(screen.completed_block_rows));
    let mut archived_top = top.filter(|&row| row < screen.completed_block_rows);
    if new_cols != old_cols {
        (screen.completed_block_rows, archived_top) =
            reflow_command_blocks(&mut screen.scrollback_blocks, new_cols, archived_top);
    }
    if page_memory_active(screen) {
        resize_page_grid(screen, old_cols, new_cols, new_rows);
    } else {
        resize_scrolling_grid(
            screen,
            old_cols,
            old_rows,
            new_cols,
            new_rows,
            metadata,
            &mut active_top,
        );
    }
    if top.is_some() {
        let viewport = Viewport {
            rows: new_rows,
            cols: new_cols,
            top: 0,
        };
        let mapped_top =
            archived_top.unwrap_or(screen.completed_block_rows + active_top.unwrap_or(0));
        screen.offset =
            rendered_scrollback_len(screen, &viewport).saturating_sub(mapped_top as u32);
    }

    screen.scroll_top = 0;
    screen.scroll_bottom = new_rows.saturating_sub(1);
    screen.left_margin = 0;
    screen.right_margin = new_cols.saturating_sub(1);
    let first_new_col = screen.tab_stops.len();
    screen.tab_stops.resize(new_cols as usize, false);
    for (col, stop) in screen.tab_stops.iter_mut().enumerate().skip(first_new_col) {
        *stop = col.is_multiple_of(8);
    }
}

fn resize_page_grid(
    screen: &mut Screen,
    old_cols: u32,
    new_cols: u32,
    new_rows: u32,
) {
    // Page starts and cursor rows address fixed slots. Reflowing or trimming
    // the grid as scrollback would shift those slots and could discard pages.
    if new_cols != old_cols {
        let grid = &mut screen.grid;
        grid::sized::erase_outside_size(grid, new_cols as usize, u32::MAX);
        for row in &mut grid.rows {
            if row.wrapped {
                let cols = row.line_attr.display_cols(row.len());
                let new_display_cols = row.line_attr.display_cols(new_cols);
                row.wrap_end = Some(
                    row.wrap_end
                        .unwrap_or(cols as usize)
                        .min(cols.min(new_display_cols) as usize),
                );
            }
            row.resize_styled(
                new_cols,
                grid.default_fg,
                grid.default_fg_source,
                grid.default_bg,
                grid.default_bg_source,
            );
        }
        screen.cursor.col = screen.cursor.col.min(new_cols.saturating_sub(1));
    }
    screen.cursor.row = screen.cursor.row.min(new_rows.saturating_sub(1));
    if let Some(saved) = &mut screen.saved_cursor {
        saved.cursor.row = saved.cursor.row.min(new_rows.saturating_sub(1));
        saved.cursor.col = saved.cursor.col.min(new_cols.saturating_sub(1));
    }
    screen.offset = 0;
}

fn resize_scrolling_grid(
    screen: &mut Screen,
    old_cols: u32,
    old_rows: u32,
    new_cols: u32,
    new_rows: u32,
    metadata: Option<&mut TerminalMetadata>,
    reading_row: &mut Option<usize>,
) {
    let grid = &mut screen.grid;
    let cursor = &mut screen.cursor;
    let images = &mut screen.images;

    let effective_old_rows = (old_rows as usize).min(grid.rows.len());
    let visible_start = grid.rows.len().saturating_sub(effective_old_rows);
    let clamped_cursor_row = cursor.row.min(effective_old_rows.saturating_sub(1) as u32) as usize;
    // If the caller's old row count is stale, clamp it to the rows the grid
    // actually has and keep the cursor on the visible tail. Status-line and
    // alt-screen transitions can shrink the backing grid before a later
    // resize observes the new logical height.
    let cursor_abs = visible_start + clamped_cursor_row;
    let saved = screen.saved_cursor.as_mut().map(|saved| &mut saved.cursor);
    let saved_abs = saved.as_ref().map(|saved| {
        visible_start + (saved.row as usize).min(effective_old_rows.saturating_sub(1))
    });
    let last_cursor_row = saved_abs.unwrap_or(cursor_abs).max(cursor_abs);
    let last_image_row = images
        .values()
        .filter(|image| image.relative_to.is_none())
        .map(|image| image.row)
        .max();
    let last_used_row = last_image_row.unwrap_or(0).max(last_cursor_row);
    let max_rows = new_rows as usize + grid.scrollback_limit as usize;
    let mut positions = vec![grid::ReflowPosition {
        row: cursor_abs,
        col: cursor.col as usize,
    }];
    if let (Some(row), Some(saved)) = (saved_abs, &saved) {
        positions.push(grid::ReflowPosition {
            row,
            col: saved.col as usize,
        });
    }
    let reading_index = reading_row.map(|row| {
        let index = positions.len();
        positions.push(grid::ReflowPosition { row, col: 0 });
        index
    });
    let popped_before = grid.total_popped;
    let tracked = if new_cols != old_cols {
        metadata
            .as_deref()
            .map(|metadata| track_command_meta_positions(metadata, grid, &mut positions))
    } else {
        None
    };
    let last_tracked = positions
        .iter()
        .map(|position| position.row)
        .max()
        .unwrap_or(0);
    while grid.rows.len() > last_used_row.max(last_tracked) + 1 {
        if grid
            .rows
            .back()
            .is_some_and(|r| !r.wrapped && !row_has_visible_content(r))
        {
            grid.rows.pop_back();
        } else {
            break;
        }
    }

    if new_cols != old_cols {
        let image_positions_start = positions.len();
        let ids = track_image_positions(images, &mut positions);
        grid::reflow_rows(grid, new_cols, &mut positions, max_rows);

        while grid.rows.len() > max_rows {
            grid.pop_front_row();
        }
        let popped = grid.total_popped - popped_before;
        restore_image_positions(
            grid,
            ids,
            &positions[image_positions_start..],
            popped,
            images,
        );
        if let (Some(metadata), Some(tracked)) = (metadata, tracked) {
            restore_command_meta_positions(metadata, tracked, &positions, grid, popped_before);
        }
    } else {
        while grid.rows.len() > max_rows {
            grid.pop_front_row();
        }
        let popped = grid.total_popped - popped_before;
        if popped > 0 {
            crate::image::rebase_images_after_front_trim(images, popped);
        }
    }

    let popped = grid.total_popped - popped_before;
    *reading_row = reading_index.map(|index| positions[index].row.saturating_sub(popped));
    let visible_start = grid.rows.len().saturating_sub(new_rows as usize);
    for (cursor, position) in std::iter::once(cursor).chain(saved).zip(positions) {
        cursor.row = position
            .row
            .saturating_sub(popped + visible_start)
            .min(new_rows as usize - 1) as u32;
        if new_cols != old_cols {
            let row = grid.rows.get(visible_start + cursor.row as usize);
            let cols = row.map_or(new_cols, |row| row.line_attr.display_cols(new_cols));
            cursor.col = insertion_column(position.col as u32, cols, row);
        }
    }
}

fn insertion_column(
    col: u32,
    cols: u32,
    row: Option<&Row>,
) -> u32 {
    // A full row can retain its insertion point in pending-wrap state.
    if col == cols && row.is_some_and(|row| row.printed_len() >= cols as usize) {
        col
    } else {
        col.min(cols.saturating_sub(1))
    }
}

fn reflow_command_blocks(
    blocks: &mut [CommandBlock],
    new_cols: u32,
    mut old_top: Option<usize>,
) -> (usize, Option<usize>) {
    let mut completed_rows = 0;
    let mut new_top = None;
    for block in blocks {
        let old_rows = command_block_rendered_rows_len(block);
        let row_here = old_top.filter(|&row| row <= old_rows);
        let mut positions: Vec<_> = row_here
            .filter(|&row| row < old_rows)
            .map(|row| grid::ReflowPosition { row, col: 0 })
            .into_iter()
            .collect();
        let image_start = positions.len();
        let ids = track_image_positions(&block.images, &mut positions);
        grid::reflow_rows(&mut block.grid, new_cols, &mut positions, usize::MAX);
        block.prompt_markers = command_block_prompt_markers(&block.grid);
        restore_image_positions(
            &block.grid,
            ids,
            &positions[image_start..],
            0,
            &mut block.images,
        );
        let new_rows = command_block_rendered_rows_len(block);
        if row_here.is_some() {
            let row = positions[..image_start]
                .first()
                .map_or(new_rows, |position| position.row);
            new_top = Some(completed_rows + row);
        }
        old_top = old_top.and_then(|row| row.checked_sub(old_rows + 1));
        completed_rows += new_rows + 1;
    }
    (completed_rows, new_top)
}

fn command_block_prompt_markers(grid: &Grid) -> Vec<(usize, Option<i32>)> {
    grid.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.prompt_start)
        .map(|(index, row)| (index, row.exit_status))
        .collect()
}

#[cfg(test)]
mod integration_tests {
    use config41::StatusLineMode;
    use font41::attrs::CellAttrs;
    use palette::Srgb;

    use super::StatusDisplayKind;
    use crate::MouseTracking;
    use crate::Terminal;
    use crate::color::ColorSource;
    use crate::selection::SelectionMode;
    use crate::selection::extend_selection;
    use crate::selection::start_selection;
    use crate::test_support::TestTerm;
    use crate::view;

    fn visible_text(term: &Terminal) -> String {
        let mut s = String::new();
        let rows = term.viewport.rows.min(term.active.grid.rows.len() as u32);
        for r in 0..rows {
            let row = view::visible_row(&term.active, &term.viewport, r).unwrap();
            for cell in &row.cells {
                s.push_str(cell);
            }
            s.push('\n');
        }
        s
    }

    fn visible_text_flat(term: &Terminal) -> String {
        visible_text(term).replace('\n', "")
    }

    #[test]
    fn resize_moves_cursor_with_wrapped_text_and_preserves_pending_wrap() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"abcdef");
        term.resize(3, 4);
        assert_eq!(term.cursor(), (1, 3));
        term.process(b"g");
        assert_eq!(term.cursor(), (2, 1));
        term.resize(8, 4);
        assert_eq!(term.cursor(), (0, 7));
        term.process(b"h");
        assert!(visible_row_text(&term, 0).starts_with("abcdefgh"));
    }

    #[test]
    fn resize_keeps_the_top_line_of_live_and_archived_scrollback() {
        let top_line = |term: &mut TestTerm| {
            crate::snapshot::snapshot_terminal(&mut term.inner).rows[0]
                .cells
                .concat()
        };
        for archived in [false, true] {
            let mut term = TestTerm::new(12, 3, 100, 16, 8);
            if archived {
                term.process(b"\x1b]133;A\x07$ cmd\x1b]133;B\x07\r\n\x1b]133;C\x07");
            }
            for line in 0..8 {
                term.process(format!("{line:02}abcdefgh\r\n").as_bytes());
            }
            if archived {
                term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
                assert_eq!(term.active.scrollback_blocks.len(), 1);
            }
            let top = if archived { 3 } else { 2 };
            let offset = super::rendered_scrollback_len(&term.active, &term.viewport) - top;
            term.set_viewport_offset(offset);
            assert!(top_line(&mut term).starts_with("02abcd"));
            term.resize(6, 3);
            assert_eq!(top_line(&mut term), "02abcd");
            term.resize(12, 3);
            assert!(top_line(&mut term).starts_with("02abcdefgh"));
            term.set_viewport_offset(0);
            term.resize(6, 3);
            assert_eq!(term.active.offset, 0);
        }
    }

    #[test]
    fn narrowing_distinguishes_a_printed_space_from_unused_cells() {
        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        term.process(b"abc ");
        term.resize(4, 3);
        term.process(b"X");
        assert_eq!(term.row_text(0), "abc ");
        assert_eq!(term.cell_char(1, 0), 'X');

        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        term.process(b"abc\x1b[1;5H");
        term.resize(4, 3);
        term.process(b"X");
        assert_eq!(term.row_text(0), "abcX");
    }

    #[test]
    fn line_edits_inside_margins_preserve_printed_spaces_across_resize() {
        for (text_row, edit, moved_row) in [(2, 'M', 1), (1, 'L', 2)] {
            let mut term = TestTerm::new(8, 4, 10, 16, 8);
            term.process(
                format!(
                    "\x1b[{text_row};1Habc \
                     \x1b[?69h\x1b[1;5s\x1b[1;1H\x1b[{edit}\x1b[?69l\x1b[{moved_row};5H"
                )
                .as_bytes(),
            );
            term.resize(4, 4);
            term.process(b"X");
            assert_eq!(term.row_text(moved_row - 1), "abc ");
            assert_eq!(term.cell_char(moved_row, 0), 'X');
        }
    }

    #[test]
    fn partial_scroll_in_a_tall_page_keeps_header_and_footer_fixed() {
        for scroll in [b"\x1b[2S".as_slice(), b"\x1b[S\x1b[S".as_slice()] {
            let mut term = TestTerm::new_80x24();
            term.allow_host_resize();
            term.process(b"\x1b[1 P\x1b[25tH\r\nA\r\nB\r\nC\r\nF\x1b[2;4r");
            term.process(scroll);
            for (row, expected) in ['H', 'C', ' ', ' ', 'F'].into_iter().enumerate() {
                assert_eq!(term.cell_char(row as u32, 0), expected);
            }
        }
    }

    #[test]
    fn soft_wrap_scrolls_only_the_partial_region_in_a_tall_page() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[1 P\x1b[25tH\r\nA\r\nB\r\nC\r\nF\x1b[2;4r\x1b[4;1H");
        term.process(&[b'C'; 80]);
        term.process(b"X");
        for (row, expected) in ['H', 'B', 'C', 'X', 'F'].into_iter().enumerate() {
            assert_eq!(term.cell_char(row as u32, 0), expected);
        }
    }

    #[test]
    fn soft_reset_disables_margin_and_replacement_modes_in_both_buffers() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[?69h\x1b[1;5s\x1b[?42h\x1b[?1049h\x1b[!p\x1b[?1049l");
        term.process(b"\x1b[?69$p\x1b[?42$p\x1b(Aabcdefgh#");
        assert_eq!(term.take_pending_output(), b"\x1b[?69;2$y\x1b[?42;2$y");
        assert_eq!(term.row_text(0), "abcdefgh# ");
    }

    #[test]
    fn shrinking_then_growing_does_not_add_space_before_a_wrapped_wide_glyph() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process("abcdefg\u{597d}".as_bytes());
        term.resize(6, 4);
        term.resize(10, 4);
        assert_eq!(term.row_text(0), "abcdefg\u{597d} ");
    }

    #[test]
    fn narrowing_wide_wraps_preserves_copy_find_and_printed_space_metadata() {
        use crate::view::SearchAction;

        for (cols, input, text, last_row) in [
            (6, "界界z", "界界z", 1),
            (
                8,
                "界\x1b[1m\x1b]8;;https://example.com\x07a \x1b]8;;\x07\x1b[0m界z",
                "界a 界z",
                2,
            ),
        ] {
            let mut term = TestTerm::new(cols, 4, 10, 16, 8);
            term.process(b"\x1b#6");
            term.process(input.as_bytes());
            let link = term.visible_row(0).links[3];
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append(text));
            assert_eq!(term.search.matches.len(), 1);

            term.resize(3, 4);
            let first = term.visible_row(0);
            assert_eq!(first.line_attr, super::row::LineAttr::DoubleWidth);
            assert_eq!(first.wrap_end, Some(2));
            assert_eq!(&first.cells[..2], &["界", ""]);
            assert_eq!(term.search.matches.len(), 1);
            let start =
                start_selection(&term.active, &term.viewport, 0, 0, SelectionMode::Char).unwrap();
            let selection = extend_selection(&start, &term.active, &term.viewport, 2, last_row);
            assert_eq!(
                crate::selection::selection_text(selection.as_ref(), &term.active).as_deref(),
                Some(text),
            );
            if last_row == 2 {
                let row = term.visible_row(1);
                assert_eq!(row.wrap_end, Some(2));
                assert_eq!(row.spaces[1], super::row::CellSpace::Printed);
                assert!(row.attrs[1].contains(CellAttrs::BOLD));
                assert!(link.is_some());
                assert_eq!(row.links[1], link);
            }

            term.resize(16, 4);
            assert!(visible_row_text(&term, 0).starts_with(text));
            assert_eq!(term.search.matches.len(), 1);
        }
    }

    #[test]
    fn a_sized_text_continuation_replaces_previously_printed_spaces() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[2;1Habc ");
        assert_eq!(
            term.visible_row(1).spaces[3],
            super::row::CellSpace::Printed
        );
        term.process(b"\x1b[1;4H\x1b]66;s=2:w=2;AB\x07");
        let row = term.visible_row(1);
        assert!(row.sized_text_at(3).is_some());
        assert_ne!(row.spaces[3], super::row::CellSpace::Printed);
    }

    #[test]
    fn reading_position_survives_output_and_command_archival() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ cmd\x1b]133;B\x07\r\n\x1b]133;C\x07one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let viewport_top = |term: &TestTerm| {
            crate::lifecycle_ops::rendered_view_top(&term.active, &term.viewport, 3)
        };
        term.set_viewport_offset(1);
        let reading_top = viewport_top(&term);
        term.process(b"\r\nsix");
        assert_eq!(viewport_top(&term), reading_top);
        term.process(b"\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ ");
        assert_eq!(viewport_top(&term), reading_top);
        assert_eq!(term.active.scrollback_blocks.len(), 1);

        term.set_viewport_offset(0);
        let live_top = viewport_top(&term);
        term.process(b"\r\nnew line");
        assert!(viewport_top(&term) > live_top);
        assert_eq!(term.active.offset, 0);
    }

    #[test]
    fn double_width_discards_hidden_cells_and_reflows_only_printed_text() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"abcd\x1b[1mefgh\x1b#6\x1b#5");
        assert_eq!(term.row_text(0), "abcd    ");
        assert!(
            term.visible_row(0).attributes()[4..]
                .iter()
                .all(CellAttrs::is_empty)
        );

        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b#6ABC DEF");
        assert_eq!(term.visible_row(0).wrap_end, Some(4));
        let selection =
            start_selection(&term.active, &term.viewport, 0, 0, SelectionMode::Char).unwrap();
        let selection = extend_selection(&selection, &term.active, &term.viewport, 2, 1);
        assert_eq!(
            crate::selection::selection_text(selection.as_ref(), &term.active).as_deref(),
            Some("ABC DEF")
        );
        term.resize(10, 4);
        assert_eq!(&term.row_text(0)[..5], "ABC D");
        assert!(term.row_text(1).starts_with("EF"));
    }

    #[test]
    fn rectangle_coordinates_default_clip_and_address_the_active_page() {
        let mut term = TestTerm::new(3, 3, 10, 16, 8);
        term.process(b"\x1b[88;1;1;3;3$x\x1b[2;2;0;0$z\x1b[99;99;99;99$z");
        assert_eq!(term.row_text(0), "XXX");
        assert_eq!(term.row_text(1), "X  ");
        assert_eq!(term.row_text(2), "X  ");
        term.process(b"\x1b[89;99;99;99;99$x\x1b[2;2;;;1$r");
        assert_eq!(term.row_text(2), "X Y");
        assert!(term.visible_row(2).attrs[2].contains(CellAttrs::BOLD));

        let mut term = TestTerm::new(5, 36, 10, 16, 8);
        term.allow_host_resize();
        term.process(b"\x1b[2 P\x1b[72t\x1b[88;37;1;37;1$x");
        assert_eq!(term.cell_char(35, 0), ' ');
        term.process(b"\x1b[36;1H\n");
        assert_eq!(term.cell_char(35, 0), 'X');
        term.process(b"\x1b[1V\x1b[37;1;37;1;2;10;1;1$v");
        assert_eq!(term.cell_char(9, 0), 'X');
        term.process(b"\x1bc");
        assert_eq!(term.total_rows(), 36);
        assert!(term.effects.resize_request.is_none());
    }

    #[test]
    fn invalid_vertical_margins_preserve_the_region_and_pending_wrap() {
        let mut term = TestTerm::new(4, 5, 10, 16, 8);
        term.process(b"\x1b[2;4r\x1b[2;1Habcd\x1b[3;3r\x1b[4;2r");
        assert_eq!(term.scroll_region(), (1, 3));
        assert_eq!(term.cursor(), (1, 4));
        term.process(b"X");
        assert_eq!(term.cell_char(2, 0), 'X');
    }

    #[test]
    fn autowrap_reenable_overwrites_the_rightmost_cell() {
        let mut term = TestTerm::new(10, 3, 10, 16, 8);
        term.process(b"\x1b[?7labcdefghijX\x1b[?7hY");
        assert_eq!(term.row_text(0), "abcdefghiY");
        assert_eq!(term.cursor(), (0, 10));
        assert!(!term.visible_row(0).wrapped);
    }

    #[test]
    fn autowrap_modes_preserve_combining_and_normal_pending_wrap() {
        let mut term = TestTerm::new(10, 3, 10, 16, 8);
        term.process("\x1b[?7labcdefghijX\u{0301}".as_bytes());
        assert_eq!(term.visible_row(0).cells[9], "X\u{0301}");
        term.process("\x1b[?7hY\x1b[?7h\u{0301}Z".as_bytes());
        assert_eq!(term.visible_row(0).cells[9], "Y\u{0301}");
        assert!(term.visible_row(0).wrapped);
        assert_eq!(term.cell_char(1, 0), 'Z');
    }

    #[test]
    fn cursor_restore_and_rectangle_fill_obey_the_active_modes() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process(b"\x1b7\x1b[?7l\x1b8ABCDE");
        assert_eq!(term.row_text(0), "ABCD");
        assert_eq!(term.cell_char(1, 0), 'E');

        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process(b"\x1b(0q\x1b[113;1;2;1;2$x");
        assert_eq!(term.cell_char(0, 0), '\u{2500}');
        assert_eq!(term.cell_char(0, 1), '\u{2500}');
        assert_eq!(term.cursor(), (0, 1));
        term.process(b"\x1b[2;4r\x1b[?6h\x1b[1;41m\x1b8q");
        assert!(!term.active.origin_mode);
        assert_eq!(term.cell_char(0, 0), 'q');
        assert!(term.visible_row(0).attrs[0].is_empty());
        assert_eq!(term.visible_row(0).bg[0], term.palette.bg);
    }

    #[test]
    fn resize_tracks_the_cursor_with_text_below_it() {
        let mut term = TestTerm::new(8, 5, 10, 16, 8);
        term.process(b"abcdefgh\r\n12345678\r\nzz\x1b[1;5H");
        term.resize(4, 5);
        assert_eq!(term.cursor(), (1, 0));
        term.process(b"X");
        assert_eq!(visible_row_text(&term, 1), "Xfgh");
        assert_eq!(visible_row_text(&term, 2), "1234");
    }

    #[test]
    fn resize_tracks_the_cursor_after_trimming_scrollback() {
        let mut term = TestTerm::new(6, 2, 1, 16, 8);
        term.process(b"abcdefghijklmnop");
        term.resize(3, 2);
        assert_eq!(term.cursor(), (1, 1));
        term.process(b"q");
        assert_eq!(visible_row_text(&term, 1), "pq ");
    }

    #[test]
    fn resize_keeps_wide_glyphs_together_at_wrap_boundaries() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process("a界語z".as_bytes());
        term.resize(2, 4);
        assert_eq!(visible_row_text(&term, 0), "a ");
        assert_eq!(term.visible_row(1).cells(), &["界", ""]);
        assert_eq!(term.visible_row(2).cells(), &["語", ""]);
        assert_eq!(term.cursor(), (3, 1));

        term.resize(3, 4);
        assert_eq!(term.visible_row(0).cells(), &["a", "界", ""]);
        assert_eq!(term.visible_row(1).cells(), &["語", "", "z"]);
        assert_eq!(term.cursor(), (1, 3));

        term.resize(1, 5);
        assert_eq!(visible_row_text(&term, 1), "界");
        assert_eq!(visible_row_text(&term, 2), "語");
        assert_eq!(visible_row_text(&term, 3), "z");
    }

    #[test]
    fn widening_does_not_pull_half_a_glyph_onto_the_previous_row() {
        let mut term = TestTerm::new(3, 4, 10, 16, 8);
        term.process("abc界z".as_bytes());
        term.resize(4, 4);
        assert_eq!(term.visible_row(0).cells(), &["a", "b", "c", " "]);
        assert_eq!(term.visible_row(1).cells(), &["界", "", "z", " "]);
        assert_eq!(term.cursor(), (1, 3));
    }

    #[test]
    fn widening_restores_a_clipped_wide_cell_and_its_insertion_point() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process("A\u{754c}".as_bytes());
        term.resize(1, 4);
        term.resize(4, 4);
        term.process(b"B");
        assert_eq!(term.visible_row(0).cells(), &["A", "\u{754c}", "", "B"]);
    }

    #[test]
    fn resizing_with_erase_color_keeps_visible_lines_and_full_scrollback() {
        for scrollback in [0, 1] {
            let mut term = TestTerm::new(4, 2, scrollback, 16, 8);
            if scrollback != 0 {
                term.process(b"log\r\n");
            }
            term.process(b"old\r\nnow\x1b[41m");
            term.resize(8, 2);
            assert_ne!(term.visible_row(0).bg[3], term.visible_row(0).bg[4]);
            term.process(b"\x1b[0m");
            term.resize(4, 2);

            assert_eq!(visible_row_text(&term, 0), "old ");
            assert_eq!(visible_row_text(&term, 1), "now ");
            if scrollback != 0 {
                assert_eq!(term.active.grid.rows[0].cells(), &["l", "o", "g", " "]);
            }
        }
    }

    #[test]
    fn resizing_multiline_text_keeps_styled_spaces_and_pending_wrap() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[42m  \x1b[0m");
        let green = term.visible_row(0).bg[2];
        term.resize(4, 4);
        assert_eq!(term.visible_row(0).bg[2..], [green, green]);
        term.process(b"X");
        assert_eq!(term.visible_row(0).cells()[3], " ");
        assert_eq!(term.visible_row(1).cells()[2], "X");
    }

    #[test]
    fn resize_tracks_the_cursor_after_a_multiline_text_block() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"abc\x1b]66;s=2;A\x07");
        term.resize(4, 4);
        assert_eq!(term.visible_row(1).sized_text()[0].columns(), 0..2);
        assert_eq!(term.cursor(), (1, 2));
        term.process(b"x");
        assert_eq!(term.visible_row(1).cells()[2], "x");
    }

    fn status_line_text(term: &Terminal) -> Option<String> {
        view::status_line_row(&term.active).map(|row| row.cells.concat())
    }

    fn visible_row_text(
        term: &TestTerm,
        row: u32,
    ) -> String {
        term.visible_row(row).cells.concat()
    }

    fn grid_row_text(
        term: &TestTerm,
        row: usize,
    ) -> String {
        term.active.grid.rows[row]
            .cells
            .iter()
            .map(|cell| cell.as_str())
            .collect()
    }

    fn run_command_block(
        term: &mut TestTerm,
        label: &str,
        output_lines: u32,
    ) {
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        term.process(label.as_bytes());
        term.process(b"\r\n\x1b]133;C\x07");
        for line in 0..output_lines {
            term.process(format!("{label}-out{line}\r\n").as_bytes());
        }
        term.process(b"\x1b]133;D;0\x07");
    }

    fn retained_rows(term: &TestTerm) -> usize {
        super::retained_budget_rows(&term.active, &term.viewport)
    }

    /// Rows the oldest retained block would take with it, which is how far
    /// retention is allowed to run past the budget: the block is only evicted
    /// once the rows behind it fill the budget on their own.
    fn oldest_block_rows(term: &TestTerm) -> usize {
        term.active
            .scrollback_blocks
            .first()
            .map_or(0, |block| super::command_block_rendered_rows_len(block) + 1)
    }

    #[test]
    fn completed_command_blocks_are_evicted_to_respect_the_scrollback_limit() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        let budget = term.viewport.rows as usize + 12;

        for command in 0..40 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
            let ceiling = budget + oldest_block_rows(&term);
            assert!(
                retained_rows(&term) <= ceiling,
                "retained {} rows against a ceiling of {ceiling} after command {command}",
                retained_rows(&term)
            );
        }

        assert!(!term.active.scrollback_blocks.is_empty());
        assert!(term.active.rendered_row_base > 0);
    }

    #[test]
    fn eviction_stops_while_the_budget_still_has_room() {
        let mut term = TestTerm::new(20, 4, 200, 16, 8);
        for command in 0..20 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }
        let history = retained_rows(&term);

        // Shrink the budget to well under the history the session built up.
        // Blocks go whole, so retention lands somewhere in [budget, budget +
        // oldest block] -- what it must not do is keep evicting past the
        // budget and hand back a document shorter than the user asked for.
        let budget = term.viewport.rows as usize + 12;
        term.set_scrollback_policy(12);

        assert!(history > budget, "test needs more history than the budget");
        assert!(
            retained_rows(&term) >= budget,
            "retained only {} rows of a {budget} row budget",
            retained_rows(&term)
        );
        assert!(retained_rows(&term) <= budget + oldest_block_rows(&term));
    }

    /// A command whose output fills the budget on its own used to take the
    /// whole document with it: the next prompt closed it into a block, the
    /// block plus the fresh grid sat one row over budget, and evicting whole
    /// blocks then left a screen with nothing to scroll back through.
    #[test]
    fn a_command_that_fills_the_budget_still_leaves_scrollback_behind() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        for command in 0..5 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }

        run_command_block(&mut term, "$long", 200);
        // The shell draws its next prompt, closing the long command's block.
        term.process(b"\x1b]133;A\x07$next\x1b]133;B\x07");

        let viewport = term.inner.viewport;
        assert!(
            super::rendered_scrollback_len(&term.inner.active, &viewport) > 0,
            "the long command's output should still be reachable by scrolling"
        );
    }

    #[test]
    fn dec_page_transitions_do_not_charge_page_storage_to_scrollback() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        term.allow_host_resize();
        for command in 0..5 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }
        term.process(
            b"\x1b]133;A\x07$next\x1b]133;B\x07\r\n\x1b]133;C\x07next\r\nmore\r\nlast\r\n",
        );
        let history = term.active.scrollback_blocks.len();
        let base = term.active.rendered_row_base;
        let rows = retained_rows(&term);
        let live_rows = term.active.grid.rows.len();
        let budget = term.viewport.rows as usize + 12;
        assert!(history > 0);
        assert!(live_rows > term.viewport.rows as usize);

        for sequence in [b"\x1b[1U".as_slice(), b"\x1b[25t", b"\x1b[1V", b"\x1b[1U"] {
            term.process(sequence);
            assert!(term.active.grid.rows.len() > budget);
            assert_eq!(term.active.scrollback_blocks.len(), history);
            assert_eq!(term.active.rendered_row_base, base);
            assert_eq!(retained_rows(&term), rows);
        }

        term.process(b"\x1b[!p");
        assert!(term.active.page_memory.is_none());
        assert_eq!(term.active.grid.rows.len(), live_rows);
        assert_eq!(term.active.scrollback_blocks.len(), history);
        assert_eq!(retained_rows(&term), rows);
    }

    #[test]
    fn a_single_long_command_evicts_older_blocks_as_it_grows() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        let budget = term.viewport.rows as usize + 12;
        for command in 0..5 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }
        assert!(!term.active.scrollback_blocks.is_empty());

        term.process(b"\x1b]133;A\x07$long\x1b]133;B\x07\r\n\x1b]133;C\x07");
        for line in 0..200 {
            term.process(format!("long-out{line}\r\n").as_bytes());
        }

        assert!(
            term.active.scrollback_blocks.is_empty(),
            "a command that fills the whole budget should push every older block out"
        );
        assert!(retained_rows(&term) <= budget);
    }

    #[test]
    fn evicting_blocks_keeps_surviving_rendered_row_identities_stable() {
        let mut term = TestTerm::new(20, 4, 40, 16, 8);
        for command in 0..6 {
            run_command_block(&mut term, &format!("$cmd{command}"), 2);
        }

        let commands_by_rendered_row = |term: &TestTerm| {
            crate::prompt::command_block_document(&term.active, &term.metadata.command_metas)
                .blocks
                .into_iter()
                .map(|block| {
                    (
                        block.prompt.rendered_row,
                        block.command.map(|command| command.text),
                    )
                })
                .collect::<Vec<_>>()
        };
        let before = commands_by_rendered_row(&term);
        assert!(before.len() > 3);
        assert!(before.iter().all(|(_, command)| command.is_some()));

        // Shrinking the budget evicts the oldest blocks. Every block that
        // survives has to keep the rendered row it already had, because
        // selections and search spans are holding those numbers.
        term.set_scrollback_policy(6);

        assert!(term.active.rendered_row_base > 0);
        let after = commands_by_rendered_row(&term);
        assert!(
            after.len() < before.len(),
            "expected the shrunk budget to evict blocks"
        );
        assert!(after.len() > 1, "expected some blocks to survive");
        for (rendered_row, command) in &after {
            assert_eq!(
                before
                    .iter()
                    .find(|(row, _)| row == rendered_row)
                    .map(|(_, command)| command),
                Some(command),
                "rendered row {rendered_row} changed identity across eviction"
            );
        }
    }

    #[test]
    fn alt_screen_1049_hides_primary_and_restores() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"hello");
        term.process(b"\x1b[?1049h");

        assert!(term.on_alt_screen);
        assert_eq!(term.active.cursor.row, 0);
        assert_eq!(term.active.cursor.col, 0);
        assert!(
            !visible_text(&term).contains("hello"),
            "alt screen should be blank, got {:?}",
            visible_text(&term)
        );

        term.process(b"WORLD");
        assert!(visible_text(&term).contains("WORLD"));

        term.process(b"\x1b[?1049l");

        assert!(!term.on_alt_screen);
        assert!(visible_text(&term).contains("hello"));
        assert_eq!(term.active.cursor.col, 5);
        assert_eq!(term.active.cursor.row, 0);
    }

    #[test]
    fn alt_screen_1049_reset_on_primary_keeps_current_cursor() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"before\x1b[?1049hALT\x1b[?1049l-after\x1b[?1049l!");
        assert!(!term.on_alt_screen);
        assert_eq!(term.row_text(0).trim_end(), "before-after!");
    }

    #[test]
    fn screen_switch_clears_selection() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"primary");
        term.selection = start_selection(&term.active, &term.viewport, 0, 0, SelectionMode::Char);
        term.selection = extend_selection(
            term.selection.as_ref().unwrap(),
            &term.active,
            &term.viewport,
            6,
            0,
        );

        term.process(b"\x1b[?1049h");

        assert!(term.on_alt_screen);
        assert!(term.selection.is_none());

        term.process(b"alt");
        term.selection = start_selection(&term.active, &term.viewport, 0, 0, SelectionMode::Char);
        term.selection = extend_selection(
            term.selection.as_ref().unwrap(),
            &term.active,
            &term.viewport,
            2,
            0,
        );
        assert!(term.has_selection());

        term.process(b"\x1b[?1049l");

        assert!(!term.on_alt_screen);
        assert!(term.selection.is_none());
    }

    #[test]
    fn decssdt_uses_one_physical_row_for_status_line() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);

        assert_eq!(term.viewport.rows, 4);
        assert_eq!(term.total_rows(), 4);

        term.process(b"\x1b[2$~");

        assert!(term.status_line_visible());
        assert_eq!(term.viewport.rows, 3);
        assert_eq!(term.total_rows(), 4);

        term.process(b"\x1b[0$~");

        assert!(!term.status_line_visible());
        assert_eq!(term.viewport.rows, 4);
        assert_eq!(term.total_rows(), 4);
    }

    #[test]
    fn decssdt_keeps_the_only_row_available_for_main_output() {
        let mut term = TestTerm::new(8, 1, 100, 16, 8);

        term.process(b"\x1b[2$~\x1b[1$}status\x1b[0$}main");

        assert!(!term.status_line_visible());
        assert_eq!(term.total_rows(), 1);
        assert_eq!(term.viewport.rows, 1);
        assert!(visible_text(&term).contains("main"));

        term.allow_host_resize();
        term.process(b"\x1b[24*|");

        assert!(term.status_line_visible());
        assert_eq!(term.viewport.rows, 24);
        assert_eq!(term.total_rows(), 25);
        assert_eq!(status_line_text(&term).unwrap().trim_end(), "status");
    }

    #[test]
    fn resizing_to_one_row_hides_status_content_on_both_screens() {
        let mut term = TestTerm::new(8, 2, 100, 16, 8);
        term.process(b"\x1b[2$~\x1b[1$}primary");
        term.process(b"\x1b[0$}\x1b[?47h\x1b[2$~\x1b[1$}alt");

        term.resize(9, 1);
        term.process(b"!");
        let snapshot = crate::snapshot::snapshot_terminal(&mut term);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.cursor, None);
        assert!(!snapshot.rows[0].cells.concat().contains('!'));

        term.process(b"\x1b[0$}main");
        let snapshot = crate::snapshot::snapshot_terminal(&mut term);
        assert!(snapshot.rows[0].cells.concat().contains("main"));

        term.process(b"\x1b[?47l");
        assert!(!term.status_line_visible());
        assert_eq!(term.total_rows(), 1);
        assert_eq!(term.viewport.rows, 1);

        term.resize(9, 2);
        assert_eq!(status_line_text(&term).unwrap().trim_end(), "primary");
        term.process(b"\x1b[?47h");
        assert_eq!(status_line_text(&term).unwrap().trim_end(), "alt!");
        assert_eq!(term.total_rows(), 2);
    }

    #[test]
    fn startup_indicator_preserves_the_main_row() {
        let mut term = Terminal::new(
            8,
            0,
            100,
            StatusLineMode::Indicator,
            Default::default(),
            Default::default(),
            16,
            8,
            Default::default(),
        );

        assert_eq!(term.viewport.rows, 1);
        assert!(!view::status_line_visible(&term.active));
        term.resize(8, 2);
        assert_eq!(term.viewport.rows, 1);
        assert!(view::status_line_visible(&term.active));
        term.resize(8, 0);
        assert_eq!(term.viewport.rows, 1);
        assert!(!view::status_line_visible(&term.active));
    }

    #[test]
    fn decsasd_routes_printing_to_host_writable_status_line() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);

        term.process(b"\x1b[2$~");
        term.process(b"\x1b[1$}");
        term.process(b"STATUS");
        term.process(b"\x1b[0$}");
        term.process(b"main");

        assert_eq!(status_line_text(&term).unwrap().trim_end(), "STATUS");
        assert!(visible_text(&term).contains("main"));
        assert!(!visible_text(&term).contains("STATUS"));
    }

    #[test]
    fn visible_screen_tracks_live_bottom_after_scrollback_growth() {
        let mut term = TestTerm::new(8, 2, 100, 16, 8);
        term.process(b"111111112222222233333333");
        let text = visible_text(&term);
        assert!(
            text.contains("22222222"),
            "visible text should include the second wrapped row: {text:?}"
        );
        assert!(
            text.contains("33333333"),
            "visible text should include the live bottom row: {text:?}"
        );
    }

    #[test]
    fn resize_taller_does_not_pad_short_history() {
        let mut term = TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"abc\r\ndef");

        term.resize(5, 5);

        assert_eq!(term.active.grid.rows.len(), 2);
        assert_eq!(term.active.grid.rows[0].cells.concat(), "abc  ");
        assert_eq!(term.active.grid.rows[1].cells.concat(), "def  ");
        assert_eq!(term.active.cursor.row, 1);
        assert_eq!(term.active.cursor.col, 3);
    }

    #[test]
    fn stationary_physical_image_extends_a_compact_block_without_moving_the_cursor() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for image in [
            "\x1b_Ga=T,f=32,s=1,v=1,r=3,C=1,q=2;/wAA/w==\x1b\\".to_string(),
            format!("\x1b]1337;File=inline=1;doNotMoveCursor=1;width=48px;height=48px:{PNG}\x07"),
        ] {
            let mut term = TestTerm::new(10, 8, 100, 16, 8);
            term.process(b"old\x1b]133;A\x07>");
            assert_eq!(term.active.grid.rows.len(), 1);
            let cursor = term.cursor();
            term.process(image.as_bytes());
            assert_eq!(term.cursor(), cursor);
            assert_eq!(term.active.grid.rows.len(), 1);

            let snap = crate::snapshot::snapshot_terminal(&mut term);
            assert_eq!(snap.cursor, Some((2, 1)));
            assert_eq!(snap.rows.len(), 5);
            assert_eq!(&snap.rows[2].cells[0], ">");
            assert!(
                snap.rows[3..]
                    .iter()
                    .all(|row| row.cells.iter().all(|cell| cell == " "))
            );
            assert_eq!(
                view::cursor_viewport_row(&term.active, &term.viewport, false),
                5
            );
            let image = compact_block_images(&term).pop().unwrap();
            assert_eq!((image.screen_row, image.display_height), (2, 48));
            assert_eq!(image.clip_bottom_row, None);

            term.process(b"\r\x1b]133;A\x07next");
            let block = term.active.scrollback_blocks.last().unwrap();
            assert_eq!(block.grid.rows.len(), 3);
            assert_eq!(block.images.len(), 1);
            assert_eq!(term.cursor(), (0, 4));
        }
    }

    #[test]
    fn virtual_kitty_descendants_extend_a_compact_block_without_allocating_grid_rows() {
        let mut term = TestTerm::new(10, 8, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07>");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=42,Q=11,V=1,q=2;AP8A/w==\x1b\\");
        term.process(
            b"\x1b_Ga=T,f=32,s=2,v=1,i=9,P=8,Q=12,H=2,V=1,r=3,x=1,w=1,q=2;AP8A/wAA//8=\x1b\\",
        );
        assert_eq!(crate::snapshot::snapshot_terminal(&mut term).rows.len(), 3);
        assert!(compact_block_images(&term).is_empty());

        term.process("\x1b[38;5;42;58;5;11m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        let snap = crate::snapshot::snapshot_terminal(&mut term);
        assert_eq!(term.active.grid.rows.len(), 1);
        assert_eq!(term.cursor(), (0, 2));
        assert_eq!(snap.cursor, Some((2, 2)));
        assert_eq!(snap.rows.len(), 7);
        assert_eq!(term.host_mouse_row_at_viewport_row(1), None);
        assert_eq!(term.host_mouse_row_at_viewport_row(3), Some(0));
        let grandchild = compact_block_images(&term)
            .into_iter()
            .find(|image| image.kitty_image_id == Some(9))
            .unwrap();
        assert_eq!((grandchild.screen_row, grandchild.screen_col), (4, 3));
        assert_eq!((grandchild.image.width, grandchild.display_height), (1, 48));

        term.process(b"\x1b[1;2H\x1b[X");
        assert_eq!(crate::snapshot::snapshot_terminal(&mut term).rows.len(), 3);
        assert!(compact_block_images(&term).is_empty());
        assert_eq!(term.active.grid.rows.len(), 1);
    }

    #[test]
    fn virtual_kitty_child_layout_uses_fitted_pixels_and_clips_negative_anchors() {
        let mut term = TestTerm::new(10, 8, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process("\x1b[38;5;42;58;5;11m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        term.process(
            b"\x1b_Ga=T,f=32,s=2,v=1,i=8,p=12,P=42,Q=11,V=1,c=1,r=6,x=1,w=1,q=2;AP8A/wAA//8=\x1b\\",
        );
        assert_eq!(crate::snapshot::snapshot_terminal(&mut term).rows.len(), 5);
        assert!(compact_block_images(&term).iter().any(|image| {
            image.kitty_image_id == Some(8) && image.screen_row == 1 && image.display_height == 8
        }));

        term.process(b"\x1b_Ga=p,i=8,p=12,P=42,Q=11,V=-5,c=1,r=6,x=1,w=1,q=2\x1b\\");
        assert_eq!(crate::snapshot::snapshot_terminal(&mut term).rows.len(), 1);
        assert!(
            compact_block_images(&term)
                .iter()
                .all(|image| image.kitty_image_id != Some(8))
        );
    }

    #[test]
    fn archived_kitty_placeholders_extend_the_live_layout_without_padding_history() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process("\x1b[38;5;42;58;5;11m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07next");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,Q=11,V=3,H=15,r=20,q=2;AP8A/w==\x1b\\");
        assert_eq!(crate::snapshot::snapshot_terminal(&mut term).rows.len(), 3);

        term.process(b"\x1b_Ga=p,i=8,p=2,P=42,Q=11,V=3,H=1,r=20,q=2\x1b\\");
        let snap = crate::snapshot::snapshot_terminal(&mut term);
        assert_eq!(snap.rows.len(), 5);
        assert_eq!(snap.cursor, Some((0, 4)));
        assert_eq!(term.active.completed_block_rows, 2);
        assert_eq!(term.active.grid.rows.len(), 1);
        assert_eq!(view::rendered_rows_len(&term.active, &term.viewport), 7);
        assert!(compact_block_images(&term).iter().any(|image| {
            image.kitty_image_id == Some(8) && image.screen_row == 1 && image.screen_col == 1
        }));

        term.process(b"\x1b]133;A\x07new");
        assert_eq!(term.active.scrollback_blocks[0].grid.rows.len(), 1);
        assert_eq!(term.active.scrollback_blocks[1].grid.rows.len(), 1);
        assert_eq!(term.active.grid.rows.len(), 1);
        term.process(b"\x1b_Ga=d,d=i,i=42,p=11,q=2\x1b\\");
        assert_eq!(view::rendered_rows_len(&term.active, &term.viewport), 5);
        assert!(compact_block_images(&term).is_empty());
    }

    #[test]
    fn oversized_stationary_image_is_bounded_when_an_image_only_block_is_archived() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,r=20,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.cursor(), (0, 0));
        assert_eq!(
            super::active_block_rendered_rows_len_for_viewport(&term.active, &term.viewport),
            4
        );

        term.process(b"\x1b]133;A\x07next");
        let block = term.active.scrollback_blocks.last().unwrap();
        assert_eq!(block.grid.rows.len(), 4);
        assert_eq!(block.images.len(), 1);
        assert_eq!(term.active.completed_block_rows, 5);
        assert_eq!(term.active.grid.rows.len(), 1);
        assert_eq!(term.cursor(), (0, 4));

        let image = compact_block_images(&term).pop().unwrap();
        assert_eq!(image.screen_row, -2);
        assert_eq!(image.display_height, 320);
        assert_eq!(image.clip_bottom_row, Some(2));

        let viewport = term.viewport;
        assert_eq!(view::scroll_viewport_up(&mut term.active, &viewport, 2), 2);
        let image = compact_block_images(&term).pop().unwrap();
        assert_eq!(image.screen_row, 0);
        assert_eq!(image.clip_bottom_row, Some(4));
    }

    #[test]
    fn stationary_images_preserve_the_reading_position_while_growing_and_shrinking() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"zero\r\none\r\ntwo\r\nthree\x1b]133;A\x07next");
        let viewport = term.viewport;
        assert_eq!(view::scroll_viewport_up(&mut term.active, &viewport, 1), 1);
        let top = crate::lifecycle_ops::rendered_view_top(&term.active, &viewport, 4);

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=99,r=4,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.active.offset, 4);
        assert_eq!(
            crate::lifecycle_ops::rendered_view_top(&term.active, &viewport, 4),
            top
        );

        term.process(b"\x1b_Ga=d,d=i,i=99,q=2\x1b\\");
        assert_eq!(term.active.offset, 1);
        assert_eq!(
            crate::lifecycle_ops::rendered_view_top(&term.active, &viewport, 4),
            top
        );
    }

    fn compact_block_images(term: &TestTerm) -> Vec<crate::VisibleImage> {
        view::visible_images(
            &term.active,
            &term.viewport,
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            &term.palette,
            std::time::Instant::now(),
        )
        .collect()
    }

    #[test]
    fn processing_bottom_aligns_short_history_after_trim_without_padding_state() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.active.grid.rows.truncate(2);
        term.active.grid.rows[0].cells[0] = smol_str::SmolStr::new_inline("A");
        term.active.grid.rows[1].cells[0] = smol_str::SmolStr::new_inline("B");
        term.active.cursor.row = 1;

        term.process(b"\x1b[3J");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "A    ");
        assert_eq!(visible_row_text(&term, 1), "B    ");
        assert_eq!(term.active.cursor.row, 1);
    }

    #[test]
    fn processing_saved_line_trim_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");
        term.process(b"\n");
        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 1);

        term.process(b"\x1b[3J");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        let viewport = term.viewport;
        let scrolled = view::scroll_viewport_up(&mut term.active, &viewport, viewport.rows);
        assert_eq!(scrolled, 0);
    }

    #[test]
    fn processing_terminfo_clear_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");
        term.process(b"\n");

        term.process(b"\x1b[H\x1b[2J\x1b[3J");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        assert_eq!(term.active.cursor.row, 0);
    }

    #[test]
    fn processing_powershell_clear_recording_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(24, 4, 100, 16, 8);
        term.process(
            b"old one\nold two\nold three\nold four\nold five\nold six\nold seven\nold eight\n",
        );
        assert!(term.active.grid.scrollback_len(&term.viewport) > 0);

        term.process(
            b"\x1b]133;C\x07\x1b[?1l\x1b[H\x1b[2J\x1b[3J\x1b[?1h\x1b=\
              \x1b]0;\x07\x1b[6n\x1b]133;A\x07PS> \x1b]133;B\x07\x1b[?1h\x1b[6n",
        );

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        let viewport = term.viewport;
        let scrolled = view::scroll_viewport_up(&mut term.active, &viewport, viewport.rows);
        assert_eq!(scrolled, 0);
        view::reset_viewport(&mut term.active);
        assert_eq!(visible_row_text(&term, 0), "PS>                     ");
        assert_eq!(visible_row_text(&term, 3), "                        ");
        assert_eq!(term.active.cursor.row, 0);
    }

    #[test]
    fn processing_clear_allows_future_cursor_row_writes_without_padding() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"old one\nold two\nold three\nold four\nold five\nold six\n");

        term.process(b"\x1b[H\x1b[2J\x1b[3J\x1b[4;1HBOT");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "     ");
        assert_eq!(visible_row_text(&term, 1), "     ");
        assert_eq!(visible_row_text(&term, 2), "     ");
        assert_eq!(visible_row_text(&term, 3), "BOT  ");
        assert_eq!(term.active.cursor.row, 3);
    }

    #[test]
    fn processing_app_mode_clear_preserves_top_origin_rows() {
        let mut term = TestTerm::new(10, 6, 100, 16, 8);
        term.process(b"old one\nold two\nold three\nold four\nold five\nold six\n");

        term.process(b"\x1b[?1h\x1b=\x1b[?25l\x1b[H\x1b[2Jtop\r\nTasks");

        assert!(term.active.grid.scrollback_len(&term.viewport) < term.viewport.rows);
        assert_eq!(visible_row_text(&term, 0), "top       ");
        assert_eq!(visible_row_text(&term, 1), "Tasks     ");
        assert_eq!(visible_row_text(&term, 2), "          ");
        assert_eq!(visible_row_text(&term, 5), "          ");
    }

    #[test]
    fn processing_visible_only_clear_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);

        term.process(b"\x1b[H\x1b[2J");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        assert_eq!(term.active.cursor.row, 0);
    }

    #[test]
    fn processing_does_not_pad_short_alt_screen_history() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        term.active.grid.rows.truncate(2);
        term.active.grid.rows[0].cells[0] = smol_str::SmolStr::new_inline("A");
        term.active.grid.rows[1].cells[0] = smol_str::SmolStr::new_inline("B");
        term.active.cursor.row = 1;

        term.process(b"\x1b[3J");

        assert_eq!(term.active.grid.rows.len(), 2);
        assert_eq!(grid_row_text(&term, 0), "A    ");
        assert_eq!(grid_row_text(&term, 1), "B    ");
        assert_eq!(term.active.cursor.row, 1);
    }

    #[test]
    fn csi_horizontal_edits_after_resize() {
        let cases: &[(&[u8], &str, &str)] = &[
            (b"\x1b[1 @", "BCDE ", "GHIJ "),
            (b"\x1b[1 A", " ABCD", " FGHI"),
            (b"\x1b[1'}", " ABCD", " FGHI"),
            (b"\x1b[1'~", "BCDE ", "GHIJ "),
        ];
        for &(command, first, second) in cases {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ");
            term.resize(5, 5);
            term.process(b"\x1b[H");
            term.process(command);

            assert_eq!(visible_row_text(&term, 0), first, "{command:?}");
            assert_eq!(visible_row_text(&term, 1), second, "{command:?}");
            assert_eq!(visible_row_text(&term, 4), "     ", "{command:?}");
            assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        }
    }

    #[test]
    fn csi_line_edits_with_horizontal_margins_after_resize() {
        let cases: &[(&[u8], [&str; 3])] = &[
            (b"\x1b[M", ["AGHIE", "F   J", "     "]),
            (b"\x1b[L", ["A   E", "FBCDJ", " GHI "]),
            (b"\x1b[5M", ["A   E", "F   J", "     "]),
        ];
        for &(command, expected_rows) in cases {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ");
            term.resize(5, 5);
            term.process(b"\x1b[?69h\x1b[2;4s\x1b[1;2H");
            term.process(command);

            for (row, expected) in expected_rows.into_iter().enumerate() {
                assert_eq!(visible_row_text(&term, row as u32), expected, "{command:?}");
            }
            assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        }
    }

    #[test]
    fn csi_line_edits_with_horizontal_margins_use_active_page() {
        let mut term = TestTerm::new(5, 5, 100, 16, 8);
        term.process(b"12345\x1b[1UABCDE\r\nFGHIJ");
        term.process(b"\x1b[?69h\x1b[2;4s\x1b[1;2H\x1b[M");

        assert_eq!(visible_row_text(&term, 0), "AGHIE");
        assert_eq!(visible_row_text(&term, 1), "F   J");

        term.process(b"\x1b[1V");
        assert_eq!(visible_row_text(&term, 0), "12345");
    }

    #[test]
    fn csi_line_edits_ignore_a_cursor_outside_the_horizontal_margins() {
        for command in [b"\x1b[L", b"\x1b[M"] {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ\x1b[?69h\x1b[2;4s\x1b[1;1H");
            term.process(command);
            assert_eq!(visible_row_text(&term, 0), "ABCDE");
            assert_eq!(visible_row_text(&term, 1), "FGHIJ");
        }
    }

    #[test]
    fn rectangles_and_relative_tabs_use_the_current_origin() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[2;4r\x1b[?6h");
        term.process(b"\x1b[65;1;1;1;1$x\x1b[1;1;1;1;1;2;2;1$v");
        assert_eq!(visible_row_text(&term, 0), "          ");
        assert_eq!(visible_row_text(&term, 1), "  A       ");
        assert_eq!(visible_row_text(&term, 2), "   A      ");
        term.process(b"\x1b[H\tT");
        assert_eq!(visible_row_text(&term, 1), "  A  T    ");
        term.process(b"\x1b[H\x08B");
        assert_eq!(visible_row_text(&term, 1), "  B  T    ");
        term.process(b"\x1b[H\x1b[2IZ\x1b[2ZX");
        assert_eq!(visible_row_text(&term, 1), "  X  Z    ");
    }

    #[test]
    fn cursor_report_distinguishes_pending_wrap_from_addressing_outside_the_margin() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[1;6HX\x1b[6n\x1b[1;7H\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;6R\x1b[1;7R");
    }

    #[test]
    fn tab_and_backspace_respect_horizontal_margins_without_origin_mode() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[1;3H\tT\x1b[1;3H\x08B");
        assert_eq!(visible_row_text(&term, 0), "  B  T    ");
    }

    #[test]
    fn csi_rectangular_edits_after_resize() {
        let cases: &[(&[u8], &str, &str)] = &[
            (b"\x1b[1;1;5;2$z", "  CDE", "     "),
            (b"\x1b[1;1;5;2${", "  CDE", "     "),
            (b"\x1b[88;1;1;5;2$x", "XXCDE", "XX   "),
            (b"\x1b[1;1;1;5;1;5;1;1$v", "ABCDE", "ABCDE"),
            (b"\x1b[5;1;5;2;1;1;1;1$v", "  CDE", "     "),
        ];
        for &(command, first, last) in cases {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ");
            term.resize(5, 5);
            term.process(command);

            assert_eq!(visible_row_text(&term, 0), first, "{command:?}");
            assert_eq!(visible_row_text(&term, 4), last, "{command:?}");
            assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        }
    }

    #[test]
    fn insert_chars_preserves_logical_text_across_a_wide_wrap_gap() {
        let insert = b"\x1b[1;1H\x1b[@X".as_slice();
        let insert_with_margin = b"\x1b[?69h\x1b[1;5s\x1b[1;1H\x1b[@X".as_slice();
        let insert_in_gap = b"\x1b[1;6H\x1b[@".as_slice();
        for (text, edit, expected) in [
            ("abcde界", insert, "Xabcde界"),
            ("abcde界", insert_with_margin, "Xabcd界"),
            ("abcde界", insert_in_gap, "abcde界"),
            ("abcd 界", insert, "Xabcd 界"),
        ] {
            let mut term = TestTerm::new(6, 4, 100, 16, 8);
            term.process(text.as_bytes());
            term.process(edit);

            let start =
                start_selection(&term.active, &term.viewport, 0, 0, SelectionMode::Char).unwrap();
            let selection = extend_selection(&start, &term.active, &term.viewport, 0, 1);
            assert_eq!(
                crate::selection::selection_text(selection.as_ref(), &term.active).as_deref(),
                Some(expected),
            );
            term.inner.update_search(crate::view::SearchAction::Open);
            term.inner
                .update_search(crate::view::SearchAction::Append(expected));
            assert_eq!(term.search.matches.len(), 1);
            term.resize(10, 4);
            assert_eq!(visible_row_text(&term, 0).trim_end(), expected);
        }
    }

    #[test]
    fn rectangle_edits_in_wide_wrap_gap_survive_copy_search_and_reflow() {
        let fill = b"\x1b[88;1;6;1;6$x".as_slice();
        let copy = b"\x1b[3;1;3;1;1;1;6;1$v".as_slice();
        for edit in [fill, copy] {
            let mut term = TestTerm::new(6, 4, 100, 16, 8);
            term.process("abcde\u{754c}\r\nX".as_bytes());
            term.process(edit);

            let start =
                start_selection(&term.active, &term.viewport, 0, 0, SelectionMode::Char).unwrap();
            let selection = extend_selection(&start, &term.active, &term.viewport, 0, 1);
            assert_eq!(
                crate::selection::selection_text(selection.as_ref(), &term.active).as_deref(),
                Some("abcdeX\u{754c}"),
            );
            term.inner.update_search(crate::view::SearchAction::Open);
            term.inner
                .update_search(crate::view::SearchAction::Append("abcdeX"));
            assert_eq!(term.search.matches.len(), 1);
            term.resize(10, 4);
            assert!(visible_row_text(&term, 0).starts_with("abcdeX\u{754c}"));
        }
    }

    #[test]
    fn line_feed_preserves_the_visible_column_at_and_outside_the_right_margin() {
        for (start, col, expected) in [
            (b"\x1b[1;6HX".as_slice(), 5, "     Y    "),
            (b"\x1b[1;7H", 6, "      Y   "),
            (b"\x1b[1;2H", 1, " Y        "),
        ] {
            let mut term = TestTerm::new(10, 5, 10, 16, 8);
            term.process(b"\x1b[?69h\x1b[3;6s");
            term.process(start);
            term.process(b"\n");
            assert_eq!(term.cursor(), (1, col));
            term.process(b"Y");
            assert_eq!(visible_row_text(&term, 1), expected);
        }
    }

    #[test]
    fn line_feed_scrolls_from_pending_wrap_at_the_bottom_right_margin() {
        let mut term = TestTerm::new(10, 5, 10, 16, 8);
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[3;6s\x1b[3;6HX\nY");
        assert_eq!(visible_row_text(&term, 1), "     X    ");
        assert_eq!(visible_row_text(&term, 2), "     Y    ");
    }

    #[test]
    fn line_feed_and_index_scroll_only_between_horizontal_margins() {
        for control in [b"\n".as_slice(), b"\x1bD", b"\x1bE"] {
            let mut term = TestTerm::new(10, 5, 10, 16, 8);
            term.process(b"\x1b[2;1HAabcdefghA\x1b[3;1HB12345678B");
            term.process(b"\x1b[2;3r\x1b[?69h\x1b[4;8s\x1b[3;4H");
            term.process(control);
            assert_eq!(visible_row_text(&term, 1), "Aab34567hA");
            assert_eq!(visible_row_text(&term, 2), "B12     8B");
        }
    }

    #[test]
    fn index_outside_side_margins_does_not_cross_the_bottom_margin() {
        for control in [b"\n".as_slice(), b"\x0b", b"\x0c", b"\x1bD", b"\x1bE"] {
            let mut term = TestTerm::new(10, 5, 10, 16, 8);
            term.process(b"\x1b[2;1HAabcdefghA\x1b[3;1HB12345678B");
            term.process(b"\x1b[2;3r\x1b[?69h\x1b[4;8s\x1b[3;1H");
            term.process(control);
            assert_eq!(term.cursor(), (2, 0));
            assert_eq!(visible_row_text(&term, 1), "AabcdefghA");
            assert_eq!(visible_row_text(&term, 2), "B12345678B");
        }
    }

    #[test]
    fn reverse_index_scrolls_only_inside_the_margin_rectangle() {
        let mut term = TestTerm::new(10, 5, 10, 16, 8);
        term.process(b"\x1b[2;1HAabcdefghA\x1b[3;1HB12345678B");
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[4;8s\x1b[2;9H\x1bM");
        assert_eq!(term.cursor(), (1, 8));
        assert_eq!(visible_row_text(&term, 1), "AabcdefghA");
        term.process(b"\x1b[2;4H\x1bM");
        assert_eq!(visible_row_text(&term, 1), "Aab     hA");
        assert_eq!(visible_row_text(&term, 2), "B12cdefg8B");
    }

    #[test]
    fn origin_relative_cursor_positions_use_both_margins() {
        let mut term = TestTerm::new(10, 5, 10, 16, 8);
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[4;8s\x1b[?6h\x1b[H");
        assert_eq!(term.cursor(), (1, 3));
        term.process(b"\x1b[999;999H");
        assert_eq!(term.cursor(), (2, 7));
    }

    #[test]
    fn resize_keeps_existing_tab_stops_and_adds_new_defaults() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b[3g\x1b[5G\x1bH");
        term.resize(16, 5);
        term.process(b"\r\t");
        assert_eq!(term.cursor().1, 4);
        term.resize(25, 5);
        term.process(b"\r\t");
        assert_eq!(term.cursor().1, 4);
        term.process(b"\t");
        assert_eq!(term.cursor().1, 16);
    }

    #[test]
    fn csi_rectangular_attribute_edits_after_resize() {
        for extent in [1, 2] {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ");
            term.resize(5, 5);
            term.process(format!("\x1b[{extent}*x\x1b[1;1;5;2;1$r").as_bytes());

            assert!(term.visible_row(0).attrs[0].contains(CellAttrs::BOLD));
            assert_eq!(
                term.visible_row(4).attrs[0].contains(CellAttrs::BOLD),
                extent == 2
            );
            term.process(b"\x1b[1;1;5;2;1$t");

            assert!(!term.visible_row(0).attrs[0].contains(CellAttrs::BOLD));
            assert!(!term.visible_row(4).attrs[0].contains(CellAttrs::BOLD));
            assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        }
    }

    #[test]
    fn csi_scroll_up_after_resize_preserves_ejected_row() {
        for command in [b"\x1b[S".as_slice(), b"\x1b[1;4r\x1b[S"] {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"AAAAA\r\nBBBBB");
            term.resize(5, 5);

            term.process(command);

            assert_eq!(term.active.grid.scrollback_len(&term.viewport), 1);
            assert_eq!(grid_row_text(&term, 0), "AAAAA");
            assert_eq!(visible_row_text(&term, 0), "BBBBB");
            assert_eq!(visible_row_text(&term, 1), "     ");
            assert_eq!(visible_row_text(&term, 4), "     ");
        }
    }

    #[test]
    fn alt_full_region_scroll_up_discards_ejected_row_after_resize() {
        let mut term = TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"\x1b[?1049hAAAAA\r\nBBBBB");
        term.resize(5, 5);

        term.process(b"\x1b[S");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "BBBBB");
        assert_eq!(visible_row_text(&term, 4), "     ");
    }

    #[test]
    fn growing_page_stride_preserves_adjacent_pages() {
        let mut term = TestTerm::new_80x24();
        term.process(b"A\x1b_Ga=T,f=32,s=1,v=1,i=1,C=1;/wAA/w==\x1b\\");
        term.process(b"\x1b[1UB\x1b_Ga=T,f=32,s=1,v=1,i=2,C=1;AP8A/w==\x1b\\\x1b[1V");
        term.resize(80, 25);
        assert_eq!(visible_row_text(&term, 0).trim_end(), "A");
        assert_eq!(visible_row_text(&term, 24).trim_end(), "");
        term.process(b"\x1b[1U");
        assert_eq!(visible_row_text(&term, 0).trim_end(), "B");
        let anchors: Vec<_> = term
            .active
            .images
            .values()
            .map(|image| (image.row, image.col))
            .collect();
        assert_eq!(anchors, [(0, 1), (25, 1)]);
    }

    #[test]
    fn shrinking_page_stride_drops_only_each_pages_truncated_rows() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[1U\x1b[1V\x1b[25tA");
        term.process(b"\x1b[1U\x1b[HB\x1b[1V\x1b[1;2HC\x1b[S\x1b[24;1HZ");
        term.process(b"\x1b[24t");
        assert_eq!(visible_row_text(&term, 0).trim_end(), "AC");
        assert_eq!(visible_row_text(&term, 23).trim_end(), "");
        term.process(b"\x1b[1U");
        assert_eq!(visible_row_text(&term, 0).trim_end(), "B");
    }

    #[test]
    fn terminal_requested_resize_rebases_images_once() {
        let mut direct = TestTerm::new(5, 30, 0, 16, 8);
        let mut requested = TestTerm::new(5, 30, 0, 16, 8);
        for term in [&mut direct, &mut requested] {
            term.allow_host_resize();
            term.process(&b"row\r\n".repeat(29));
            term.process(b"image\x1b[30;1H\x1b_Ga=T,f=32,s=1,v=1,i=1,C=1;/wAA/w==\x1b\\");
        }
        direct.process(b"\r\n");
        direct.resize(5, 24);
        direct.process(b"\r\n");
        requested.process(b"\r\n\x1b[24t\r\n");

        let direct_row = direct.active.images.values().next().unwrap().row;
        let requested_row = requested.active.images.values().next().unwrap().row;
        assert_eq!(direct_row, 21);
        assert_eq!(requested_row, direct_row);
        assert_eq!(visible_row_text(&requested, requested_row as u32), "image");
    }

    #[test]
    fn counted_scroll_consumes_the_remainder_at_a_page_boundary() {
        let mut counted = TestTerm::new_80x24();
        let mut repeated = TestTerm::new_80x24();
        for term in [&mut counted, &mut repeated] {
            term.allow_host_resize();
            term.process(b"\x1b[1U\x1b[1V\x1b[25tA\r\nB\r\nC");
        }
        counted.process(b"\x1b[2S");
        repeated.process(b"\x1b[S\x1b[S");
        assert_eq!(
            visible_row_text(&counted, 0),
            visible_row_text(&repeated, 0)
        );
        assert_eq!(visible_row_text(&counted, 0).trim_end(), "C");
    }

    #[test]
    fn host_resize_preserves_page_rows_with_small_scrollback_limit() {
        for new_cols in [4, 5, 6] {
            let mut term = TestTerm::new(5, 6, 100, 16, 8);
            term.process(b"12345\x1b[1UABCDE\r\nFGHIJ\x1b[2;3H");

            term.resize(new_cols, 5);

            let retained_cols = new_cols.min(5) as usize;
            assert_eq!(
                visible_row_text(&term, 0).trim_end(),
                &"ABCDE"[..retained_cols]
            );
            assert_eq!(
                visible_row_text(&term, 1).trim_end(),
                &"FGHIJ"[..retained_cols]
            );
            assert_eq!(term.cursor(), (1, 2));
            term.process(b"\x1b[1V");
            assert_eq!(
                visible_row_text(&term, 0).trim_end(),
                &"12345"[..retained_cols]
            );
        }
    }

    #[test]
    fn full_viewport_scroll_at_end_of_page_keeps_other_pages_intact() {
        for command in [b"\x1b[S".as_slice(), b"\n", b"\x1bD", b"\x1bE"] {
            let mut term = TestTerm::new(5, 6, 100, 16, 8);
            term.process(b"12345\x1b[1UABCDE\r\nFGHIJ\x1b[6;1H");

            term.process(command);

            assert_eq!(visible_row_text(&term, 0), "FGHIJ");
            assert_eq!(visible_row_text(&term, 5), "     ");
            term.process(b"\x1b[1V");
            assert_eq!(visible_row_text(&term, 0), "12345");
        }
    }

    #[test]
    fn applying_settings_keeps_live_pages_outside_the_scrollback_limit() {
        let mut term = TestTerm::new(5, 6, 2, 16, 8);
        term.process(b"12345\x1b[1UABCDE");
        let config = config41::Config {
            scrollback_lines: 2,
            ..Default::default()
        };
        term.inner
            .apply_settings(crate::settings::RuntimeSettings::from(&config));
        assert_eq!(visible_row_text(&term, 0), "ABCDE");
        term.process(b"\x1b[1V");
        assert_eq!(visible_row_text(&term, 0), "12345");
    }

    #[test]
    fn rendered_alternate_screen_links_follow_both_rows_after_scroll() {
        let mut term = TestTerm::new(5, 2, 100, 16, 8);
        term.process(b"\x1b[?1049hfirst\r\n\x1b]8;;https://one.example\x1b\\A\r\n\x1b]8;;https://two.example\x1b\\B");
        for (row, url) in [(0, "https://one.example"), (1, "https://two.example")] {
            assert_eq!(
                crate::view::rendered_hyperlink_at(
                    &term.active,
                    &term.viewport,
                    &term.hyperlinks,
                    true,
                    row,
                    0
                ),
                Some(url)
            );
        }
    }

    #[test]
    fn line_feed_advances_the_view_within_a_long_page() {
        let mut term = TestTerm::new(5, 6, 100, 16, 8);
        term.process(b"\x1b[72tABCDE\r\nFGHIJ\x1b[6;1H");

        term.process(b"\n");

        assert_eq!(visible_row_text(&term, 0), "FGHIJ");
        assert_eq!(grid_row_text(&term, 0), "ABCDE");
    }

    #[test]
    fn alt_screen_hyperlink_lookup_handles_implicit_blank_rows_after_resize() {
        let mut term = TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b]8;;https://example.com\x1b\\A\x1b]8;;\x1b\\");
        term.resize(5, 5);

        assert_eq!(term.hyperlink_at(0, 0), Some("https://example.com"));
        let blank_row = crate::selection::active_screen_row_at_viewport_row(
            &term.active,
            &term.viewport,
            term.on_alt_screen,
            4,
        )
        .unwrap();
        assert_eq!(term.hyperlink_at(blank_row, 0), None);
    }

    #[test]
    fn csi_delete_lines_after_resize_preserves_ejected_row() {
        let mut term = TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"AAAAA\r\nBBBBB");
        term.resize(5, 5);

        term.process(b"\x1b[H\x1b[M");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 1);
        assert_eq!(grid_row_text(&term, 0), "AAAAA");
        assert_eq!(visible_row_text(&term, 0), "BBBBB");
        assert_eq!(visible_row_text(&term, 4), "     ");
    }

    #[test]
    fn primary_top_origin_partial_scroll_region_preserves_ejected_line_in_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");
        let start =
            start_selection(&term.active, &term.viewport, 0, 3, SelectionMode::Char).unwrap();
        let selection = extend_selection(&start, &term.active, &term.viewport, 4, 3);
        assert_eq!(
            crate::selection::selection_text(selection.as_ref(), &term.active).as_deref(),
            Some("DDDDD"),
        );
        term.set_selection(selection);

        term.process(b"\x1b[1;3r\x1b[3;1H\n");

        assert!(term.selection().is_none());
        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 1);
        assert_eq!(grid_row_text(&term, 0), "AAAAA");
        assert_eq!(visible_row_text(&term, 0), "BBBBB");
        assert_eq!(visible_row_text(&term, 1), "CCCCC");
        assert_eq!(visible_row_text(&term, 2), "     ");
        assert_eq!(visible_row_text(&term, 3), "DDDDD");
    }

    #[test]
    fn alt_top_origin_partial_scroll_region_discards_ejected_line() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");

        term.process(b"\x1b[1;3r\x1b[3;1H\n");

        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "BBBBB");
        assert_eq!(visible_row_text(&term, 1), "CCCCC");
        assert_eq!(visible_row_text(&term, 2), "     ");
        assert_eq!(visible_row_text(&term, 3), "DDDDD");
    }

    #[test]
    fn alt_screen_1049_resize_preserves_primary() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"primary-content");
        term.process(b"\x1b[?1049h");
        term.process(b"ALT");

        term.resize(12, 5);
        term.process(b"\x1b[?1049l");

        let flat = visible_text_flat(&term);
        assert!(
            flat.contains("primary-content"),
            "primary content lost through resize: {:?}",
            flat
        );
        assert_eq!(term.viewport.cols, 12);
        assert_eq!(term.viewport.rows, 5);

        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"abcdef\x1b[?1049hALT");
        term.resize(4, 3);
        term.process(b"\x1b[?1049lX");
        assert_eq!(visible_row_text(&term, 0), "abcd");
        assert_eq!(visible_row_text(&term, 1), "efX ");
    }

    #[test]
    fn character_edits_and_explicit_scroll_stay_inside_side_margins() {
        for (edit, top, bottom) in [
            (&b"\x1b[1;2H\x1b[P"[..], "ACD E", "12345"),
            (&b"\x1b[1;4H\x1b[P"[..], "ABC E", "12345"),
            (&b"\x1b[1;2H\x1b[@"[..], "A BCE", "12345"),
            (&b"\x1b[1;4H\x1b[@"[..], "ABC E", "12345"),
            (&b"\x1b[S"[..], "A234E", "1   5"),
            (&b"\x1b[T"[..], "A   E", "1BCD5"),
        ] {
            let mut term = TestTerm::new(5, 2, 100, 16, 8);
            term.process(b"ABCDE\x1b[2;1H12345\x1b[?69h\x1b[2;4s");
            term.process(edit);
            assert_eq!(visible_row_text(&term, 0), top);
            assert_eq!(visible_row_text(&term, 1), bottom);
        }
    }

    #[test]
    fn omitted_scroll_bottom_keeps_the_rest_of_the_viewport_in_the_region() {
        for margin in [&b"\x1b[3r"[..], b"\x1b[3;r", b"\x1b[3;0r"] {
            let mut term = TestTerm::new(8, 5, 10, 16, 8);
            term.process(b"outside");
            term.process(margin);
            term.process(b"\x1b[3;1Hthird\r\nfourth");
            assert_eq!(visible_row_text(&term, 0), "outside ");
            assert_eq!(visible_row_text(&term, 2), "third   ");
            assert_eq!(visible_row_text(&term, 3), "fourth  ");
        }
    }

    #[test]
    fn both_cursor_reports_use_the_origin_mode_coordinates() {
        let mut term = TestTerm::new(10, 7, 0, 16, 8);
        term.process(b"\x1b[?69h\x1b[4;9s\x1b[3;6r\x1b[?6h\x1b[2;3H\x1b[6n\x1b[?6n");
        assert_eq!(term.take_pending_output(), b"\x1b[2;3R\x1b[?2;3;1R");
        term.process(b"\x1b[2;3HX");
        assert_eq!(visible_row_text(&term, 3), "     X    ");
    }

    #[test]
    fn strict_alt_screen_has_no_scrollback() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h");

        for _ in 0..10 {
            term.process(b"line\n");
        }
        assert_eq!(term.active.grid.scrollback_len(&term.viewport), 0);
    }

    #[test]
    fn decsc_decrc_restores_cursor_and_colors() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b[3;5H");
        term.process(b"\x1b[31m");
        term.process(b"\x1b7");
        let saved_fg = term.active.fg;
        term.process(b"\x1b[1;1H\x1b[32m");
        term.process(b"\x1b8");

        assert_eq!(term.active.cursor.row, 2);
        assert_eq!(term.active.cursor.col, 4);
        assert_eq!(term.active.fg, saved_fg);
    }

    #[test]
    fn mode_47_does_not_save_cursor() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b[2;3H");
        term.process(b"\x1b[?47h");
        term.process(b"\x1b[1;1H");
        term.process(b"\x1b[?47l");

        assert_eq!(term.active.cursor.row, 1);
        assert_eq!(term.active.cursor.col, 2);
    }

    #[test]
    fn alt_screen_entry_clears_alt_images() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[?1049h");
        assert!(term.on_alt_screen);
        let id = term.images.next_image_id;
        term.images.next_image_id += 1;
        let image = term
            .active
            .inline_image_budget
            .retain(
                image41::DecodedImage::single_frame(1, 16, vec![]),
                usize::MAX,
            )
            .unwrap();
        term.active.images.insert(
            id,
            crate::PlacedImage {
                image,
                placement_charge: None,
                kitty_geometry: None,
                sixel_geometry: None,
                iterm_geometry: None,
                name: None,
                id,
                kitty_image_id: None,
                is_kitty: false,
                kitty_placement_id: None,
                relative_to: None,
                row: 3,
                col: 0,
                display_width: 1,
                display_height: 16,
                cell_x_offset: 0,
                cell_y_offset: 0,
                z_index: 0,
                placed_at: std::time::Instant::now(),
            },
        );

        term.process(b"\x1b[?1049l");
        assert!(!term.on_alt_screen);
        term.process(b"\x1b[?1049h");

        assert!(!term.active.images.contains_key(&id));
    }

    #[test]
    fn alt_screen_reentry_resets_cursor_and_pen_state() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[3;4H\x1b[30;46m");
        term.process(b"\x1b[?25l");
        term.process(b"\x1b[?1049l");
        term.process(b"\x1b[?1049h");

        assert_eq!(term.active.cursor.row, 0);
        assert_eq!(term.active.cursor.col, 0);
        assert_eq!(term.active.fg, term.palette.fg);
        assert_eq!(term.active.fg_index, ColorSource::Default);
        assert_eq!(term.active.bg, term.palette.bg);
        assert_eq!(term.active.bg_index, ColorSource::Default);
        assert_eq!(term.active.attrs, font41::attrs::CellAttrs::default());
        assert_eq!(term.active.underline_color, None);
        assert!(term.active.cursor_visible);
    }

    #[test]
    fn alt_screen_1049_reentry_uses_dynamic_defaults_without_touching_primary_rendition() {
        for background in [b"\x1b[46m".as_slice(), b"\x1b[48;2;1;2;3m"] {
            let mut term = TestTerm::new(4, 3, 0, 16, 8);
            term.process(b"\x1b]10;#123456\x07\x1b]11;#234567\x07\x1b]4;196;#345678\x07");
            term.process(b"\x1b[1;31;48;5;196mP\x1b[?1049h");
            term.process(background);
            term.process(b"\x1b[2JOLD\x1b[?1049l\x1b[?1049h");

            for n in 0..3 {
                let row = term.visible_row(n);
                assert_eq!(term.row_text(n), "    ");
                assert_eq!(row.bg, [Srgb::new(0x23, 0x45, 0x67); 4]);
                assert_eq!(row.bg_index, [ColorSource::Default; 4]);
            }

            term.process(b"A\x1b]10;#456789\x07\x1b]11;#56789a\x07");
            let row = term.visible_row(0);
            assert_eq!(row.fg[0], Srgb::new(0x45, 0x67, 0x89));
            assert_eq!(row.bg, [Srgb::new(0x56, 0x78, 0x9a); 4]);
            assert_eq!(row.bg_index, [ColorSource::Default; 4]);

            term.process(b"\x1b[?1049lQ");
            assert_eq!(term.cursor(), (0, 2));
            assert_eq!(term.row_text(0), "PQ  ");
            assert_eq!(term.active.fg_index, ColorSource::Indexed(1));
            assert_eq!(term.active.bg_index, ColorSource::Indexed(196));
            assert!(term.active.attrs.contains(CellAttrs::BOLD));

            term.process(b"\x1b[2K");
            assert_eq!(term.visible_row(0).bg, [Srgb::new(0x34, 0x56, 0x78); 4]);
        }
    }

    #[test]
    fn alt_screen_47_and_1047_keep_their_buffer_switch_semantics() {
        let mut term = TestTerm::new(4, 3, 0, 16, 8);
        term.process(b"\x1b[?47h\x1b[46m\x1b[2KA\x1b[?47l\x1b[?47h");
        let bg = term.palette.indexed_color(6);
        assert_eq!(term.row_text(0), "A   ");
        assert_eq!(term.visible_row(0).bg, [bg; 4]);

        term.process(b"\x1b[?1047l\x1b[?47h");
        assert_eq!(term.row_text(0), "    ");
        assert_eq!(term.visible_row(0).bg, [bg; 4]);
    }

    #[test]
    fn dectcem_hides_and_shows_cursor() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        assert!(term.active.cursor_visible, "default must be visible");
        term.process(b"\x1b[?25l");
        assert!(!term.active.cursor_visible);
        term.process(b"\x1b[?25h");
        assert!(term.active.cursor_visible);
    }

    #[test]
    fn dectcem_state_is_per_screen() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[?25l");
        term.process(b"\x1b[?1049h");
        assert!(term.active.cursor_visible);
        term.process(b"\x1b[?1049l");
        assert!(!term.active.cursor_visible);
    }

    #[test]
    fn ris_clears_visible_and_resets_cursor() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"hello\x1b[5;5H");
        term.process(b"\x1bc");

        assert_eq!(term.active.cursor.row, 0);
        assert_eq!(term.active.cursor.col, 0);
        for r in term.active.grid.rows.iter().rev().take(3) {
            assert_eq!(r.content_len(), 0);
        }
    }

    #[test]
    fn ris_returns_to_primary_screen() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        assert!(term.on_alt_screen);
        term.process(b"\x1bc");
        assert!(!term.on_alt_screen);
    }

    #[test]
    fn status_line_demo_ris_round_trip_keeps_visible_rows_in_bounds() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.set_default_status_display(StatusDisplayKind::Indicator);

        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[?1049l");
        term.process(b"\x1b[2$~");
        term.process(b"\x1b[1$}STATUS > selftest41 > host-writable demo");
        term.process(b"\x1bc");
        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[2J\x1b[H");
        term.process(b"\x1b[?1049l");
        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[2J\x1b[H");

        assert!(
            term.inner.active.grid.rows.len() >= term.inner.viewport.rows as usize,
            "active grid shorter than viewport: len={} rows={}",
            term.inner.active.grid.rows.len(),
            term.inner.viewport.rows
        );
        for row in 0..term.inner.viewport.rows {
            assert!(view::visible_row(&term.inner.active, &term.inner.viewport, row).is_some());
        }
    }

    #[test]
    fn ris_resets_modes_the_app_flipped() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        term.process(b"\x1b[?1004h");
        term.process(b"\x1b[?1000h");
        term.process(b"\x1b[?25l");
        term.process(b"\x1bc");

        assert!(!term.modes.bracketed_paste);
        assert!(!term.modes.focus_reporting);
        assert_eq!(term.modes.mouse_tracking, MouseTracking::Off);
        assert!(term.active.cursor_visible);
    }

    #[test]
    fn ris_preserves_scrollback() {
        let mut term = TestTerm::new(4, 2, 100, 16, 8);
        for _ in 0..5 {
            term.process(b"x\r\n");
        }
        let rows_before = term.active.grid.rows.len();
        assert!(rows_before > 2, "setup should have produced scrollback");

        term.process(b"\x1bc");

        assert_eq!(term.active.grid.rows.len(), rows_before);
    }

    #[test]
    fn ris_preserves_archived_commands_until_scrollback_is_erased() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        for command in 0..3 {
            run_command_block(&mut term, &format!("cmd{command}"), 2);
        }
        term.process(b"\x1b]133;A\x07$ next\x1b]133;B\x07");
        term.process(b"\x1bc");
        crate::view::scroll_viewport_up(&mut term.inner.active, &term.inner.viewport, 100);
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert!(
            snapshot
                .rows
                .iter()
                .any(|row| row.cells.concat().contains("cmd0-out0"))
        );

        term.process(b"\x1b[3J");
        assert!(term.active.scrollback_blocks.is_empty());
    }

    #[test]
    fn full_resets_clear_activity_but_soft_reset_does_not() {
        for reset in [b"\x1bc".as_slice(), b"\x1b[123+p", b"\x1b[4;1y"] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b]9;4;1;50\x07");
            term.process(b"\x1b[!p");
            assert_eq!(term.activity.for_tab().unwrap().progress, Some(50));
            term.process(reset);
            assert!(term.activity.for_tab().is_none());
        }
    }

    #[test]
    fn restore_origin_cursor_clamps_to_current_margins() {
        let mut term = TestTerm::new(12, 8, 0, 16, 8);
        term.process(b"\x1b[?69h\x1b[?6h\x1b7\x1b[4;7r\x1b[5;10s\x1b8X\x1b[6n");

        assert_eq!(term.cell_char(3, 4), 'X');
        assert_eq!(term.take_pending_output(), b"\x1b[1;2R");
    }
}
