mod archive;
mod command_history;
mod document;
pub(crate) mod grid;
pub(crate) mod hyperlink;
mod page_memory;
pub(crate) mod palette_sync;
pub(crate) mod placement;
pub(crate) mod resize;
pub(crate) mod row;
pub(crate) mod scroll;

use std::collections::VecDeque;

use palette::Srgb;
use smol_str::SmolStr;

use self::archive::CommandArchive;
pub(crate) use self::archive::CommandBlock;
pub(crate) use self::archive::ObservedCommand;
pub(crate) use self::archive::ObservedCommandTrust;
pub(crate) use self::archive::command_block_rendered_rows_len;
pub(super) use self::command_history::CommandBlockCompletion;
pub(super) use self::command_history::CommandBlockTransition;
use self::command_history::active_budget_rows;
pub(super) use self::command_history::clear_command_history_blocks;
pub(super) use self::command_history::start_command_block;
pub(super) use self::command_history::trim_scrollback_blocks;
pub(crate) use self::document::DocumentRowRef;
pub(crate) use self::document::RenderedLayout;
pub(super) use self::document::active_block_document_base;
pub(super) use self::document::active_document_offset;
pub(super) use self::document::completed_document_blocks;
pub(super) use self::document::document_row_blocks;
pub(crate) use self::document::resolve_document_row;
pub(super) use self::page_memory::PageMemory;
pub(crate) use self::page_memory::PageRowMap;
pub(super) use self::page_memory::available_page_count;
pub(super) use self::page_memory::deactivate_page_memory;
pub(super) use self::page_memory::ensure_page_memory;
pub(super) use self::page_memory::page_memory_active;
pub(super) use self::page_memory::page_rows;
pub(super) use self::page_memory::page_viewport;
pub(crate) use self::page_memory::resize_page_memory;
pub(super) use self::page_memory::select_page;
pub(super) use self::resize::ResizeScrollTarget;
pub(super) use self::resize::resize_screen;
use crate::ColorPalette;
use crate::charset::CharsetState;
use crate::charset::UserPreferredSupplementalSet;
use crate::color::ColorSource;
use crate::color::PenState;
use crate::screen::grid::AttrChangeExtent;
use crate::screen::grid::Cursor;
use crate::screen::grid::Grid;
use crate::screen::grid::Viewport;
use crate::screen::hyperlink::HyperlinkId;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::clear_images_for_screen_reset;
use crate::screen::row::CellSpace;
use crate::screen::row::LineAttr;
use crate::screen::row::Row;

