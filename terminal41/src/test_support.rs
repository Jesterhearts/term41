use std::ops::Deref;
use std::ops::DerefMut;

use config41::StatusLineMode;

use crate::ColorPalette;
use crate::CursorStyle;
use crate::FeaturePermissions;
use crate::HostInput;
use crate::HostMouse;
use crate::MouseButton;
use crate::MouseEventKind;
use crate::MouseModifiers;
use crate::MouseTracking;
use crate::PasteMode;
use crate::Row;
use crate::StatusDisplayKind;
use crate::TermSnapshot;
use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalLimits;
use crate::TerminalProcessor;
use crate::apply_host_input;
use crate::dec_color_state_from_palette;
use crate::selection;
use crate::settings;
use crate::view;

/// A synthetic snapshot with the given viewport size. Tests supply their own
/// rows.
pub fn empty_snapshot(
    cols: u32,
    rows: u32,
) -> TermSnapshot {
    let palette = ColorPalette::default();
    TermSnapshot {
        visuals: Default::default(),
        generation: 0,
        rows: Vec::new(),
        total_rows: rows,
        viewport_rows: rows,
        viewport_cols: cols,
        viewport_offset: 0,
        host_mouse_rows: crate::HostMouseRowMap {
            viewport_start: 0,
            host_start: 0,
            len: rows,
        },
        status_line_row: None,
        status_display: StatusDisplayKind::None,
        drcs_glyphs: Default::default(),
        drcs_generation: 0,
        dec_color: dec_color_state_from_palette(&palette).into(),
        runtime_colors: Default::default(),
        palette: palette.into(),
        search_active: false,
        search: None,
        cursor: None,
        input_caret: None,
        cursor_style: CursorStyle::default(),
        screen_reverse: false,
        on_alt_screen: false,
        command_editor_hidden: false,
        mouse_tracking: MouseTracking::Off,
        reports_shift_mouse: false,
        synchronized_update_active: false,
        synchronized_scene: None,
        current_title: None,
        current_directory: None,
        activity: None,
        reset_generation: 0,
    }
}

/// Register a COLR v1 square at U+100000. PaintGlyph clips a foreground
/// PaintSolid to the square, so changing the foreground changes the raster.
pub const FOREGROUND_SQUARE: &[u8] = concat!(
    "\x1b_25a1;r;cp=100000;fmt=colrv1;size=stretch;reply=0;",
    "AAEAGAABAAAAAAAAAAAAAwAAMSERIQPo/BgD6AA3AAEAAAAAAAAAAAAAAAAAAAAi",
    "AAAAAAAAAAAAAAAAAAAAAAAAAAEAAAAAAAoKAAAGAAAC//9AAAAA\x1b\\"
)
.as_bytes();

/// Shared test harness that drives the production byte-processing pipeline.
/// Reuse the same fixture across PTY reads to preserve the processor state
/// for split escape sequences and partial UTF-8.
pub struct TestTerm {
    pub inner: Terminal,
    pub effects: TerminalEffects,
    processor: TerminalProcessor,
}

#[cfg(test)]
pub(crate) fn place_test_image(
    term: &mut TestTerm,
    row: usize,
    col: u32,
    height_px: u32,
) -> u64 {
    let id = term.pane.images.next_image_id;
    term.pane.images.next_image_id += 1;
    let pixels = [0, 0, 0, 255].repeat(height_px as usize);
    let (image, placement_charge) = term
        .pane
        .active
        .inline_image_budget
        .retain(
            image41::DecodedImage::single_frame(1, height_px, pixels),
            usize::MAX,
        )
        .unwrap();
    term.pane.active.images.insert(
        id,
        crate::PlacedImage {
            placement_charge,
            kind: crate::screen::placement::PlacementKind::TestInline(image),
            name: None,
            id,
            relative_to: None,
            row,
            col,
            display_width: 1,
            display_height: height_px,
            cell_x_offset: 0,
            cell_y_offset: 0,
            z_index: 0,
            placed_at: utils41::Instant::now(),
        },
    );
    id
}

