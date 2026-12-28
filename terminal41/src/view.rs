use utils41::Instant;

use crate::HyperlinkRegistry;
use crate::Row;
use crate::Screen;
use crate::StatusDisplayKind;
use crate::TerminalMetadata;
use crate::Viewport;
use crate::VisibleImage;
#[cfg(test)]
use crate::navigation::PromptTarget;
use crate::prompt;
use crate::screen;
use crate::screen::row::CellSpace;
use crate::selection;

/// A command boundary or bookmark relative to the current viewport.
pub enum ScrollTarget {
    PreviousMark,
    NextMark,
    PreviousPrompt,
    NextPrompt,
    PreviousCommand,
    PreviousFailedCommand,
    PreviousSuccessfulCommand,
}

/// An edit or navigation step in the terminal's search interface.
pub enum SearchAction<'a> {
    /// Start a new literal search and clear any selection left by the previous
    /// one.
    Open,
    /// Start a new regex search and clear any selection left by the previous
    /// one.
    OpenRegex,
    /// Toggle between literal and regex search while keeping the current query.
    ToggleRegex,
    /// Close search and select the focused match for copying, if there is one.
    Close,
    Append(&'a str),
    Backspace,
    Previous,
    Next,
}

impl crate::Terminal {
    /// Scroll into history and invalidate the rows whose presentation changed.
    pub fn scroll_viewport_up(
        &mut self,
        lines: u32,
    ) -> u32 {
        self.view.scroll_viewport_up(&self.pane, lines)
    }

    /// Scroll toward the live bottom and invalidate changed rows.
    pub fn scroll_viewport_down(
        &mut self,
        lines: u32,
    ) -> u32 {
        self.view.scroll_viewport_down(&self.pane, lines)
    }

    /// Move to a bounded scrollback offset and invalidate changed rows.
    pub fn set_viewport_offset(
        &mut self,
        offset: u32,
    ) {
        self.view.set_viewport_offset(&self.pane, offset);
    }

    pub fn scroll_to(
        &mut self,
        target: ScrollTarget,
    ) {
        self.view.scroll_to(&self.pane, target);
    }

    /// Update search, selection, and viewport as one presentation change.
    pub fn update_search(
        &mut self,
        action: SearchAction<'_>,
    ) {
        self.update_search_with_deadline(action, selection::search::scan_deadline());
    }

    pub(crate) fn update_search_with_deadline(
        &mut self,
        action: SearchAction<'_>,
        deadline: Instant,
    ) {
        if self
            .view
            .update_search_with_deadline(&self.pane, action, deadline)
        {
            self.pane
                .sync_view_tracking(std::slice::from_ref(&self.view));
        }
    }

    #[cfg(test)]
    pub(crate) fn refresh_search_for_test(
        &mut self,
        deadline: Option<Instant>,
    ) {
        let layout = screen::RenderedLayout::compute(
            &self.pane.active,
            &self.pane.viewport,
            self.pane.viewport.rows,
            self.viewport_offset(),
        );
        self.view
            .refresh_search_matches(&self.pane, layout, deadline);
    }

    /// Copy the current selection without exposing mutable screen state.
    pub fn copy_selection(
        &mut self,
        kind: clip41::ClipboardKind,
    ) {
        self.view.copy_selection(&self.pane, kind);
    }

    pub fn select_command_for_prompt(
        &mut self,
        prompt: prompt::PromptRef,
    ) {
        let mut selection = None;
        prompt::select_command_for_prompt(
            &mut selection,
            prompt,
            &self.pane.metadata.command_metas,
            &self.pane.active,
        );
        if selection.is_some() {
            self.set_selection(selection);
        }
    }
}

/// Return the number of rows currently presented to the host, including any
/// visible status line row that consumes part of the window height.
pub fn total_rows(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    crate::screen::total_rows(screen, viewport)
}

/// Return whether the given screen currently shows a status line row.
pub fn status_line_visible(screen: &Screen) -> bool {
    crate::screen::status_line_visible(screen)
}