pub(crate) fn row_display_cols(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> u32 {
    let row_index = visible_row_index(screen, viewport, row);
    let line_attr = screen
        .grid
        .rows
        .get(row_index)
        .map(|row| row.line_attr)
        .unwrap_or(LineAttr::Normal);
    line_attr.display_cols(viewport.cols)
}

pub(crate) fn current_row_display_cols(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    row_display_cols(screen, viewport, screen.cursor.row)
}

pub(crate) fn visible_cursor_column(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen.cursor.col.min(main_print_cols(screen, viewport) - 1)
}

pub(crate) fn main_print_cols(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    print_cols_at(
        screen,
        current_row_display_cols(screen, viewport),
        screen.cursor.col,
    )
}

pub(crate) fn uses_right_print_margin(
    screen: &Screen,
    col: u32,
) -> bool {
    // A print at the margin leaves the cursor one column past it.
    // Cursor addressing can reach the same column, but clears the last print.
    col <= screen.right_margin
        || (col == screen.right_margin.saturating_add(1) && screen.last_char.is_some())
}

pub(crate) fn print_cols_at(
    screen: &Screen,
    cols: u32,
    col: u32,
) -> u32 {
    if uses_right_print_margin(screen, col) {
        cols.min(screen.right_margin.saturating_add(1))
    } else {
        cols
    }
}

pub(super) const MIN_MAIN_ROWS: u32 = 1;

/// Snapshot of cursor position and active colors, used by DECSC/DECRC
/// (ESC 7 / ESC 8) and the `?1048`/`?1049` private modes.
#[derive(Debug, Clone, Copy)]
pub struct SavedCursor {
    pub cursor: Cursor,
    pub(crate) pen: PenState,
    pub origin_mode: bool,
    pub autowrap: bool,
    pub charset: CharsetState,
    pending_margin_wrap: bool,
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
    pub(crate) pen: PenState,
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
            pen: PenState::new(fg, bg),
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
    pub(crate) archive: CommandArchive,
    pub(crate) kitty_placements: image41::kitty::KittyPlacementLookup,
    pub(crate) is_alternate: bool,
    /// Set by buffer switches and alternate entry resets until action
    /// application invalidates deferred placements.
    pub(super) switched_or_reset: bool,
    /// Whether `grid` is an explicit shell-integration command block.
    pub(crate) active_command_block_started: bool,
    /// Cursor position within the active visible display.
    pub(crate) cursor: Cursor,
    /// Text style used for new cells.
    pub(crate) pen: PenState,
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
    /// Monotonic counter incremented whenever scrollback is cleared or reset
    /// (RIS, ED 3, command-block reset, or page-memory transitions) so
    /// attached views can reset their scrollback offset.
    pub(crate) scrollback_reset_epoch: u64,
    /// Images placed on this screen, keyed by terminal-local image id.
    pub(crate) images: crate::screen::placement::ScreenImages,
    pub(crate) image_cell_size: (u32, u32),
    pub(crate) inline_image_budget: crate::screen::placement::InlineImageBudget,
    pub(crate) row_palette: Option<Box<palette_sync::RowPalette>>,
    pub(crate) palette_generation: u64,
    pub(crate) palette_rows_dirty: bool,
    /// Saved cursor slot for DECSC/DECRC and related private modes.
    pub(crate) saved_cursor: Option<SavedCursor>,
    // DECRQM tracks the mode independently of the reusable DECSC slot.
    pub(crate) cursor_save_mode: bool,
    pub(crate) scroll_generation: u64,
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
    pub(crate) reverse_wrap: bool,
    pub(crate) extended_reverse_wrap: bool,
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

pub(crate) fn reset_soft_state(
    screen: &mut Screen,
    viewport: &Viewport,
    palette: &config41::ColorPalette,
    dec_color: &crate::DecColorState,
) {
    screen.pen = PenState::new(palette.fg, palette.bg);
    palette_sync::sync_screen_erase_defaults(screen, dec_color);
    screen.scroll_top = 0;
    screen.scroll_bottom = viewport.rows.saturating_sub(1);
    screen.left_margin = 0;
    screen.right_margin = viewport.cols.saturating_sub(1);
    screen.saved_cursor = None;
    screen.cursor_save_mode = false;
    screen.current_hyperlink = None;
    screen.cursor_visible = true;
    screen.last_char = None;
    screen.grapheme_continuation = false;
    screen.tab_stops = init_tab_stops(viewport.cols);
    screen.origin_mode = false;
    screen.nrc_mode = false;
    screen.upss = UserPreferredSupplementalSet::DecSupplemental;
    screen.charset = CharsetState::new();
    screen.autowrap = true;
    screen.reverse_wrap = false;
    screen.extended_reverse_wrap = false;
    screen.app_cursor_keys = false;
    screen.attr_change_extent = AttrChangeExtent::Stream;
    screen.app_keypad = false;
}

impl Screen {
    pub(crate) fn active_pen(&self) -> &PenState {
        if status_line_selected(self)
            && let Some(status) = &self.status_line
        {
            &status.pen
        } else {
            &self.pen
        }
    }

    pub(crate) fn active_pen_mut(&mut self) -> &mut PenState {
        if status_line_selected(self)
            && let Some(status) = &mut self.status_line
        {
            &mut status.pen
        } else {
            &mut self.pen
        }
    }

    pub fn is_alternate(&self) -> bool {
        self.is_alternate
    }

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
                rows: grid::GridRows::blank(grid_rows),
                scrollback_limit,
                total_popped: 0,
                last_popped_wrapped: false,
                edits: Default::default(),
                default_fg: fg,
                default_fg_source: ColorSource::Default,
                default_bg: bg,
                default_bg_source: ColorSource::Default,
            },
            archive: CommandArchive::default(),
            kitty_placements: Default::default(),
            is_alternate: false,
            switched_or_reset: false,
            active_command_block_started: false,
            cursor: Cursor::default(),
            pen: PenState::new(fg, bg),
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            left_margin: 0,
            right_margin: cols.saturating_sub(1),
            scrollback_reset_epoch: 0,
            images: crate::screen::placement::ScreenImages::default(),
            image_cell_size: (1, 1),
            inline_image_budget: crate::screen::placement::InlineImageBudget::default(),
            row_palette: None,
            palette_generation: 0,
            palette_rows_dirty: false,
            saved_cursor: None,
            cursor_save_mode: false,
            scroll_generation: 0,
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
            reverse_wrap: false,
            extended_reverse_wrap: false,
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

pub(super) fn status_line_selected(screen: &Screen) -> bool {
    screen.active_display == ActiveDisplay::Status && status_line_writable(screen)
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

/// Return the old and new main-display heights for a resize of this buffer.
pub(super) fn fit_resize_rows(
    screen: &mut Screen,
    old_total_rows: u32,
    new_total_rows: u32,
) -> (u32, u32) {
    let old_rows = old_total_rows.saturating_sub(status_line_rows(screen));
    let new_rows = fit_status_line(screen, new_total_rows);
    (old_rows, new_rows)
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
    status.row.resize_styled(
        cols,
        status.pen.fg,
        status.pen.fg_index,
        status.pen.bg,
        status.pen.bg_index,
    );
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
            status.pen.fg = status_fg;
            status.pen.fg_index = ColorSource::Default;
            status.pen.bg = status_bg;
            status.pen.bg_index = ColorSource::Default;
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

pub(super) fn retain_images(
    screen: &mut Screen,
    mut keep: impl FnMut(&PlacedImage) -> bool,
) {
    for images in screen.archive.images_mut() {
        images.retain(|_, img| keep(img));
    }
    screen.images.retain(|_, img| keep(img));
}

pub(super) fn cursor_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    let layout = RenderedLayout::compute(screen, viewport, viewport.rows, 0);
    let live_top = if screen.is_alternate() || page_memory_active(screen) {
        layout.view_top
    } else {
        layout.max_offset() as usize
    };
    layout.cursor_viewport_row(screen.cursor.row, live_top)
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

pub(super) fn rendered_scrollback_len(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    RenderedLayout::compute(screen, viewport, viewport.rows, 0).max_offset()
}

#[derive(PartialEq, Eq)]
pub(crate) struct ReadingShape {
    stored_rows: usize,
    grid_rows: usize,
    archive_rows: usize,
    archive_base: u64,
    popped: usize,
    has_images: bool,
}

impl ReadingShape {
    pub(crate) fn may_have_changed(
        &self,
        screen: &Screen,
        viewport: &Viewport,
    ) -> bool {
        // Image extent can change when a cell edit moves a virtual anchor.
        self.has_images
            || screen.images.has_placements()
            || *self != reading_shape(screen, viewport)
    }
}

pub(crate) fn reading_shape(
    screen: &Screen,
    viewport: &Viewport,
) -> ReadingShape {
    ReadingShape {
        stored_rows: stored_active_rows(screen, active_row_index(screen, viewport)),
        grid_rows: screen.grid.rows.len(),
        archive_rows: screen.archive.rendered_rows(),
        archive_base: screen.archive.row_base(),
        popped: screen.grid.total_popped,
        has_images: screen.images.has_placements(),
    }
}

impl Screen {
    pub(crate) fn note_scrollback_reset(&mut self) {
        self.scrollback_reset_epoch = self.scrollback_reset_epoch.wrapping_add(1);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadingPosition {
    top: u32,
    archived_rows: u64,
    active_rows_popped: usize,
    reset_epoch: u64,
}

impl ReadingPosition {
    pub(crate) fn resolved_top(
        self,
        screen: &Screen,
    ) -> Option<u32> {
        if screen.is_alternate()
            || page_memory_active(screen)
            || screen.scrollback_reset_epoch != self.reset_epoch
        {
            return None;
        }
        let archived_evictions = screen.archive.row_base().saturating_sub(self.archived_rows);
        let mut top = self.top.saturating_sub(archived_evictions as u32);
        let active_start = screen.archive.rendered_rows() as u32;
        if top >= active_start {
            let active_evictions = screen
                .grid
                .total_popped
                .saturating_sub(self.active_rows_popped);
            top = active_start + (top - active_start).saturating_sub(active_evictions as u32);
        }
        Some(top)
    }
}

pub(crate) fn reading_position(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
) -> Option<ReadingPosition> {
    if offset == 0 || screen.is_alternate() || page_memory_active(screen) {
        return None;
    }
    let max_offset = rendered_scrollback_len(screen, viewport);
    Some(ReadingPosition {
        top: max_offset.saturating_sub(offset),
        archived_rows: screen.archive.row_base(),
        active_rows_popped: screen.grid.total_popped,
        reset_epoch: screen.scrollback_reset_epoch,
    })
}

pub(crate) fn restore_reading_position(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    position: Option<ReadingPosition>,
) -> bool {
    let Some(top) = (*offset != 0)
        .then_some(position)
        .flatten()
        .and_then(|pos| pos.resolved_top(screen))
    else {
        return false;
    };
    let next_offset = rendered_scrollback_len(screen, viewport).saturating_sub(top);
    let changed = *offset != next_offset;
    *offset = next_offset;
    changed
}

fn active_block_has_pty_backed_content(
    screen: &Screen,
    viewport: &Viewport,
) -> bool {
    screen.grid.rows.has_pty_content()
        || extend_rows_for_images(
            screen,
            viewport,
            &screen.kitty_placements.read(),
            || None,
            0,
        ) > 0
}

/// Rendered rows occupied by the retained completed blocks, separators
/// included.
pub(super) fn completed_block_rendered_rows_len(screen: &Screen) -> u64 {
    screen.archive.rendered_rows() as u64
}

pub(super) fn active_block_rendered_rows_len(screen: &Screen) -> usize {
    stored_active_rows(screen, screen.cursor.row as usize)
}

fn stored_active_rows(
    screen: &Screen,
    cursor_row: usize,
) -> usize {
    screen
        .grid
        .rows
        .content_len()
        .max(cursor_row.saturating_add(1))
        .max(1)
        .min(screen.grid.rows.len())
}

pub(crate) fn active_block_rendered_rows_len_for_viewport(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    if screen.images.is_empty() || page_memory_active(screen) {
        return stored_active_rows(screen, active_row_index(screen, viewport));
    }
    let index = screen.kitty_placements.read();
    let anchors = std::cell::LazyCell::new(|| {
        crate::screen::placement::screen_images::virtual_placement_anchors(
            screen,
            viewport.cols,
            &index,
        )
    });
    active_block_rows_with_image_anchors(screen, viewport, &index, || Some(&anchors))
}

pub(super) fn active_block_rows_with_image_anchors<'a>(
    screen: &Screen,
    viewport: &Viewport,
    index: &image41::kitty::KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a crate::screen::placement::VirtualAnchors>,
) -> usize {
    let rows = stored_active_rows(screen, active_row_index(screen, viewport));
    extend_rows_for_images(screen, viewport, index, virtual_anchors, rows)
}

fn extend_rows_for_images<'a>(
    screen: &Screen,
    viewport: &Viewport,
    index: &image41::kitty::KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a crate::screen::placement::VirtualAnchors>,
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
        let Some((row, col)) = crate::screen::placement::positioned_anchor(
            image,
            &screen.images,
            index,
            &virtual_anchors,
            screen.archive.rendered_rows(),
        ) else {
            continue;
        };
        if row >= bottom as i64 {
            continue;
        }
        let col = crate::screen::placement::image_screen_column(&screen.grid.rows, row, col);
        let Some(rows) = image.layout_extent(col, viewport.cols, screen.image_cell_size) else {
            continue;
        };
        let image_bottom = row.saturating_add(rows);
        extent = extent.max(image_bottom.clamp(0, bottom as i64) as usize);
    }
    extent
}

fn row_has_pty_cells(row: &Row) -> bool {
    !row.sized_text.is_empty()
        || row.cells.iter().any(|cell| cell != " ")
        || row
            .meta
            .iter()
            .any(|cell| cell.space() == CellSpace::Printed || cell.link.is_some())
}

fn row_has_visible_content(row: &Row) -> bool {
    row_has_pty_cells(row)
        || row.marks.exit_status.is_some()
        || row.marks.prompt_start
        || row.marks.bookmark
        || row.marks.output_start
        || row_has_visible_style(row)
}

fn row_has_visible_style(row: &Row) -> bool {
    row.line_attr != LineAttr::Normal || row.has_visible_paint()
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
        pen: screen.pen,
        origin_mode: screen.origin_mode,
        autowrap: screen.autowrap,
        charset: screen.charset,
        pending_margin_wrap: screen.cursor.col == screen.right_margin + 1
            && screen.last_char.is_some(),
    });
}

/// Keep the saved visible column when removing an interior right margin.
pub(super) fn cancel_saved_interior_margin_wrap(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    let Some(mut saved) = screen.saved_cursor else {
        return;
    };
    let margin_end = screen.right_margin.saturating_add(1);
    if !saved.pending_margin_wrap || saved.cursor.col != margin_end {
        return;
    }
    let row = visible_row_index(screen, viewport, saved.cursor.row);
    let cols = screen.grid.rows.get(row).map_or(viewport.cols, |row| {
        row.line_attr.display_cols(viewport.cols)
    });
    if margin_end < cols {
        saved.cursor.col = screen.right_margin;
        saved.pending_margin_wrap = false;
        screen.saved_cursor = Some(saved);
    }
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
            let right = screen.right_margin.min(cols.saturating_sub(1));
            let saved_at_margin_end = saved.cursor.col == right + 1;
            if saved_at_margin_end && right + 1 < cols {
                // At an interior margin, last_char distinguishes pending wrap
                // from a cursor addressed just outside the margin.
                screen.last_char = row
                    .filter(|_| saved.autowrap && saved.pending_margin_wrap)
                    .map(|row| {
                        let last = right as usize;
                        let start = row.grapheme_start(last);
                        PrintedCell {
                            text: row.cells[start].clone(),
                            width: last - start + 1,
                        }
                    });
            }
            let pending_margin_wrap =
                saved_at_margin_end && (right + 1 == cols || saved.pending_margin_wrap);
            let pending_screen_wrap = !saved.origin_mode && saved.cursor.col == cols;
            let pending_wrap = saved.autowrap && (pending_margin_wrap || pending_screen_wrap);
            screen.cursor.col = if pending_wrap {
                // The saved insertion point survives changes to the row's text.
                saved.cursor.col
            } else if saved.origin_mode {
                saved.cursor.col.clamp(screen.left_margin.min(right), right)
            } else {
                insertion_column(saved.cursor.col, cols, row)
            };
            screen.pen = saved.pen;
            screen.origin_mode = saved.origin_mode;
            screen.autowrap = saved.autowrap;
            screen.charset = saved.charset;
        }
        None => {
            screen.cursor = Cursor::default();
            screen.origin_mode = false;
            screen.pen = PenState::new(palette.fg, palette.bg);
            screen.charset = CharsetState::new();
        }
    }
}