#[cfg(test)]
pub(crate) fn emit_prompt(
    term: &mut TestTerm,
    label: &str,
    output_lines: u32,
    exit: i32,
) {
    term.process(b"\x1b]133;A\x1b\\");
    term.process(label.as_bytes());
    term.process(b"\x1b]133;B\x1b\\");
    term.process(b"\n\x1b]133;C\x1b\\");
    for i in 0..output_lines {
        term.process(format!("out{i}\n").as_bytes());
    }
    term.process(format!("\x1b]133;D;{exit}\x1b\\").as_bytes());
}

impl TestTerm {
    pub fn new(
        cols: u32,
        rows: u32,
        scrollback: u32,
        cell_h: u32,
        cell_w: u32,
    ) -> Self {
        Self {
            inner: Terminal::new(
                cols,
                rows,
                scrollback,
                StatusLineMode::Off,
                FeaturePermissions::default(),
                TerminalLimits::default(),
                cell_h,
                cell_w,
                ColorPalette::default(),
            ),
            effects: TerminalEffects::default(),
            processor: TerminalProcessor::new(),
        }
    }

    pub fn new_80x24() -> Self {
        Self::new(80, 24, 1000, 16, 8)
    }

    pub fn allow_host_resize(&mut self) {
        self.inner.pane.protocol.feature_permissions.host_resize = true;
    }

    pub fn process(
        &mut self,
        data: &[u8],
    ) {
        let effects = self.processor.process_bytes(&mut self.inner, data);
        self.effects.extend(effects);
    }

    pub fn total_rows(&self) -> u32 {
        view::total_rows(&self.inner.pane.active, &self.inner.pane.viewport)
    }

    pub fn status_line_visible(&self) -> bool {
        view::status_line_visible(&self.inner.pane.active)
    }

    pub fn indicator_status_text(&self) -> Option<String> {
        view::indicator_status_text(&self.inner.pane.metadata, &self.inner.pane.active)
    }