/// Return the active status-display mode for the given screen.
pub fn status_display_kind(screen: &Screen) -> StatusDisplayKind {
    screen.status_display
}

/// Return the visible status line row, if any.
pub fn status_line_row(screen: &Screen) -> Option<std::borrow::Cow<'_, Row>> {
    let row = crate::screen::status_line_row(screen)?;
    Some(screen::palette_sync::resolved_row(screen, row, true))
}

/// Format the indicator-status text for the current prompt / cwd state.
pub fn indicator_status_text(
    metadata: &TerminalMetadata,
    screen: &Screen,
) -> Option<String> {
    (screen.status_display == StatusDisplayKind::Indicator)
        .then(|| {
            prompt::format_indicator_status(
                metadata.current_directory.as_deref(),
                metadata.current_prompt_row,
                &metadata.command_metas,
                screen,
            )
        })
        .filter(|text| !text.is_empty())
}

/// Return the visible status-line cursor column when the status line owns the
/// active cursor; otherwise `None`.
pub fn status_line_cursor_col(screen: &Screen) -> Option<u32> {
    crate::screen::status_line_input_caret_col(screen).filter(|_| screen.cursor_visible)
}

/// Return the cursor row as a physical viewport row (`0` = top).
///
/// Primary-screen command blocks may be stored as compact active blocks and
/// bottom-aligned at render time. This helper returns the row the user sees,
/// which is the coordinate UI placement code needs.
pub fn cursor_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen::cursor_viewport_row(screen, viewport)
}

/// Return a row with current colors at the given viewport index (`0` = top).
/// Rows from an older palette are resolved into an owned copy.
/// Implicit blank rows and indices outside the viewport return `None`.
pub fn visible_row<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
) -> Option<std::borrow::Cow<'a, Row>> {
    let row = stored_visible_row(screen, viewport, offset, screen_row)?;
    Some(screen::palette_sync::resolved_row(screen, row, false))
}

fn stored_visible_row<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
) -> Option<&'a Row> {
    if screen_row >= viewport.rows {
        return None;
    }
    let base =
        selection::active_viewport(screen, viewport, offset).top_index(screen.grid.rows.len());
    screen.grid.rows.get(base + screen_row as usize)
}

/// Resolve the hyperlink target at the given viewport cell.
pub fn hyperlink_at<'a>(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    hyperlinks: &'a HyperlinkRegistry,
    screen_row: u32,
    screen_col: u32,
) -> Option<&'a str> {
    if screen_col >= viewport.cols {
        return None;
    }
    let row = stored_visible_row(screen, viewport, offset, screen_row)?;
    hyperlink_in_row(row, hyperlinks, screen_col)
}

/// Resolve a link in the rendered document, including completed command output.
pub fn rendered_hyperlink_at<'a>(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    hyperlinks: &'a HyperlinkRegistry,
    viewport_row: u32,
    col: u32,
) -> Option<&'a str> {
    if col >= viewport.cols {
        return None;
    }
    let row =
        selection::rendered_document_row_at_viewport_row(screen, viewport, offset, viewport_row)?;
    let (point, row) = selection::rendered_selection_point(screen, row, col)?;
    hyperlinks.get(row.meta.get(point.col as usize)?.link?)
}

/// Find the hyperlink under a displayed column in a known row.
pub fn hyperlink_in_row<'a>(
    row: &Row,
    hyperlinks: &'a HyperlinkRegistry,
    screen_col: u32,
) -> Option<&'a str> {
    let (_, col) = row.text_hit(screen_col);
    let id = row.meta.get(col as usize)?.link?;
    hyperlinks.get(id)
}

/// Resolve an OSC 8 hyperlink or, when `detect_urls` is enabled, a plain-text
/// HTTP/HTTPS URL at `(viewport_row, col)` in the rendered document.
pub fn rendered_link_at<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    offset: u32,
    hyperlinks: &'a HyperlinkRegistry,
    detect_urls: bool,
    viewport_row: u32,
    col: u32,
) -> Option<std::borrow::Cow<'a, str>> {
    if col >= viewport.cols {
        return None;
    }
    let row =
        selection::rendered_document_row_at_viewport_row(screen, viewport, offset, viewport_row)?;
    link_at_document_row(screen, hyperlinks, detect_urls, row, col)
}

