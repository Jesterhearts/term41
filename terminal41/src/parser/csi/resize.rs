use crate::ColorPalette;
use crate::StatusDisplayKind;
use crate::TerminalModes;
use crate::Viewport;
use crate::control::ScreenBuffers;
use crate::metadata::TerminalMetadata;
use crate::screen;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ResizeAction {
    Columns(u16),
    ScreenLines(u16),
    WindowLines(u16),
    StatusDisplay(u16),
    RequestGrid { rows: u16, cols: u16 },
}

const VALID_SCREEN_LINE_COUNTS: &[u16] = &[24, 25, 36, 48];
const VALID_PAGE_LINE_COUNTS: &[u16] = &[24, 25, 36, 48, 72, 144];

pub(super) fn monitor_cells(
    pixels: Option<(u32, u32)>,
    cell_width: u32,
    cell_height: u32,
) -> Option<(u32, u32)> {
    let (width, height) = pixels?;
    let cols = width.checked_div(cell_width)?;
    let rows = height.checked_div(cell_height)?;
    (cols > 0 && rows > 0).then_some((cols, rows))
}

pub(super) fn requested_grid(
    rows: u16,
    cols: u16,
    monitor: Option<(u32, u32)>,
    status_rows: u32,
) -> Option<(u32, u32)> {
    let cols = if cols == 0 {
        monitor?.0
    } else {
        u32::from(cols)
    };
    // A zero height fills the monitor including the status line. Explicit
    // heights specify the text area alone, as reported by CSI 18 t.
    let rows = if rows == 0 {
        monitor?.1
    } else {
        u32::from(rows) + status_rows
    };
    // Bound both texture dimensions and backing cell storage even when a
    // host accepts arbitrary PTY-driven resizes.
    (rows > status_rows && cols <= 2048 && rows <= 1024 && cols * rows <= 524_288)
        .then_some((cols, rows))
}

pub(super) fn valid_page_lines(lines: u16) -> Option<u32> {
    VALID_PAGE_LINE_COUNTS
        .contains(&lines)
        .then_some(u32::from(lines))
}

/// Apply a CSI geometry command and return the requested host size, if any.
pub(super) fn apply(
    action: ResizeAction,
    mut screens: ScreenBuffers<'_>,
    modes: &mut TerminalModes,
    palette: &ColorPalette,
    metadata: &mut TerminalMetadata,
    protocol: &crate::TerminalProtocolState,
) -> Option<(u32, u32)> {
    match action {
        ResizeAction::StatusDisplay(mode) => {
            let status_display = match mode {
                0 => StatusDisplayKind::None,
                1 => StatusDisplayKind::Indicator,
                2 => StatusDisplayKind::HostWritable,
                _ => return None,
            };
            let ScreenBuffers {
                active,
                viewport,
                views,
                ..
            } = screens;
            let alternate = active.is_alternate;
            let total_rows = crate::screen::total_rows(active, viewport);
            viewport.rows = crate::apply_status_display_mode(
                active,
                total_rows,
                viewport.cols,
                status_display,
                palette,
                (!alternate).then_some(metadata),
                if alternate { &mut [] } else { views },
            );
            None
        }
        _ if !protocol.feature_permissions.host_resize => None,
        ResizeAction::RequestGrid { rows, cols } => {
            // The host confirms geometry asynchronously.
            let monitor = monitor_cells(
                protocol.monitor_pixels,
                screens.cell_width,
                screens.cell_height,
            );
            requested_grid(
                rows,
                cols,
                monitor,
                screen::configured_status_line_rows(screens.active),
            )
        }
        ResizeAction::Columns(cols @ (80 | 132)) => {
            let old_cols = screens.viewport.cols;
            // DECSCPP selects the column mode without DECCOLM's screen clear.
            let selection = if cols == 132 {
                ColumnSelection::Wide
            } else {
                ColumnSelection::Standard
            };
            let cols = select_columns(selection, old_cols, &mut modes.deccolm_saved_cols);
            if cols == old_cols {
                return None;
            }
            let size = resize_host_columns(&mut screens, metadata, cols, PageMemoryResize::Fit);
            screens.active.right_margin = cols - 1;
            screens.active.cursor.col = screens.active.cursor.col.min(cols - 1);
            Some(size)
        }
        ResizeAction::ScreenLines(lines)
            if VALID_SCREEN_LINE_COUNTS.contains(&lines)
                && u32::from(lines) != screens.viewport.rows =>
        {
            Some(resize_screen_lines(screens, metadata, u32::from(lines)))
        }
        ResizeAction::WindowLines(lines) => {
            resize_window_lines(screens, metadata, valid_page_lines(lines)?)
        }
        _ => None,
    }
}