/// Clear the visible cells and image roots that touch those rows, and break
/// any soft wrap into the cleared area.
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
    if let Some(previous) = first_visible.checked_sub(1)
        && screen.grid.rows[previous].wrapped
    {
        screen.grid.track_row_damage(previous);
        let row = &mut screen.grid.rows[previous];
        row.wrapped = false;
        row.wrap_end = None;
    }
    for local in first_visible..end {
        screen.grid.track_row_damage(local);
        let row = &mut screen.grid.rows[local];
        row.clear_styled(fg, fg_source, bg, bg_source);
        row.wrapped = false;
        row.line_attr = LineAttr::Normal;
    }
    clear_images_for_screen_reset(&mut screen.images, first_visible..end);
    if let Some(status) = screen.status_line.as_mut() {
        status.row.clear_styled(fg, fg_source, bg, bg_source);
        status.row.wrapped = false;
        status.row.line_attr = LineAttr::Normal;
        status.cursor = Cursor::default();
    }
}

fn reset_alt_entry_state(
    screen: &mut Screen,
    palette: &ColorPalette,
) {
    screen.switched_or_reset = true;
    screen.active_display = ActiveDisplay::Main;
    screen.cursor = Cursor::default();
    screen.pen = PenState {
        fg_index: screen.grid.default_fg_source,
        bg_index: screen.grid.default_bg_source,
        ..PenState::new(screen.grid.default_fg, screen.grid.default_bg)
    };
    screen.current_hyperlink = None;
    screen.cursor_visible = true;
    screen.last_char = None;
    if let Some(status) = screen.status_line.as_mut() {
        *status = StatusLine::new(
            status.row.len(),
            palette.status_line_fg(),
            palette.status_line_bg(),
        );
    }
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
) {
    if active.is_alternate == target_alt {
        return;
    }
    let total_rows = viewport.rows + status_line_rows(active);
    std::mem::swap(active, stash);
    active.switched_or_reset = true;
    viewport.rows = total_rows.saturating_sub(status_line_rows(active));
    let view = screen_viewport(active, viewport);
    active
        .grid
        .ensure_row_count(view.top + view.rows as usize, view.cols);
    // Incoming screen's offset is preserved; most apps don't care, and it
    // gives primary back its scroll position on 1049l if the user had
    // scrolled back before the app hijacked the terminal.
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScreenPrivateMode {
    CursorKeys,
    Origin,
    Autowrap,
    Keypad,
    CursorVisible,
    AltScreen,
    AltScreenClear,
    SaveCursor,
    AltScreenSave,
}

/// Apply the screen state changes for DECSET or DECRST.
pub(super) fn set_private_mode(
    mode: ScreenPrivateMode,
    enable: bool,
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    palette: &ColorPalette,
) {
    match mode {
        ScreenPrivateMode::CursorKeys => active.app_cursor_keys = enable,
        ScreenPrivateMode::Origin => {
            active.origin_mode = enable;
            // Entering/leaving origin mode homes the cursor per DEC spec.
            active.cursor.row = if enable { active.scroll_top } else { 0 };
            ensure_cursor_row_exists(active, viewport);
            active.cursor.col = if enable {
                let cols = crate::screen::current_row_display_cols(active, viewport);
                active.left_margin.min(cols.saturating_sub(1))
            } else {
                0
            };
        }
        ScreenPrivateMode::Autowrap => {
            if enable && !active.autowrap {
                active.cursor.col = crate::screen::visible_cursor_column(active, viewport);
            }
            active.autowrap = enable;
        }
        ScreenPrivateMode::Keypad => active.app_keypad = enable,
        ScreenPrivateMode::CursorVisible => active.cursor_visible = enable,
        ScreenPrivateMode::AltScreen | ScreenPrivateMode::AltScreenClear => {
            let clear = mode == ScreenPrivateMode::AltScreenClear;
            if enable == active.is_alternate && !(enable && clear) {
                return;
            }
            // Unlike 1049 these switches share the live position in both
            // directions. Each screen still owns its saved cursor slot.
            let row = cursor_report_row(active, viewport);
            let col = crate::screen::visible_cursor_column(active, viewport);
            // xterm clears the alt buffer when leaving via 1047l so stale
            // content isn't re-shown the next time it's entered.
            if clear && !enable {
                clear_visible(active, viewport);
            }
            switch_screen(enable, active, stash, viewport);
            if clear && enable {
                clear_visible(active, viewport);
                reset_alt_entry_state(active, palette);
            }
            active.cursor.row = row.min(viewport.rows.saturating_sub(1));
            ensure_cursor_row_exists(active, viewport);
            let cols = crate::screen::current_row_display_cols(active, viewport);
            active.cursor.col = col.min(cols.saturating_sub(1));
        }
        ScreenPrivateMode::SaveCursor => {
            active.cursor_save_mode = enable;
            if enable {
                save_cursor_slot(active);
            } else {
                restore_cursor_slot(active, viewport, palette);
            }
        }
        ScreenPrivateMode::AltScreenSave => {
            if enable {
                let position = (!active.is_alternate).then(|| {
                    (
                        cursor_report_row(active, viewport),
                        crate::screen::visible_cursor_column(active, viewport),
                    )
                });
                // Save into primary's DECSC slot before swapping, so the
                // slot rides with primary into the stash and is there for
                // the round trip.
                if !active.is_alternate {
                    save_cursor_slot(active);
                }
                switch_screen(true, active, stash, viewport);
                active.grid.default_fg = palette.fg;
                active.grid.default_fg_source = ColorSource::Default;
                active.grid.default_bg = palette.bg;
                active.grid.default_bg_source = ColorSource::Default;
                clear_visible(active, viewport);
                reset_alt_entry_state(active, palette);
                if let Some((row, col)) = position {
                    active.cursor.row = row.min(viewport.rows.saturating_sub(1));
                    active.cursor.col = col.min(viewport.cols.saturating_sub(1));
                    ensure_cursor_row_exists(active, viewport);
                }
            } else if active.is_alternate {
                clear_visible(active, viewport);
                switch_screen(false, active, stash, viewport);
                restore_cursor_slot(active, viewport, palette);
            }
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

pub(crate) fn total_rows(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    viewport.rows + status_line_rows(screen)
}

pub(crate) fn status_line_row(screen: &Screen) -> Option<&Row> {
    if !status_line_visible(screen) {
        return None;
    }
    screen.status_line.as_ref().map(|status| &status.row)
}

pub(crate) fn status_line_input_caret_col(screen: &Screen) -> Option<u32> {
    (screen.active_display == ActiveDisplay::Status && status_line_visible(screen))
        .then_some(screen.status_line.as_ref()?.cursor.col)
}

/// Fit a buffer to the host window, accounting for its own status line.
pub(crate) fn viewport_for_screen(
    screen: &Screen,
    viewport: &Viewport,
    total_rows: u32,
) -> Viewport {
    Viewport {
        rows: total_rows.saturating_sub(status_line_rows(screen)).max(1),
        ..*viewport
    }
}

pub(crate) fn primary_screen_and_viewport_mut<'a>(
    active: &'a mut Screen,
    stash: &'a mut Screen,
    viewport: &Viewport,
) -> (&'a mut Screen, Viewport) {
    let total = total_rows(active, viewport);
    let primary = if active.is_alternate { stash } else { active };
    let view = viewport_for_screen(primary, viewport, total);
    (primary, view)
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
    use crate::test_support::place_test_image;
    use crate::view;

    fn visible_text(term: &Terminal) -> String {
        let mut s = String::new();
        let rows = term
            .pane
            .viewport
            .rows
            .min(term.pane.active.grid.rows.len() as u32);
        for r in 0..rows {
            let row = view::visible_row(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                r,
            )
            .unwrap();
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
    fn origin_mode_homes_within_a_double_width_row() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b#6\x1b[?69h\x1b[7;10s\x1b[?6h");
        assert_eq!(term.cursor(), (0, 4));

        term.process(b"X");
        assert_eq!(term.cell_char(0, 4), 'X');
    }

    #[test]
    fn origin_mode_cursor_restore_preserves_pending_wrap() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process(b"\x1b[?6habcd\x1b7\r\x1b8X");

        assert_eq!(term.cell_char(0, 3), 'd');
        assert_eq!(term.cell_char(1, 0), 'X');
    }

    #[test]
    fn absolute_cursor_restore_wraps_even_after_erasing_the_saved_row() {
        for setup in [b"abcd".as_slice(), b"\x1b[?69h\x1b[1;2s\x1b[1;4Hd"] {
            let mut term = TestTerm::new(4, 4, 10, 16, 8);
            term.process(setup);
            term.process(b"\x1b7\r\x1b[2K\x1b8X");

            assert_eq!(term.cell_char(0, 3), ' ');
            assert_eq!(term.cell_char(1, 0), 'X');
        }
    }

    #[test]
    fn origin_mode_cursor_restore_wraps_inside_horizontal_margins() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[?69h\x1b[2;5s\x1b[?6habcd\x1b7\r\x1b8X");

        assert_eq!(term.cell_char(0, 4), 'd');
        assert_eq!(term.cell_char(0, 5), ' ');
        assert_eq!(term.cell_char(1, 1), 'X');
    }

    #[test]
    fn absolute_cursor_restore_distinguishes_pending_wrap_from_a_position_outside_the_margin() {
        for (setup, restored_position, printed_at) in [
            (
                b"\x1b[1;5Hd\x1b7\r".as_slice(),
                b"\x1b[1;5R".as_slice(),
                (1, 1),
            ),
            (b"\x1b[1;6H\x1b7\rY", b"\x1b[1;6R", (0, 5)),
        ] {
            let mut term = TestTerm::new(8, 4, 10, 16, 8);
            term.process(b"\x1b[?69h\x1b[2;5s");
            term.process(setup);
            term.process(b"\x1b8\x1b[6nX");

            assert_eq!(term.take_pending_output(), restored_position);
            assert_eq!(term.cell_char(printed_at.0, printed_at.1), 'X');
        }
    }

    #[test]
    fn hard_reset_breaks_the_soft_wrap_from_retained_scrollback() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"abcde\r\n");
        assert!(term.pane.active.grid.rows[0].wrapped);

        term.process(b"\x1bcX");
        let history_row = &term.pane.active.grid.rows[0];
        assert_eq!(history_row.cells.concat(), "abcd");
        assert!(!history_row.wrapped);
        assert_eq!(history_row.wrap_end, None);

        term.resize(8, 2);
        assert_eq!(
            term.pane.active.grid.rows[0].cells.concat().trim_end(),
            "abcd"
        );
        assert_eq!(term.pane.active.grid.rows[1].cells.concat().trim_end(), "X");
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
                assert_eq!(term.pane.active.archive.blocks().len(), 1);
            }
            let top = if archived { 3 } else { 2 };
            let offset =
                super::rendered_scrollback_len(&term.pane.active, &term.pane.viewport) - top;
            term.set_viewport_offset(offset);
            assert!(top_line(&mut term).starts_with("02abcd"));
            term.resize(6, 3);
            assert_eq!(top_line(&mut term), "02abcd");
            term.resize(12, 3);
            assert!(top_line(&mut term).starts_with("02abcdefgh"));
            term.set_viewport_offset(0);
            term.resize(6, 3);
            assert_eq!(term.viewport_offset(), 0);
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
            let link = term.visible_row(0).meta[3].link;
            term.inner.update_search(SearchAction::Open);
            term.inner
                .update_search_with_deadline(SearchAction::Append(text), utils41::Instant::now());
            assert!(term.view.search.results_pending());
            term.inner.refresh_search_for_test(None);
            assert_eq!(term.view.search.matches().len(), 1);

            term.resize(3, 4);
            let first = term.visible_row(0);
            assert_eq!(first.line_attr, super::row::LineAttr::DoubleWidth);
            assert_eq!(first.wrap_end, Some(2));
            assert_eq!(&first.cells[..2], &["界", ""]);
            term.inner.refresh_search_for_test(None);
            assert_eq!(term.view.search.matches().len(), 1);
            let start = start_selection(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                0,
                0,
                SelectionMode::Char,
            )
            .unwrap();
            let selection = extend_selection(
                &start,
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                2,
                last_row,
            );
            assert_eq!(
                crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
                Some(text),
            );
            if last_row == 2 {
                let row = term.visible_row(1);
                assert_eq!(row.wrap_end, Some(2));
                assert_eq!(row.meta[1].space(), super::row::CellSpace::Printed);
                assert!(row.meta[1].attrs.contains(CellAttrs::BOLD));
                assert!(link.is_some());
                assert_eq!(row.meta[1].link, link);
            }

            term.resize(16, 4);
            assert!(visible_row_text(&term, 0).starts_with(text));
            term.inner.refresh_search_for_test(None);
            assert_eq!(term.view.search.matches().len(), 1);
        }
    }

    #[test]
    fn a_sized_text_continuation_replaces_previously_printed_spaces() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[2;1Habc ");
        assert_eq!(
            term.visible_row(1).meta[3].space(),
            super::row::CellSpace::Printed
        );
        term.process(b"\x1b[1;4H\x1b]66;s=2:w=2;AB\x07");
        let row = term.visible_row(1);
        assert!(row.sized_text_at(3).is_some());
        assert_ne!(row.meta[3].space(), super::row::CellSpace::Printed);
    }

    #[test]
    fn reading_position_survives_output_and_command_archival() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ cmd\x1b]133;B\x07\r\n\x1b]133;C\x07one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let viewport_top = |term: &TestTerm| {
            crate::navigation::rendered_view_top(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                3,
            )
        };
        term.set_viewport_offset(1);
        let reading_top = viewport_top(&term);
        term.process(b"\r\nsix");
        assert_eq!(viewport_top(&term), reading_top);
        term.process(b"\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ ");
        assert_eq!(viewport_top(&term), reading_top);
        assert_eq!(term.pane.active.archive.blocks().len(), 1);

        term.set_viewport_offset(0);
        let live_top = viewport_top(&term);
        term.process(b"\r\nnew line");
        assert!(viewport_top(&term) > live_top);
        assert_eq!(term.viewport_offset(), 0);
    }

    #[test]
    fn erase_to_start_resets_full_rows_and_keeps_the_cursor_row_double_width() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b#6old\x1b[2;1H\x1b#6abcd\x1b[3;1Hkeep");
        term.process(b"\x1b[2;2H\x1b[1J");

        assert_eq!(term.row_text(0), "        ");
        assert_eq!(term.row_text(1), "  cd    ");
        assert_eq!(
            term.visible_row(1).line_attr,
            super::row::LineAttr::DoubleWidth
        );
        assert_eq!(term.row_text(2), "keep    ");

        term.process(b"\x1b[1;1Habcdef");
        assert_eq!(term.row_text(0), "abcdef  ");
        assert_eq!(term.visible_row(0).line_attr, super::row::LineAttr::Normal);
        assert_eq!(term.row_text(1), "  cd    ");
    }

    #[test]
    fn selective_erase_to_start_keeps_protected_text_and_double_width() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b#6\x1b[1\"qP\x1b[0\"qold\x1b[2;1H\x1b[?1J");

        assert_eq!(term.row_text(0), "P       ");
        assert_eq!(
            term.visible_row(0).line_attr,
            super::row::LineAttr::DoubleWidth
        );
    }

    #[test]
    fn double_width_discards_hidden_cells_and_reflows_only_printed_text() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"abcd\x1b[1mefgh\x1b#6\x1b#5");
        assert_eq!(term.row_text(0), "abcd    ");
        assert!(
            term.visible_row(0).meta[4..]
                .iter()
                .all(|cell| cell.attrs.is_empty())
        );

        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b#6ABC DEF");
        assert_eq!(term.visible_row(0).wrap_end, Some(4));
        let selection = start_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        )
        .unwrap();
        let selection = extend_selection(
            &selection,
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            2,
            1,
        );
        assert_eq!(
            crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
            Some("ABC DEF")
        );
        term.resize(10, 4);
        assert_eq!(&term.row_text(0)[..5], "ABC D");
        assert!(term.row_text(1).starts_with("EF"));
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
    fn resets_do_not_turn_autowrap_off_at_the_edge_into_pending_wrap() {
        for reset in [b"\x1b[!p".as_slice(), b"\x1b[64;1\"p"] {
            for (setup, row) in [
                (b"\x1b[?7labcd".as_slice(), "abcX"),
                (b"\x1b[?69h\x1b[2;3s\x1b[2G\x1b[?7lab", " aX "),
            ] {
                let mut term = TestTerm::new(4, 3, 0, 16, 8);
                term.process(setup);
                term.process(reset);
                term.process(b"X");
                assert_eq!(term.row_text(0), row);
                assert_eq!(term.row_text(1), "    ");
                assert!(!term.visible_row(0).wrapped);
            }
        }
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
        assert!(!term.pane.active.origin_mode);
        assert_eq!(term.cell_char(0, 0), 'q');
        assert!(term.visible_row(0).meta[0].attrs.is_empty());
        assert_eq!(term.visible_row(0).meta[0].bg, term.pane.colors.palette.bg);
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
    fn resizing_mixed_rows_restores_a_clipped_wide_continuation() {
        let mut term = TestTerm::new(8, 6, 10, 16, 8);
        term.process("界Z\x1b]66;s=2;A\x07".as_bytes());
        assert_eq!(term.visible_row(0).sized_text()[0].size.rows(), 2);

        term.resize(1, 6);
        assert_eq!(term.visible_row(0).cells(), &["界"]);
        assert!(term.visible_row(0).clipped_wide);
        assert_eq!(term.visible_row(1).cells(), &["Z"]);

        term.resize(8, 6);
        assert_eq!(&term.visible_row(0).cells()[..3], &["界", "", "Z"]);
        term.process(b"X");
        assert_eq!(&term.visible_row(0).cells()[..4], &["界", "", "Z", "X"]);
    }

    #[test]
    fn rectangle_fill_replaces_a_clipped_wide_cell_before_widening() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process("界".as_bytes());
        term.resize(1, 4);
        assert!(term.visible_row(0).clipped_wide);
        term.process(b"\x1b[88;1;1;1;1$x");

        term.resize(4, 4);

        assert_eq!(term.visible_row(0).cells(), &["X", " ", " ", " "]);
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
            assert_ne!(
                term.visible_row(0).meta[3].bg,
                term.visible_row(0).meta[4].bg
            );
            term.process(b"\x1b[0m");
            term.resize(4, 2);

            assert_eq!(visible_row_text(&term, 0), "old ");
            assert_eq!(visible_row_text(&term, 1), "now ");
            if scrollback != 0 {
                assert_eq!(term.pane.active.grid.rows[0].cells(), &["l", "o", "g", " "]);
            }
        }
    }

    #[test]
    fn resizing_multiline_text_keeps_styled_spaces_and_pending_wrap() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[42m  \x1b[0m");
        let green = term.visible_row(0).meta[2].bg;
        term.resize(4, 4);
        assert_eq!(
            term.visible_row(0).meta[2..]
                .iter()
                .map(|cell| cell.bg)
                .collect::<Vec<_>>(),
            [green, green]
        );
        term.process(b"X");
        assert_eq!(term.visible_row(0).cells()[3], " ");
        assert_eq!(term.visible_row(1).cells()[2], "X");
    }

    #[test]
    fn widening_multiline_text_keeps_printed_spaces_in_the_wrapped_lower_row() {
        let mut term = TestTerm::new(6, 4, 10, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\r\nbc  Z");

        term.resize(8, 4);

        assert_eq!(visible_row_text(&term, 1), "  bc  Z ");
        let start = start_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            2,
            1,
            SelectionMode::Char,
        )
        .unwrap();
        let selection = extend_selection(
            &start,
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            6,
            1,
        );
        assert_eq!(
            crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
            Some("bc  Z"),
        );
        term.inner.update_search(crate::view::SearchAction::Open);
        term.inner
            .update_search(crate::view::SearchAction::Append("bc  Z"));
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches().len(), 1);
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
        view::status_line_row(&term.pane.active).map(|row| row.cells.concat())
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
        term.pane.active.grid.rows[row]
            .cells
            .iter()
            .map(|cell| cell.as_str())
            .collect()
    }

    pub(super) fn run_command_block(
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

    #[test]
    fn alt_screen_1049_hides_primary_and_restores() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"hello");
        term.process(b"\x1b[?1049h");

        assert!(term.on_alt_screen());
        assert_eq!(term.pane.active.cursor.row, 0);
        assert_eq!(term.pane.active.cursor.col, 5);
        assert!(
            !visible_text(&term).contains("hello"),
            "alt screen should be blank, got {:?}",
            visible_text(&term)
        );

        term.process(b"\x1b[HWORLD");
        assert!(visible_text(&term).contains("WORLD"));

        term.process(b"\x1b[?1049l");

        assert!(!term.on_alt_screen());
        assert!(visible_text(&term).contains("hello"));
        assert_eq!(term.pane.active.cursor.col, 5);
        assert_eq!(term.pane.active.cursor.row, 0);
    }

    #[test]
    fn alt_screen_1049_reset_on_primary_keeps_current_cursor() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"before\x1b[?1049hALT\x1b[?1049l-after\x1b[?1049l!");
        assert!(!term.on_alt_screen());
        assert_eq!(term.row_text(0).trim_end(), "before-after!");
    }

    #[test]
    fn screen_switch_clears_selection() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"primary");
        term.view.selection = start_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.view.selection = extend_selection(
            term.view.selection.as_ref().unwrap(),
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            6,
            0,
        );

        term.process(b"\x1b[?1049h");

        assert!(term.on_alt_screen());
        assert!(term.view.selection.is_none());

        term.process(b"alt");
        term.view.selection = start_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.view.selection = extend_selection(
            term.view.selection.as_ref().unwrap(),
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            2,
            0,
        );
        assert!(term.has_selection());

        term.process(b"\x1b[?1049l");

        assert!(!term.on_alt_screen());
        assert!(term.view.selection.is_none());
    }

    #[test]
    fn decssdt_uses_one_physical_row_for_status_line() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);

        assert_eq!(term.pane.viewport.rows, 4);
        assert_eq!(term.total_rows(), 4);

        term.process(b"\x1b[2$~");

        assert!(term.status_line_visible());
        assert_eq!(term.pane.viewport.rows, 3);
        assert_eq!(term.total_rows(), 4);

        term.process(b"\x1b[0$~");

        assert!(!term.status_line_visible());
        assert_eq!(term.pane.viewport.rows, 4);
        assert_eq!(term.total_rows(), 4);
    }

    #[test]
    fn decssdt_keeps_the_only_row_available_for_main_output() {
        let mut term = TestTerm::new(8, 1, 100, 16, 8);

        term.process(b"\x1b[2$~\x1b[1$}status\x1b[0$}main");

        assert!(!term.status_line_visible());
        assert_eq!(term.total_rows(), 1);
        assert_eq!(term.pane.viewport.rows, 1);
        assert!(visible_text(&term).contains("main"));

        term.allow_host_resize();
        term.process(b"\x1b[24*|");

        assert!(term.status_line_visible());
        assert_eq!(term.pane.viewport.rows, 24);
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
        assert_eq!(term.pane.viewport.rows, 1);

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

        assert_eq!(term.pane.viewport.rows, 1);
        assert!(!view::status_line_visible(&term.pane.active));
        term.resize(8, 2);
        assert_eq!(term.pane.viewport.rows, 1);
        assert!(view::status_line_visible(&term.pane.active));
        term.resize(8, 0);
        assert_eq!(term.pane.viewport.rows, 1);
        assert!(!view::status_line_visible(&term.pane.active));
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

        assert_eq!(term.pane.active.grid.rows.len(), 2);
        assert_eq!(term.pane.active.grid.rows[0].cells.concat(), "abc  ");
        assert_eq!(term.pane.active.grid.rows[1].cells.concat(), "def  ");
        assert_eq!(term.pane.active.cursor.row, 1);
        assert_eq!(term.pane.active.cursor.col, 3);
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
            assert_eq!(term.pane.active.grid.rows.len(), 1);
            let cursor = term.cursor();
            term.process(image.as_bytes());
            assert_eq!(term.cursor(), cursor);
            assert_eq!(term.pane.active.grid.rows.len(), 1);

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
                view::cursor_viewport_row(&term.pane.active, &term.pane.viewport),
                5
            );
            let image = compact_block_images(&term).pop().unwrap();
            assert_eq!((image.screen_row, image.display_height), (2, 48));
            assert_eq!(image.clip_bottom_row, None);

            term.process(b"\r\x1b]133;A\x07next");
            let block = term.pane.active.archive.blocks().back().unwrap();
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
        assert_eq!(term.pane.active.grid.rows.len(), 1);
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
        assert_eq!(term.pane.active.grid.rows.len(), 1);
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
        assert_eq!(term.pane.active.archive.rendered_rows(), 2);
        assert_eq!(term.pane.active.grid.rows.len(), 1);
        assert_eq!(
            view::rendered_rows_len(&term.pane.active, &term.pane.viewport),
            7
        );
        assert!(compact_block_images(&term).iter().any(|image| {
            image.kitty_image_id == Some(8) && image.screen_row == 1 && image.screen_col == 1
        }));

        term.process(b"\x1b]133;A\x07new");
        assert_eq!(term.pane.active.archive.blocks()[0].grid.rows.len(), 1);
        assert_eq!(term.pane.active.archive.blocks()[1].grid.rows.len(), 1);
        assert_eq!(term.pane.active.grid.rows.len(), 1);
        term.process(b"\x1b_Ga=d,d=i,i=42,p=11,q=2\x1b\\");
        assert_eq!(
            view::rendered_rows_len(&term.pane.active, &term.pane.viewport),
            5
        );
        assert!(compact_block_images(&term).is_empty());
    }

    #[test]
    fn oversized_stationary_image_is_bounded_when_an_image_only_block_is_archived() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,r=20,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.cursor(), (0, 0));
        assert_eq!(
            super::active_block_rendered_rows_len_for_viewport(
                &term.pane.active,
                &term.pane.viewport
            ),
            4
        );

        term.process(b"\x1b]133;A\x07next");
        let block = term.pane.active.archive.blocks().back().unwrap();
        assert_eq!(block.grid.rows.len(), 4);
        assert_eq!(block.images.len(), 1);
        assert_eq!(term.pane.active.archive.rendered_rows(), 5);
        assert_eq!(term.pane.active.grid.rows.len(), 1);
        assert_eq!(term.cursor(), (0, 4));

        let image = compact_block_images(&term).pop().unwrap();
        assert_eq!(image.screen_row, -2);
        assert_eq!(image.display_height, 320);
        assert_eq!(image.clip_bottom_row, Some(2));

        assert_eq!(term.scroll_viewport_up(2), 2);
        let image = compact_block_images(&term).pop().unwrap();
        assert_eq!(image.screen_row, 0);
        assert_eq!(image.clip_bottom_row, Some(4));
    }

    #[test]
    fn stationary_images_preserve_the_reading_position_while_growing_and_shrinking() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"zero\r\none\r\ntwo\r\nthree\x1b]133;A\x07next");
        let viewport = term.pane.viewport;
        assert_eq!(term.scroll_viewport_up(1), 1);
        let top = crate::navigation::rendered_view_top(
            &term.pane.active,
            &viewport,
            term.viewport_offset(),
            4,
        );

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=99,r=4,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.viewport_offset(), 4);
        assert_eq!(
            crate::navigation::rendered_view_top(
                &term.pane.active,
                &viewport,
                term.viewport_offset(),
                4
            ),
            top
        );

        term.process(b"\x1b_Ga=d,d=i,i=99,q=2\x1b\\");
        assert_eq!(term.viewport_offset(), 1);
        assert_eq!(
            crate::navigation::rendered_view_top(
                &term.pane.active,
                &viewport,
                term.viewport_offset(),
                4
            ),
            top
        );
    }

    fn compact_block_images(term: &TestTerm) -> Vec<crate::VisibleImage> {
        view::visible_images(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            &term.pane.colors.palette,
            utils41::Instant::now(),
        )
        .collect()
    }

    #[test]
    fn processing_bottom_aligns_short_history_after_trim_without_padding_state() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.pane
            .active
            .grid
            .rows
            .as_deque_mut_reset_index()
            .truncate(2);
        term.pane.active.grid.rows[0].cells[0] = smol_str::SmolStr::new_inline("A");
        term.pane.active.grid.rows[1].cells[0] = smol_str::SmolStr::new_inline("B");
        term.pane.active.cursor.row = 1;

        term.process(b"\x1b[3J");

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "A    ");
        assert_eq!(visible_row_text(&term, 1), "B    ");
        assert_eq!(term.pane.active.cursor.row, 1);
    }

    #[test]
    fn processing_saved_line_trim_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");
        term.process(b"\n");
        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 1);

        term.process(b"\x1b[3J");

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        let viewport = term.pane.viewport;
        let scrolled = term.scroll_viewport_up(viewport.rows);
        assert_eq!(scrolled, 0);
    }

    #[test]
    fn processing_terminfo_clear_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");
        term.process(b"\n");

        term.process(b"\x1b[H\x1b[2J\x1b[3J");

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        assert_eq!(term.pane.active.cursor.row, 0);
    }

    #[test]
    fn processing_powershell_clear_recording_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(24, 4, 100, 16, 8);
        term.process(
            b"old one\nold two\nold three\nold four\nold five\nold six\nold seven\nold eight\n",
        );
        assert!(term.pane.active.grid.scrollback_len(&term.pane.viewport) > 0);

        term.process(
            b"\x1b]133;C\x07\x1b[?1l\x1b[H\x1b[2J\x1b[3J\x1b[?1h\x1b=\
              \x1b]0;\x07\x1b[6n\x1b]133;A\x07PS> \x1b]133;B\x07\x1b[?1h\x1b[6n",
        );

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        let viewport = term.pane.viewport;
        let scrolled = term.scroll_viewport_up(viewport.rows);
        assert_eq!(scrolled, 0);
        term.set_viewport_offset(0);
        assert_eq!(visible_row_text(&term, 0), "PS>                     ");
        assert_eq!(visible_row_text(&term, 3), "                        ");
        assert_eq!(term.pane.active.cursor.row, 0);
    }

    #[test]
    fn processing_clear_allows_future_cursor_row_writes_without_padding() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"old one\nold two\nold three\nold four\nold five\nold six\n");

        term.process(b"\x1b[H\x1b[2J\x1b[3J\x1b[4;1HBOT");

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "     ");
        assert_eq!(visible_row_text(&term, 1), "     ");
        assert_eq!(visible_row_text(&term, 2), "     ");
        assert_eq!(visible_row_text(&term, 3), "BOT  ");
        assert_eq!(term.pane.active.cursor.row, 3);
    }

    #[test]
    fn processing_app_mode_clear_preserves_top_origin_rows() {
        let mut term = TestTerm::new(10, 6, 100, 16, 8);
        term.process(b"old one\nold two\nold three\nold four\nold five\nold six\n");

        term.process(b"\x1b[?1h\x1b=\x1b[?25l\x1b[H\x1b[2Jtop\r\nTasks");

        assert!(
            term.pane.active.grid.scrollback_len(&term.pane.viewport) < term.pane.viewport.rows
        );
        assert_eq!(visible_row_text(&term, 0), "top       ");
        assert_eq!(visible_row_text(&term, 1), "Tasks     ");
        assert_eq!(visible_row_text(&term, 2), "          ");
        assert_eq!(visible_row_text(&term, 5), "          ");
    }

    #[test]
    fn processing_visible_only_clear_does_not_pad_terminal_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);

        term.process(b"\x1b[H\x1b[2J");

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        assert_eq!(term.pane.active.cursor.row, 0);
    }

    #[test]
    fn processing_does_not_pad_short_alt_screen_history() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        term.pane
            .active
            .grid
            .rows
            .as_deque_mut_reset_index()
            .truncate(2);
        term.pane.active.grid.rows[0].cells[0] = smol_str::SmolStr::new_inline("A");
        term.pane.active.grid.rows[1].cells[0] = smol_str::SmolStr::new_inline("B");
        term.pane.active.cursor.row = 1;

        term.process(b"\x1b[3J");

        assert_eq!(term.pane.active.grid.rows.len(), 2);
        assert_eq!(grid_row_text(&term, 0), "A    ");
        assert_eq!(grid_row_text(&term, 1), "B    ");
        assert_eq!(term.pane.active.cursor.row, 1);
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
            assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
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
            assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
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
    fn relative_tabs_use_the_current_origin() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[2;4r\x1b[?6h");
        term.process(b"\x1b[HA\x1b[H\tT");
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

            let start = start_selection(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                0,
                0,
                SelectionMode::Char,
            )
            .unwrap();
            let selection = extend_selection(
                &start,
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                0,
                1,
            );
            assert_eq!(
                crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
                Some(expected),
            );
            term.inner.update_search(crate::view::SearchAction::Open);
            term.inner
                .update_search(crate::view::SearchAction::Append(expected));
            term.inner.refresh_search_for_test(None);
            assert_eq!(term.view.search.matches().len(), 1);
            term.resize(10, 4);
            assert_eq!(visible_row_text(&term, 0).trim_end(), expected);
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
    fn csi_scroll_up_after_resize_preserves_ejected_row() {
        for command in [b"\x1b[S".as_slice(), b"\x1b[1;4r\x1b[S"] {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"AAAAA\r\nBBBBB");
            term.resize(5, 5);

            term.process(command);

            assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 1);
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

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        assert_eq!(visible_row_text(&term, 0), "BBBBB");
        assert_eq!(visible_row_text(&term, 4), "     ");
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

        let direct_row = direct.pane.active.images.values().next().unwrap().row;
        let requested_row = requested.pane.active.images.values().next().unwrap().row;
        assert_eq!(direct_row, 21);
        assert_eq!(requested_row, direct_row);
        assert_eq!(visible_row_text(&requested, requested_row as u32), "image");
    }

    #[test]
    fn rendered_alternate_screen_links_follow_both_rows_after_scroll() {
        let mut term = TestTerm::new(5, 2, 100, 16, 8);
        term.process(b"\x1b[?1049hfirst\r\n\x1b]8;;https://one.example\x1b\\A\r\n\x1b]8;;https://two.example\x1b\\B");
        for (row, url) in [(0, "https://one.example"), (1, "https://two.example")] {
            assert_eq!(
                crate::view::rendered_hyperlink_at(
                    &term.pane.active,
                    &term.pane.viewport,
                    term.viewport_offset(),
                    &term.pane.hyperlinks,
                    row,
                    0
                ),
                Some(url)
            );
        }
    }

    #[test]
    fn alt_screen_hyperlink_lookup_handles_implicit_blank_rows_after_resize() {
        let mut term = TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b]8;;https://example.com\x1b\\A\x1b]8;;\x1b\\");
        term.resize(5, 5);

        assert_eq!(term.hyperlink_at(0, 0), Some("https://example.com"));
        let blank_row = crate::selection::active_screen_row_at_viewport_row(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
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

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 1);
        assert_eq!(grid_row_text(&term, 0), "AAAAA");
        assert_eq!(visible_row_text(&term, 0), "BBBBB");
        assert_eq!(visible_row_text(&term, 4), "     ");
    }

    #[test]
    fn primary_top_origin_partial_scroll_region_preserves_ejected_line_in_scrollback() {
        let mut term = TestTerm::new(5, 4, 100, 16, 8);
        term.process(b"\x1b[1;1HAAAAA\x1b[2;1HBBBBB\x1b[3;1HCCCCC\x1b[4;1HDDDDD");
        let start = start_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            3,
            SelectionMode::Char,
        )
        .unwrap();
        let selection = extend_selection(
            &start,
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            4,
            3,
        );
        assert_eq!(
            crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
            Some("DDDDD"),
        );
        term.set_selection(selection);

        term.process(b"\x1b[1;3r\x1b[3;1H\n");

        assert!(term.selection().is_none());
        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 1);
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

        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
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
        assert_eq!(term.pane.viewport.cols, 12);
        assert_eq!(term.pane.viewport.rows, 5);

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
        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
    }

    #[test]
    fn decsc_decrc_restores_cursor_and_colors() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b[3;5H");
        term.process(b"\x1b[31m");
        term.process(b"\x1b7");
        let saved_fg = term.pane.active.pen.fg;
        term.process(b"\x1b[1;1H\x1b[32m");
        term.process(b"\x1b8");

        assert_eq!(term.pane.active.cursor.row, 2);
        assert_eq!(term.pane.active.cursor.col, 4);
        assert_eq!(term.pane.active.pen.fg, saved_fg);
    }

    #[test]
    fn mode_47_does_not_save_cursor() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b[2;3H");
        term.process(b"\x1b[?47h");
        term.process(b"\x1b[1;1H");
        term.process(b"\x1b[?47l");

        assert_eq!(term.pane.active.cursor.row, 0);
        assert_eq!(term.pane.active.cursor.col, 0);
        assert!(term.pane.active.saved_cursor.is_none());
    }

    #[test]
    fn alt_screen_entry_clears_alt_images() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[?1049h");
        assert!(term.on_alt_screen());
        let id = place_test_image(&mut term, 3, 0, 16);

        term.process(b"\x1b[?1049l");
        assert!(!term.on_alt_screen());
        term.process(b"\x1b[?1049h");

        assert!(!term.pane.active.images.contains_key(&id));
    }

    #[test]
    fn alt_screen_reentry_resets_cursor_and_pen_state() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[3;4H\x1b[30;46m");
        term.process(b"\x1b[?25l");
        term.process(b"\x1b[?1049l");
        term.process(b"\x1b[?1049h");

        assert_eq!(term.pane.active.cursor.row, 0);
        assert_eq!(term.pane.active.cursor.col, 0);
        assert_eq!(term.pane.active.pen.fg, term.pane.colors.palette.fg);
        assert_eq!(term.pane.active.pen.fg_index, ColorSource::Default);
        assert_eq!(term.pane.active.pen.bg, term.pane.colors.palette.bg);
        assert_eq!(term.pane.active.pen.bg_index, ColorSource::Default);
        assert_eq!(
            term.pane.active.pen.attrs,
            font41::attrs::CellAttrs::default()
        );
        assert_eq!(term.pane.active.pen.underline_color, None);
        assert!(term.pane.active.cursor_visible);
    }

    #[test]
    fn alt_screen_1049_reentry_routes_output_to_the_main_display() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(
            b"\x1b[?1049h\x1b[2$~\x1b[1$}\x1b[1;31;44;58;5;12m\x1b]8;;https://example.org\x1b\\OLD\x1b7",
        );
        assert_eq!(status_line_text(&term).unwrap().trim_end(), "OLD");

        term.process(b"\x1b[?1049l\x1b[?1049hMAIN");
        assert_eq!(term.row_text(0), "MAIN    ");
        assert_eq!(status_line_text(&term).unwrap().trim_end(), "");

        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(
            status
                .row
                .meta
                .iter()
                .map(|cell| cell.bg)
                .collect::<Vec<_>>(),
            [term.pane.colors.palette.status_line_bg(); 8]
        );
        assert_eq!(status.saved_cursor, None);

        term.process(b"\x1b[1$}\x1b[b\x1b8NEW");
        assert_eq!(status_line_text(&term).unwrap().trim_end(), "NEW");
        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(
            status.row.meta[0].fg,
            term.pane.colors.palette.status_line_fg()
        );
        assert_eq!(
            status.row.meta[0].bg,
            term.pane.colors.palette.status_line_bg()
        );
        assert_eq!(status.row.meta[0].attrs, CellAttrs::empty());
        assert_eq!(status.row.meta[0].underline_color, None);
        assert_eq!(status.row.meta[0].link, None);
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
                assert_eq!(
                    row.meta.iter().map(|cell| cell.bg).collect::<Vec<_>>(),
                    [Srgb::new(0x23, 0x45, 0x67); 4]
                );
                assert_eq!(
                    row.meta
                        .iter()
                        .map(|cell| cell.bg_index())
                        .collect::<Vec<_>>(),
                    [ColorSource::Default; 4]
                );
            }

            term.process(b"A\x1b]10;#456789\x07\x1b]11;#56789a\x07");
            let row = term.visible_row(0);
            assert_eq!(row.meta[0].fg, Srgb::new(0x45, 0x67, 0x89));
            assert_eq!(
                row.meta.iter().map(|cell| cell.bg).collect::<Vec<_>>(),
                [Srgb::new(0x56, 0x78, 0x9a); 4]
            );
            assert_eq!(
                row.meta
                    .iter()
                    .map(|cell| cell.bg_index())
                    .collect::<Vec<_>>(),
                [ColorSource::Default; 4]
            );

            term.process(b"\x1b[?1049lQ");
            assert_eq!(term.cursor(), (0, 2));
            assert_eq!(term.row_text(0), "PQ  ");
            assert_eq!(term.pane.active.pen.fg_index, ColorSource::Indexed(1));
            assert_eq!(term.pane.active.pen.bg_index, ColorSource::Indexed(196));
            assert!(term.pane.active.pen.attrs.contains(CellAttrs::BOLD));

            term.process(b"\x1b[2K");
            assert_eq!(
                term.visible_row(0)
                    .meta
                    .iter()
                    .map(|cell| cell.bg)
                    .collect::<Vec<_>>(),
                [Srgb::new(0x34, 0x56, 0x78); 4]
            );
        }
    }

    #[test]
    fn legacy_screen_switches_share_position_without_overwriting_saved_cursor() {
        for mode in [47, 1047] {
            let mut term = TestTerm::new(8, 3, 20, 16, 8);
            term.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[?1048h");
            term.process(format!("\x1b[?{mode}hXY\x1b[?{mode}h\x1b[?{mode}lZ").as_bytes());
            assert_eq!(term.row_text(2), "five  Z ");
            term.process(b"\x1b[?1048l!\x1b[?47h");
            assert_eq!(
                term.row_text(2),
                if mode == 47 { "    XY  " } else { "        " }
            );
            term.process(b"\x1b[?47l");
            assert_eq!(term.row_text(2), "five! Z ");
        }
    }

    #[test]
    fn alt_screen_47_and_1047_keep_their_buffer_switch_semantics() {
        let mut term = TestTerm::new(4, 3, 0, 16, 8);
        term.process(b"\x1b[?47h\x1b[46m\x1b[2KA\x1b[?47l\x1b[?47h");
        let bg = term.pane.colors.palette.indexed_color(6);
        assert_eq!(term.row_text(0), "A   ");
        assert_eq!(
            term.visible_row(0)
                .meta
                .iter()
                .map(|cell| cell.bg)
                .collect::<Vec<_>>(),
            [bg; 4]
        );

        term.process(b"\x1b[?1047l\x1b[?47h");
        assert_eq!(term.row_text(0), "    ");
        assert_eq!(
            term.visible_row(0)
                .meta
                .iter()
                .map(|cell| cell.bg)
                .collect::<Vec<_>>(),
            [bg; 4]
        );
    }

    #[test]
    fn dectcem_hides_and_shows_cursor() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        assert!(term.pane.active.cursor_visible, "default must be visible");
        term.process(b"\x1b[?25l");
        assert!(!term.pane.active.cursor_visible);
        term.process(b"\x1b[?25h");
        assert!(term.pane.active.cursor_visible);
    }

    #[test]
    fn dectcem_state_is_per_screen() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[?25l");
        term.process(b"\x1b[?1049h");
        assert!(term.pane.active.cursor_visible);
        term.process(b"\x1b[?1049l");
        assert!(!term.pane.active.cursor_visible);
    }

    #[test]
    fn ris_clears_visible_and_resets_cursor() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"hello\x1b[5;5H");
        term.process(b"\x1bc");

        assert_eq!(term.pane.active.cursor.row, 0);
        assert_eq!(term.pane.active.cursor.col, 0);
        for r in term.pane.active.grid.rows.iter().rev().take(3) {
            assert_eq!(r.content_len(), 0);
        }
    }

    #[test]
    fn ris_returns_to_primary_screen() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        assert!(term.on_alt_screen());
        term.process(b"\x1bc");
        assert!(!term.on_alt_screen());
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
            term.inner.pane.active.grid.rows.len() >= term.inner.pane.viewport.rows as usize,
            "active grid shorter than viewport: len={} rows={}",
            term.inner.pane.active.grid.rows.len(),
            term.inner.pane.viewport.rows
        );
        for row in 0..term.inner.pane.viewport.rows {
            assert!(
                view::visible_row(
                    &term.inner.pane.active,
                    &term.inner.pane.viewport,
                    term.inner.viewport_offset(),
                    row
                )
                .is_some()
            );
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

        assert!(!term.pane.modes.bracketed_paste);
        assert!(!term.pane.modes.focus_reporting);
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Off);
        assert!(term.pane.active.cursor_visible);
    }

    #[test]
    fn ris_preserves_scrollback() {
        let mut term = TestTerm::new(4, 2, 100, 16, 8);
        for _ in 0..5 {
            term.process(b"x\r\n");
        }
        let rows_before = term.pane.active.grid.rows.len();
        assert!(rows_before > 2, "setup should have produced scrollback");

        term.process(b"\x1bc");

        assert_eq!(term.pane.active.grid.rows.len(), rows_before);
    }

    #[test]
    fn ris_preserves_archived_commands_until_scrollback_is_erased() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        for command in 0..3 {
            run_command_block(&mut term, &format!("cmd{command}"), 2);
        }
        term.process(b"\x1b]133;A\x07$ next\x1b]133;B\x07");
        term.process(b"\x1bc");
        term.scroll_viewport_up(100);
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert!(
            snapshot
                .rows
                .iter()
                .any(|row| row.cells.concat().contains("cmd0-out0"))
        );

        term.process(b"\x1b[3J");
        assert!(term.pane.active.archive.blocks().is_empty());
    }

    #[test]
    fn full_resets_clear_activity_but_soft_reset_does_not() {
        for reset in [b"\x1bc".as_slice(), b"\x1b[123+p", b"\x1b[4;1y"] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b]9;4;1;50\x07");
            term.process(b"\x1b[!p");
            assert_eq!(term.pane.activity.for_tab().unwrap().progress, Some(50));
            term.process(reset);
            assert!(term.pane.activity.for_tab().is_none());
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