/// Resolve an OSC 8 hyperlink or plain-text URL on a sticky prompt row.
pub fn sticky_prompt_link_at<'a>(
    screen: &'a Screen,
    prompt: &'a StickyPrompt<'a>,
    hyperlinks: &'a HyperlinkRegistry,
    detect_urls: bool,
    screen_col: u32,
) -> Option<std::borrow::Cow<'a, str>> {
    if selection::rendered_row_ref(screen, prompt.rendered_row).is_some() {
        return link_at_document_row(
            screen,
            hyperlinks,
            detect_urls,
            prompt.rendered_row,
            screen_col,
        );
    }
    let (_, col) = prompt.row.text_hit(screen_col);
    if let Some(id) = prompt.row.meta.get(col as usize)?.link {
        return hyperlinks.get(id).map(std::borrow::Cow::Borrowed);
    }
    if !detect_urls {
        return None;
    }
    crate::url::plain_text_url_in_row(&prompt.row, screen_col, 0)
        .map(|hovered| std::borrow::Cow::Owned(hovered.url))
}

fn link_at_document_row<'a>(
    screen: &'a Screen,
    hyperlinks: &'a HyperlinkRegistry,
    detect_urls: bool,
    document_row: u64,
    col: u32,
) -> Option<std::borrow::Cow<'a, str>> {
    let (point, row) = selection::rendered_selection_point(screen, document_row, col)?;
    if let Some(id) = row.meta.get(point.col as usize)?.link {
        return hyperlinks.get(id).map(std::borrow::Cow::Borrowed);
    }
    if !detect_urls {
        return None;
    }
    crate::url::plain_text_url_at_document_row(screen, point.row, point.col)
        .map(std::borrow::Cow::Owned)
}

/// Scroll the viewport upward into scrollback. Returns the actual delta.
pub fn scroll_viewport_up(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    lines: u32,
) -> u32 {
    if screen.is_alternate() || screen::page_memory_active(screen) {
        return 0;
    }
    let max = screen::rendered_scrollback_len(screen, viewport);
    let clamped = (*offset).min(max);
    let delta = lines.min(max.saturating_sub(clamped));
    *offset = clamped + delta;
    delta
}

/// Move the viewport to the previous prompt above the current viewport top.
#[cfg(test)]
pub(crate) fn scroll_to_prev_prompt(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    document: &prompt::CommandBlockDocument,
) {
    crate::navigation::scroll_to_prompt(
        screen,
        viewport,
        offset,
        PromptTarget::Previous,
        Some(document),
    )
}

/// Move the viewport to the next prompt below the current viewport top.
#[cfg(test)]
pub(crate) fn scroll_to_next_prompt(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    document: &prompt::CommandBlockDocument,
) {
    crate::navigation::scroll_to_prompt(
        screen,
        viewport,
        offset,
        PromptTarget::Next,
        Some(document),
    )
}

/// Move the viewport to the previous failed command above the current
/// viewport top.
#[cfg(test)]
pub(crate) fn scroll_to_prev_failed_command(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    document: &prompt::CommandBlockDocument,
) {
    crate::navigation::scroll_to_prompt(
        screen,
        viewport,
        offset,
        PromptTarget::PreviousFailed,
        Some(document),
    )
}

/// Move the viewport to the previous command above the current viewport top.
#[cfg(test)]
pub(crate) fn scroll_to_prev_command(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    document: &prompt::CommandBlockDocument,
) {
    scroll_to_prev_prompt(screen, viewport, offset, document)
}

/// Move the viewport to the previous successful command above the current
/// viewport top.
#[cfg(test)]
pub(crate) fn scroll_to_prev_successful_command(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    document: &prompt::CommandBlockDocument,
) {
    crate::navigation::scroll_to_prompt(
        screen,
        viewport,
        offset,
        PromptTarget::PreviousSuccessful,
        Some(document),
    )
}