    pub fn visible_row(
        &self,
        row: u32,
    ) -> std::borrow::Cow<'_, Row> {
        view::visible_row(
            &self.inner.pane.active,
            &self.inner.pane.viewport,
            self.inner.viewport_offset(),
            row,
        )
        .expect("test requires a stored visible row")
    }

    pub fn row_text(
        &self,
        row: u32,
    ) -> String {
        self.visible_row(row).cells.concat()
    }

    pub fn cell_char(
        &self,
        row: u32,
        col: u32,
    ) -> char {
        self.visible_row(row).cells[col as usize]
            .chars()
            .next()
            .unwrap_or(' ')
    }

    pub fn cursor(&self) -> (u32, u32) {
        (
            self.inner.pane.active.cursor.row,
            self.inner.pane.active.cursor.col,
        )
    }

    pub fn cursor_row(&self) -> u32 {
        self.inner.pane.active.cursor.row
    }

    pub fn cursor_col(&self) -> u32 {
        self.inner.pane.active.cursor.col
    }

    /// Current scroll region as `(top, bottom)`, both inclusive and 0-based.
    pub fn scroll_region(&self) -> (u32, u32) {
        (
            self.inner.pane.active.scroll_top,
            self.inner.pane.active.scroll_bottom,
        )
    }

    pub fn app_cursor_keys(&self) -> bool {
        self.inner.pane.active.app_cursor_keys
    }

    pub fn autowrap(&self) -> bool {
        self.inner.pane.active.autowrap
    }

    /// Row at an absolute grid index, counting from the top of scrollback.
    pub fn grid_row(
        &self,
        index: usize,
    ) -> &Row {
        &self.inner.pane.active.grid.rows[index]
    }

    pub fn grid_row_mut(
        &mut self,
        index: usize,
    ) -> &mut Row {
        &mut self.inner.pane.active.grid.rows[index]
    }

    pub fn hyperlink_at(
        &self,
        row: u32,
        col: u32,
    ) -> Option<&str> {
        view::hyperlink_at(
            &self.inner.pane.active,
            &self.inner.pane.viewport,
            self.inner.viewport_offset(),
            &self.inner.pane.hyperlinks,
            row,
            col,
        )
    }

    pub fn take_bell_pending(&mut self) -> bool {
        std::mem::replace(&mut self.effects.bell, false)
    }

    pub fn take_pending_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.effects.host_bytes)
    }

    pub fn open_search(&mut self) {
        self.inner.update_search(view::SearchAction::Open);
    }

    pub fn search_active(&self) -> bool {
        selection::search_active(&self.inner.view.search)
    }

    pub fn mouse_report(
        &mut self,
        kind: MouseEventKind,
        button: MouseButton,
        col: u32,
        row: u32,
        mods: MouseModifiers,
    ) -> bool {
        let effects = apply_host_input(
            &mut self.inner,
            HostInput::Mouse(HostMouse {
                kind,
                button,
                col,
                row,
                pixel_x: col,
                pixel_y: row,
                mods,
            }),
        );
        let emitted = !effects.is_empty();
        self.effects.host_bytes.extend(effects.host_bytes);
        emitted
    }

    pub fn take_pending_host_resize(&mut self) -> Option<(u32, u32)> {
        self.effects.resize_request.take()
    }

    pub fn paste_text(
        &mut self,
        text: &str,
    ) {
        let effects = apply_host_input(
            &mut self.inner,
            HostInput::PasteText {
                text,
                mode: PasteMode::Terminal,
            },
        );
        self.effects.host_bytes.extend(effects.host_bytes);
    }

    pub fn paste_text_bracketed(
        &mut self,
        text: &str,
    ) {
        let effects = apply_host_input(
            &mut self.inner,
            HostInput::PasteText {
                text,
                mode: PasteMode::Bracketed,
            },
        );
        self.effects.host_bytes.extend(effects.host_bytes);
    }

    pub fn set_default_cursor_style(
        &mut self,
        style: CursorStyle,
    ) {
        settings::set_default_cursor_style(
            &mut self.inner.pane.default_cursor_style,
            &mut self.inner.pane.cursor_style,
            style,
        )
    }

    pub fn set_palette(
        &mut self,
        palette: ColorPalette,
    ) {
        let crate::PaneCore {
            active,
            stash,
            colors:
                crate::pane::PaletteState {
                    palette: current_palette,
                    base_palette,
                    dec_color,
                    runtime_colors,
                    ..
                },
            ..
        } = &mut self.inner.pane;
        settings::set_palette(
            active,
            stash,
            current_palette,
            base_palette,
            dec_color,
            runtime_colors,
            palette,
        );
        self.inner.pane.flush_palette_rows();
        self.inner.view.on_presentation_changed();
    }

    pub fn set_scrollback_policy(
        &mut self,
        limit: u32,
    ) {
        let crate::PaneCore {
            active,
            stash,
            viewport,
            ..
        } = &mut self.inner.pane;
        settings::set_scrollback_policy(active, stash, viewport, limit);
        self.inner.view.clamp_viewport_offset(&self.inner.pane);
    }

    pub fn set_default_status_display(
        &mut self,
        status_display: StatusDisplayKind,
    ) {
        let (pane, views) = self.inner.split_mut();
        let crate::PaneCore {
            active,
            stash,
            viewport,
            colors: crate::pane::PaletteState { palette, .. },
            default_status_display,
            ..
        } = pane;
        settings::set_default_status_display(
            active,
            stash,
            viewport,
            palette,
            default_status_display,
            status_display,
            views,
        );
        pane.on_geometry_changed_with_views(views, false);
    }
}

impl Deref for TestTerm {
    type Target = Terminal;

    fn deref(&self) -> &Terminal {
        &self.inner
    }
}

impl DerefMut for TestTerm {
    fn deref_mut(&mut self) -> &mut Terminal {
        &mut self.inner
    }
}