enum ColumnSelection {
    Wide,
    Standard,
    Restore,
}

fn select_columns(
    selection: ColumnSelection,
    current_cols: u32,
    saved_cols: &mut Option<u32>,
) -> u32 {
    match selection {
        ColumnSelection::Wide => {
            // If the host already chose 132 columns, use the DEC default on
            // reset. Keep the first saved width until wide mode ends.
            saved_cols.get_or_insert(if current_cols == 132 {
                80
            } else {
                current_cols
            });
            132
        }
        ColumnSelection::Standard => {
            *saved_cols = None;
            80
        }
        ColumnSelection::Restore => saved_cols.take().unwrap_or(80),
    }
}

enum PageMemoryResize {
    Fit,
    Keep,
}

fn resize_host_columns(
    screens: &mut ScreenBuffers<'_>,
    metadata: &mut TerminalMetadata,
    cols: u32,
    page_memory: PageMemoryResize,
) -> (u32, u32) {
    let ScreenBuffers {
        active,
        stash,
        viewport,
        views,
        ..
    } = screens;
    let old_cols = viewport.cols;
    let alternate = active.is_alternate;
    let host_rows = crate::screen::total_rows(active, viewport);
    let mut resize_one =
        |screen: &mut crate::Screen, primary: bool, target_views: &mut [crate::ClientView]| {
            let rows = host_rows.saturating_sub(screen::status_line_rows(screen));
            crate::metadata::resize_screen(
                screen,
                old_cols,
                rows,
                cols,
                rows,
                primary.then_some(&mut *metadata),
                target_views,
            );
            if matches!(page_memory, PageMemoryResize::Fit)
                && let Some(page_rows) = screen::page_rows(screen)
            {
                crate::metadata::resize_page_memory(
                    screen,
                    &Viewport { rows, cols, top: 0 },
                    page_rows,
                    primary.then_some(&mut *metadata),
                );
            }
        };
    if alternate {
        resize_one(active, false, &mut []);
        resize_one(stash, true, views);
    } else {
        resize_one(active, true, views);
        resize_one(stash, false, &mut []);
    }
    viewport.cols = cols;
    (cols, host_rows)
}

fn resize_screen_lines(
    screens: ScreenBuffers<'_>,
    metadata: &mut TerminalMetadata,
    rows: u32,
) -> (u32, u32) {
    let ScreenBuffers {
        active,
        stash,
        viewport,
        ..
    } = screens;
    let cols = viewport.cols;
    let page_rows = screen::page_rows(active).unwrap_or(rows.max(viewport.rows));
    let alternate = active.is_alternate;
    let old_total_rows = crate::screen::total_rows(active, viewport);
    // DECSNLS requests main rows. Reserve room for a configured status line
    // even if it is currently hidden.
    let new_total_rows = rows + screen::configured_status_line_rows(active);
    for (screen, primary) in [(active, !alternate), (stash, alternate)] {
        let (old_rows, new_rows) = screen::fit_resize_rows(screen, old_total_rows, new_total_rows);
        // Without page memory, the old viewport locates the first row of
        // page one. For existing pages, the new height limits display_top.
        let page_view_rows = if screen::page_memory_active(screen) {
            new_rows
        } else {
            old_rows
        };
        crate::metadata::resize_page_memory(
            screen,
            &Viewport {
                rows: page_view_rows,
                cols,
                top: 0,
            },
            page_rows.max(new_rows),
            primary.then_some(&mut *metadata),
        );
        crate::metadata::resize_screen(screen, cols, old_rows, cols, new_rows, None, &mut []);
    }
    viewport.rows = rows;
    (cols, new_total_rows)
}