/// Scroll the viewport downward toward the live bottom. Returns the actual
/// delta.
pub fn scroll_viewport_down(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    lines: u32,
) -> u32 {
    if *offset == 0 || screen.is_alternate() || screen::page_memory_active(screen) {
        return 0;
    }
    let max = screen::rendered_scrollback_len(screen, viewport);
    let clamped = (*offset).min(max);
    let delta = lines.min(clamped);
    *offset = clamped - delta;
    delta
}

/// Reset the viewport to the live bottom.
pub fn reset_viewport(
    screen: &Screen,
    offset: &mut u32,
) {
    if screen.is_alternate() || screen::page_memory_active(screen) {
        return;
    }
    *offset = 0;
}

/// Total rows in the rendered document: every completed command block plus
/// its separator row, then the active block.
pub fn rendered_rows_len(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    screen::RenderedLayout::compute(screen, viewport, viewport.rows, 0).total_rows()
}

/// Whether DECCKM application cursor-key mode is active.
pub fn app_cursor_keys(screen: &Screen) -> bool {
    screen.app_cursor_keys
}

/// Whether DECKPAM application keypad mode is active.
pub fn app_keypad(screen: &Screen) -> bool {
    screen.app_keypad
}

/// A prompt row pinned to the top of the view. See
/// [`sticky_prompt_above_view`].
pub struct StickyPrompt<'a> {
    /// The prompt row itself.
    pub row: std::borrow::Cow<'a, Row>,
    /// Its row number in the rendered document.
    pub rendered_row: u64,
    /// Its absolute active-grid row, or `None` for a completed block.
    /// This includes trimmed rows but excludes preceding completed blocks.
    pub active_absolute_row: Option<u64>,
}

/// Find the closest prompt row at or above the top of the view, so the
/// renderer can pin it while its output scrolls underneath.
///
/// `viewport_rows` comes from the published snapshot the renderer is drawing,
/// which can briefly disagree with the live viewport during a resize.
pub fn sticky_prompt_above_view<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    offset: u32,
    viewport_rows: u32,
) -> Option<StickyPrompt<'a>> {
    let found =
        crate::navigation::sticky_prompt_above_view(screen, viewport, offset, viewport_rows)?;
    Some(StickyPrompt {
        row: screen::palette_sync::resolved_row(screen, found.row, false),
        rendered_row: found.rendered_row,
        active_absolute_row: found.active_absolute_row,
    })
}

/// Iterate the images whose row range overlaps the current viewport.
pub fn visible_images(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    cell_height: u32,
    cell_width: u32,
    kitty_images: &image41::kitty::KittyImageStore,
    palette: &crate::ColorPalette,
    now: Instant,
) -> impl Iterator<Item = VisibleImage> {
    crop_visible_images(visible_image_sources(
        screen,
        viewport,
        offset,
        cell_height,
        cell_width,
        kitty_images,
        palette,
        now,
    ))
}

/// Materialize source crops for consumers that require tightly packed pixels.
/// Placeholder cells of the same placement share the resulting frame.
pub fn crop_visible_images(
    images: impl Iterator<Item = VisibleImage>
) -> impl Iterator<Item = VisibleImage> {
    let mut cropped = std::collections::HashMap::new();
    images.map(move |mut visible| {
        if let Some([src_x, src_y, src_w, src_h]) = visible.source_rect.take() {
            visible.image = cropped
                .entry(visible.id)
                .or_insert_with(|| {
                    image41::kitty::crop_source_rect(
                        visible.image.clone(),
                        [src_x, src_y, src_w, src_h],
                    )
                })
                .clone();
        }
        visible
    })
}

/// Iterate visible image placements referencing shared frames and source crops.
pub fn visible_image_sources(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    cell_height: u32,
    cell_width: u32,
    kitty_images: &image41::kitty::KittyImageStore,
    palette: &crate::ColorPalette,
    now: Instant,
) -> impl Iterator<Item = VisibleImage> {
    visible_image_sources_at_pitch(
        screen,
        viewport,
        offset,
        cell_height,
        cell_width,
        cell_height as f32,
        kitty_images,
        palette,
        now,
    )
}

pub fn visible_image_sources_at_pitch(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    cell_height: u32,
    cell_width: u32,
    row_pitch: f32,
    kitty_images: &image41::kitty::KittyImageStore,
    _palette: &crate::ColorPalette,
    now: Instant,
) -> impl Iterator<Item = VisibleImage> {
    crate::image::screen_images::visible_images(
        screen,
        viewport,
        offset,
        (cell_width, cell_height),
        row_pitch,
        kitty_images,
        now,
        None,
    )
}

/// A conservative acquisition point for terminal-owned shell editing. A
/// displayed command is not a reliable copy of the shell's actual buffer.
pub fn shell_prompt_is_empty(terminal: &crate::Terminal) -> bool {
    shell_prompt_is_empty_pane(terminal.pane())
}

/// Pane-level version of [`shell_prompt_is_empty`].
pub fn shell_prompt_is_empty_pane(pane: &crate::PaneCore) -> bool {
    if pane.on_alt_screen() {
        return false;
    }
    let Some(prompt) = pane.metadata.current_prompt_row else {
        return false;
    };
    let Some(meta) = pane.metadata.command_metas.get(&prompt) else {
        return false;
    };
    let Some(col) = meta.command_col else {
        return false;
    };
    let local = crate::screen::active_row_index(&pane.active, &pane.viewport);
    let absolute = (pane.active.grid.total_popped + local) as u64;
    meta.command_row == Some(absolute)
        && pane.active.cursor.col == col
        && pane.active.grid.rows.get(local).is_some_and(|row| {
            if row.printed_len() <= col as usize {
                return true;
            }
            let Some((right_row, right)) = pane.metadata.right_prompt.bounds() else {
                return false;
            };
            right_row == absolute
                && right.start > col
                && row.sized_text.is_empty()
                && row
                    .cells
                    .iter()
                    .zip(row.meta.iter().map(|cell| cell.space()))
                    .enumerate()
                    .skip(col as usize)
                    .all(|(index, (cell, space))| {
                        right.contains(&(index as u32))
                            || (cell == " " && space != CellSpace::Printed)
                    })
        })
}

/// Identify the prompt across archived command blocks, whose active grids
/// can reuse the same local row numbers.
pub fn shell_prompt_document_row(terminal: &crate::Terminal) -> Option<u64> {
    shell_prompt_document_row_pane(terminal.pane())
}

/// Pane-level version of [`shell_prompt_document_row`].
pub fn shell_prompt_document_row_pane(pane: &crate::PaneCore) -> Option<u64> {
    let prompt = pane.metadata.current_prompt_row?;
    let local = prompt.checked_sub(pane.active.grid.total_popped as u64)?;
    Some(crate::screen::active_block_document_base(&pane.active) + local)
}

#[cfg(test)]
mod tests {
    use super::shell_prompt_is_empty;
    use crate::selection::ROWS_COMPARED;
    use crate::selection::Selection;
    use crate::selection::SelectionMode;
    use crate::selection::SelectionPoint;
    use crate::test_support::TestTerm;

    #[test]
    fn large_selection_only_compares_rows_with_damage_in_selected_columns() {
        const ROWS: u64 = 10_000;
        let mut term = TestTerm::new(12, 3, ROWS as u32, 16, 8);
        term.process(&b"abcdef\r\n".repeat(ROWS as usize - 1));
        term.process(b"abcdef");
        let anchor = SelectionPoint { row: 0, col: 2 };
        term.set_selection(Some(Selection {
            anchor,
            head: SelectionPoint {
                row: ROWS - 1,
                col: 2,
            },
            origin: anchor,
            mode: SelectionMode::Char,
        }));
        let revision = term.selection_revision();

        ROWS_COMPARED.set(0);
        term.process(b"\x1b[3;5HZ");
        term.process(b"\x1b[3;5H\x1b[2X");
        assert_eq!(ROWS_COMPARED.get(), 0);
        assert_eq!(term.selection_revision(), revision);

        term.process(b"\x1b[2;2Hb");
        assert_eq!(ROWS_COMPARED.replace(0), 1);
        assert_eq!(term.selection_revision(), revision);

        term.process(b"\x1b[2;2HZ");
        assert_eq!(ROWS_COMPARED.get(), 1);
        assert!(term.selection().is_none());
    }