fn resize_window_lines(
    screens: ScreenBuffers<'_>,
    metadata: &mut TerminalMetadata,
    rows: u32,
) -> Option<(u32, u32)> {
    let ScreenBuffers {
        active,
        stash,
        viewport,
        views,
        ..
    } = screens;
    // A page can be taller than the window without changing the host size.
    if screen::page_memory_active(active) && rows >= viewport.rows {
        let alternate = active.is_alternate;
        let total_rows = crate::screen::total_rows(active, viewport);
        for (screen, primary) in [(&mut *active, !alternate), (&mut *stash, alternate)] {
            let view = Viewport {
                rows: total_rows.saturating_sub(screen::status_line_rows(screen)),
                ..*viewport
            };
            crate::metadata::resize_page_memory(
                screen,
                &view,
                rows,
                primary.then_some(&mut *metadata),
            );
        }
        return None;
    }
    if rows == viewport.rows {
        return None;
    }

    let cols = viewport.cols;
    let total_rows = rows + screen::configured_status_line_rows(active);
    crate::metadata::resize_buffers(active, stash, viewport, cols, total_rows, metadata, views);
    Some((cols, total_rows))
}

pub(super) fn apply_deccolm(
    screens: &mut ScreenBuffers<'_>,
    modes: &mut TerminalModes,
    metadata: &mut TerminalMetadata,
    enable: bool,
    pending_resize: &mut Option<(u32, u32)>,
) {
    if !modes.allow_deccolm || enable == modes.deccolm_saved_cols.is_some() {
        return;
    }
    let selection = if enable {
        ColumnSelection::Wide
    } else {
        ColumnSelection::Restore
    };
    let new_cols = select_columns(
        selection,
        screens.viewport.cols,
        &mut modes.deccolm_saved_cols,
    );
    *pending_resize = Some(resize_host_columns(
        screens,
        metadata,
        new_cols,
        PageMemoryResize::Keep,
    ));
    let ScreenBuffers {
        active, viewport, ..
    } = screens;
    if !modes.decncsm {
        screen::clear_visible(active, viewport);
    }
    active.scroll_top = 0;
    active.scroll_bottom = viewport.rows.saturating_sub(1);
    active.left_margin = 0;
    active.right_margin = new_cols.saturating_sub(1);
    active.cursor = screen::grid::Cursor::default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ParsedCsiAction;
    use crate::parser::test_support::setup_term;
    use crate::parser::test_support::with_csi_action;
    use crate::screen::rendered_scrollback_len;
    use crate::test_support::TestTerm;

    #[test]
    fn page_geometry_commands_queue_host_resize() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let initial = crate::snapshot::snapshot_terminal(&mut term.inner);
        term.process(b"\x1b[36*|\x1b[132$|");
        assert!(!initial.visuals.resized());
        assert_eq!(term.take_pending_host_resize(), None);
        assert_eq!((term.pane.viewport.cols, term.pane.viewport.rows), (80, 24));
        term.allow_host_resize();
        term.process(b"\x1b[36*|");
        assert!(initial.visuals.resized());
        assert_eq!(term.take_pending_host_resize(), Some((80, 36)));
        let taller = crate::snapshot::snapshot_terminal(&mut term.inner);
        term.process(b"\x1b[132$|");
        assert!(taller.visuals.resized());
        assert_eq!(term.take_pending_host_resize(), Some((132, 36)));
    }

    #[test]
    fn window_line_request_needs_host_resize_permission() {
        let mut term = TestTerm::new(80, 30, 100, 16, 8);
        term.process(b"\x1b[25t");
        assert_eq!(term.pane.viewport.rows, 30);
        assert!(term.pane.active.page_memory.is_none());
        assert_eq!(term.take_pending_host_resize(), None);

        term.allow_host_resize();
        term.process(b"\x1b[25t\x1b[r\x1b[999;1H");
        assert_eq!(term.pane.viewport.rows, 25);
        assert_eq!(term.pane.active.cursor.row, 24);
        assert_eq!(term.take_pending_host_resize(), Some((80, 25)));
        assert_eq!(term.take_pending_host_resize(), None);
    }

    #[test]
    fn deccolm_ignored_without_mode_40() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.allow_host_resize();
        term.process(b"\x1b[?3h");
        assert_eq!(term.pane.viewport.cols, 80);
    }

    #[test]
    fn deccolm_set_resizes_to_132_and_clears() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.allow_host_resize();
        term.process(b"A\x1b[5UF\x1b[5V");
        assert_eq!(term.pane.viewport.cols, 80);
        term.process(b"\x1b[?40h\x1b[?3h");
        assert_eq!(term.pane.viewport.cols, 132);
        assert_eq!(term.pane.active.cursor.row, 0);
        assert_eq!(term.pane.active.cursor.col, 0);
        assert_eq!(term.pane.active.scroll_top, 0);
        let pages = term.pane.active.page_memory.as_ref().unwrap();
        assert_eq!(
            term.pane.active.grid.rows[pages.page_starts[0]].cells[0],
            " "
        );
        assert_eq!(
            term.pane.active.grid.rows[pages.page_starts[5]].cells[0],
            "F"
        );
    }

    #[test]
    fn column_mode_entry_paths_share_the_saved_reset_width() {
        for (start_cols, reset_cols) in [(80, 80), (100, 100), (132, 80)] {
            for (enable, clears) in [(b"\x1b[?3h".as_slice(), true), (b"\x1b[132$|", false)] {
                let mut term = TestTerm::new(start_cols, 24, 100, 16, 8);
                term.allow_host_resize();
                term.process(b"\x1b[?40h\x1b[?3$pold");
                assert_eq!(term.take_pending_output(), b"\x1b[?3;2$y");

                term.process(enable);
                term.process(b"\x1b[?3$p");
                assert_eq!(term.pane.viewport.cols, 132);
                assert_eq!(term.take_pending_output(), b"\x1b[?3;1$y");
                assert_eq!(
                    term.take_pending_host_resize(),
                    (start_cols != 132 || clears).then_some((132, 24))
                );
                assert_eq!(term.row_text(0).trim_end(), if clears { "" } else { "old" });

                term.process(b"\x1b[1;1Htext\x1b[?3h\x1b[132$|\x1b[?3$p");
                assert_eq!(term.take_pending_output(), b"\x1b[?3;1$y");
                assert_eq!(term.take_pending_host_resize(), None);
                assert_eq!(term.row_text(0).trim_end(), "text");

                term.process(b"\x1b[?3l\x1b[?3$p");
                assert_eq!(term.pane.viewport.cols, reset_cols);
                assert_eq!(term.take_pending_host_resize(), Some((reset_cols, 24)));
                assert_eq!(term.take_pending_output(), b"\x1b[?3;2$y");
                assert_eq!(term.cursor(), (0, 0));
            }
        }
    }

    #[test]
    fn host_column_resize_keeps_the_top_line_in_scrollback() {
        let top_line = |term: &mut TestTerm| {
            crate::snapshot::snapshot_terminal(&mut term.inner).rows[0]
                .cells
                .concat()
        };
        let mut term = TestTerm::new(132, 3, 100, 16, 8);
        term.allow_host_resize();
        for line in 0..8 {
            term.process(format!("{line:02}{}\r\n", "x".repeat(98)).as_bytes());
        }
        let scrollback = rendered_scrollback_len(&term.pane.active, &term.pane.viewport);
        term.set_viewport_offset(scrollback - 2);
        assert_eq!(
            top_line(&mut term),
            format!("02{}{}", "x".repeat(98), " ".repeat(32))
        );

        term.process(b"\x1b[80$|");

        assert_eq!(term.effects.resize_request, Some((80, 3)));
        assert_eq!(top_line(&mut term), format!("02{}", "x".repeat(78)));
    }

    #[test]
    fn csi_parse_maps_status_display_semantically() {
        assert!(with_csi_action(b"\x1b[2$~", |action| matches!(
            action,
            ParsedCsiAction::Resize(ResizeAction::StatusDisplay(2))
        )));
    }

    #[test]
    fn unsupported_status_display_mode_leaves_the_selected_status_line_intact() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[2$~\x1b[1$}status");

        term.process(b"\x1b[9$~!");

        assert_eq!(
            term.pane.active.status_display,
            StatusDisplayKind::HostWritable
        );
        assert_eq!(
            term.pane.active.active_display,
            screen::ActiveDisplay::Status
        );
        assert_eq!((term.pane.viewport.cols, term.pane.viewport.rows), (80, 23));
        assert_eq!(term.take_pending_host_resize(), None);
        let status = crate::view::status_line_row(&term.pane.active).unwrap();
        assert_eq!(status.cells.concat().trim_end(), "status!");
    }

    #[test]
    fn decsnls_resizes_visible_rows_and_activates_page_memory() {
        let mut term = setup_term();
        term.allow_host_resize();
        term.process(b"\x1b[36*|");
        assert_eq!(term.pane.viewport.rows, 36);
        assert_eq!(
            term.pane
                .active
                .page_memory
                .as_ref()
                .map(|page| page.lines_per_page),
            Some(36)
        );
    }

    #[test]
    fn decsnls_preserves_page_rows_when_first_shrinking_the_viewport() {
        let mut term = TestTerm::new(80, 48, 100, 16, 8);
        term.allow_host_resize();
        term.process(b"history\x1b[48;1H\r\n\x1b[1;1Hfirst\x1b[25;1Hlater");

        term.process(b"\x1b[24*|");
        assert_eq!(term.pane.viewport.rows, 24);
        assert_eq!(term.row_text(0).trim_end(), "first");

        term.process(b"\x1b[48*|");
        assert_eq!(term.pane.viewport.rows, 48);
        assert_eq!(term.row_text(0).trim_end(), "first");
        assert_eq!(term.row_text(24).trim_end(), "later");
    }

    #[test]
    fn decsnls_keeps_alternate_pages_separate_with_primary_status_line() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[2$~\x1b[1$}status\x1b[0$}\x1b[36*|");
        assert_eq!(term.pane.viewport.rows, 36);
        assert_eq!(term.take_pending_host_resize(), Some((80, 37)));
        let status = crate::view::status_line_row(&term.pane.active).unwrap();
        assert_eq!(status.cells.concat().trim_end(), "status");

        term.process(b"\x1b[?47h");
        assert_eq!(term.pane.viewport.rows, 37);

        // Write on both sides of the boundary between alternate pages 1 and 2.
        term.process(b"\x1b[1UB\x1b[1V\x1b[37;1HA");
        assert_eq!(term.row_text(36).trim_end(), "A");
        term.process(b"\x1b[1U");
        assert_eq!(term.row_text(0).trim_end(), "B");
        term.process(b"\x1b[1V");
        assert_eq!(term.row_text(36).trim_end(), "A");

        term.process(b"\x1b[?47l");
        assert_eq!(term.pane.viewport.rows, 36);
        let status = crate::view::status_line_row(&term.pane.active).unwrap();
        assert_eq!(status.cells.concat().trim_end(), "status");
    }

    #[test]
    fn window_line_request_keeps_alternate_pages_separate_with_primary_status_line() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[2$~\x1b[36*|");
        assert_eq!(term.take_pending_host_resize(), Some((80, 37)));

        term.process(b"\x1b[36t");
        assert_eq!(term.pane.viewport.rows, 36);
        assert_eq!(term.take_pending_host_resize(), None);

        term.process(b"\x1b[?47h");
        assert_eq!(term.pane.viewport.rows, 37);
        term.process(b"\x1b[1UB\x1b[1V\x1b[37;1HA");
        assert_eq!(term.row_text(36).trim_end(), "A");
        term.process(b"\x1b[1U");
        assert_eq!(term.row_text(0).trim_end(), "B");
        term.process(b"\x1b[1V");
        assert_eq!(term.row_text(36).trim_end(), "A");
    }

    #[test]
    fn window_line_request_does_not_enable_page_memory() {
        let mut term = setup_term();
        term.allow_host_resize();
        term.process(b"\x1b[72t");
        assert_eq!(term.pane.viewport.rows, 72);
        assert!(term.pane.active.page_memory.is_none());
    }

    #[test]
    fn decscpp_resizes_columns() {
        let mut term = setup_term();
        term.allow_host_resize();
        term.process(b"\x1b[132$|");
        assert_eq!(term.pane.viewport.cols, 132);
        assert_eq!(term.pane.active.right_margin, 131);
    }

    #[test]
    fn decscpp_updates_deccolm_mode_and_preserves_text() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[?40h\x1b[?3h\x1b[80$|\x1b[?3$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?3;2$y");
        assert_eq!(term.take_pending_host_resize(), Some((80, 24)));

        term.process(b"\x1b[?3h");
        assert_eq!(term.take_pending_host_resize(), Some((132, 24)));
        assert_eq!(term.pane.viewport.cols, 132);

        term.process(b"\x1b[?3ltext\x1b[132$|\x1b[?3$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?3;1$y");
        assert_eq!(term.row_text(0).trim_end(), "text");

        term.process(b"\x1b[?3l");
        assert_eq!(term.pane.viewport.cols, 80);
    }

    #[test]
    fn decscpp_80_selects_80_and_discards_the_saved_width() {
        let mut term = TestTerm::new(100, 24, 100, 16, 8);
        term.allow_host_resize();
        term.process(b"\x1b[?40htext\x1b[132$|");
        assert_eq!(term.take_pending_host_resize(), Some((132, 24)));

        term.process(b"\x1b[80$|\x1b[?3$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?3;2$y");
        assert_eq!(term.take_pending_host_resize(), Some((80, 24)));

        term.process(b"\x1b[?3l");
        assert_eq!(term.pane.viewport.cols, 80);
        assert_eq!(term.take_pending_host_resize(), None);
        assert_eq!(term.row_text(0).trim_end(), "text");
    }

    #[test]
    fn column_mode_is_reported_and_restored_only_with_resize_permission() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[?40h\x1b[?3h\x1b[?3s\x1b[?3$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?3;1$y");
        assert_eq!(term.viewport().cols, 132);
        term.process(b"\x1b[?3l");
        term.pane.protocol.feature_permissions.host_resize = false;
        term.process(b"\x1b[?3r\x1b[?3$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?3;2$y");
        assert_eq!(term.viewport().cols, 80);
        term.allow_host_resize();
        term.process(b"\x1b[?3r");
        assert_eq!(term.viewport().cols, 132);
    }

    #[test]
    fn restoring_deccolm_applies_mode_changes_in_parameter_order() {
        let mut t = TestTerm::new_80x24();
        t.allow_host_resize();
        t.process(b"\x1b[?40;3h\x1b[?40;3s\x1b[?3;40l");
        assert_eq!(t.effects.resize_request.take(), Some((80, 24)));

        t.process(b"\x1b[?3;40r");
        assert_eq!(t.pane.viewport.cols, 80);
        assert_eq!(t.effects.resize_request, None);

        t.process(b"\x1b[?3r");
        assert_eq!(t.pane.viewport.cols, 132);
        assert_eq!(t.effects.resize_request, Some((132, 24)));
    }
}