    #[test]
    fn geometry_changes_preserve_an_empty_prompt_with_a_right_prompt() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]133;A\x07p> \x1b]133;B;term41=local\x07");
        term.process(b"\x1b[1;71H\x1b]133;R;start;term41=local\x07 clock \x1b]133;R;end;term41=local\x07\x1b[1;4H");
        assert!(shell_prompt_is_empty(&term.inner));

        term.set_cell_dimensions(9, 18);
        assert!(shell_prompt_is_empty(&term.inner));
        for toggle in [b"\x1b[1$~", b"\x1b[0$~"] {
            term.process(toggle);
            assert!(term.trusted_shell_prompt());
            assert!(shell_prompt_is_empty(&term.inner));
        }
        for status_line in [
            config41::StatusLineMode::Indicator,
            config41::StatusLineMode::Off,
        ] {
            let config = config41::Config {
                status_line,
                ..config41::Config::default()
            };
            term.apply_settings(crate::settings::RuntimeSettings::from(&config));
            assert!(term.trusted_shell_prompt());
            assert!(shell_prompt_is_empty(&term.inner));
        }
    }

    #[test]
    fn resizing_dec_page_two_preserves_an_empty_prompt_with_a_right_prompt() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b[U\x1b[H\x1b]133;A\x07p> \x1b]133;B;term41=local\x07");
        term.process(b"\x1b[1;71H\x1b]133;R;start;term41=local\x07 clock \x1b]133;R;end;term41=local\x07\x1b[1;4H");
        assert_eq!(
            term.pane.active.page_memory.as_ref().unwrap().active_page,
            1
        );
        assert!(shell_prompt_is_empty(&term.inner));

        term.resize(80, 25);

        assert!(shell_prompt_is_empty(&term.inner));

        term.allow_host_resize();
        term.process(b"\x1b[36t");
        assert_eq!(term.pane.viewport.rows, 25);
        assert_eq!(
            term.pane
                .active
                .page_memory
                .as_ref()
                .unwrap()
                .lines_per_page,
            36
        );
        assert!(shell_prompt_is_empty(&term.inner));
    }

    #[test]
    fn an_image_keeps_its_extended_rows_in_the_selection_extent() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"abc\r\n\r\n");
        let image = crate::test_support::place_test_image(&mut term, 0, 0, 48);
        let anchor = SelectionPoint { row: 0, col: 0 };
        let far = SelectionPoint { row: 2, col: 0 };
        term.set_selection(Some(Selection {
            anchor,
            head: far,
            origin: far,
            mode: SelectionMode::Char,
        }));
        term.process(b"\x1b[H");
        assert!(term.has_selection());

        term.pane.active.images.remove(&image);
        term.process(b"\x1b[H");
        assert!(term.selection().is_none());
    }

    #[test]
    fn printed_spaces_count_as_shell_input() {
        for right_prompt in [
            b"".as_slice(),
            b"\x1b[1;71H\x1b]133;R;start;term41=local\x07 clock \x1b]133;R;end;term41=local\x07\x1b[1;4H",
        ] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            term.process(b"\x1b]133;A\x07p> \x1b]133;B;term41=local\x07");
            term.process(right_prompt);
            assert!(term.trusted_shell_prompt());
            assert!(shell_prompt_is_empty(&term.inner));

            term.process(b"  \x1b[1;4H");
            assert!(!shell_prompt_is_empty(&term.inner));
            term.process(b"\x1b[2X");
            assert!(shell_prompt_is_empty(&term.inner));
        }
    }
}
