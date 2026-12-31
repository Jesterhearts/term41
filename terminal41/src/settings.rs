//! Runtime settings mutation helpers.

use std::sync::Arc;

use crate::ColorPalette;
use crate::CursorStyle;
use crate::DecColorState;
use crate::EmojiCompatibilityMode;
use crate::FeaturePermissions;
use crate::Screen;
use crate::StatusDisplayKind;
use crate::TerminalLimits;
use crate::TerminalProtocolState;
use crate::Viewport;
use crate::dec::color::effective_palette;
use crate::dec::color::rebase_theme_entries;
use crate::dynamic_color::RuntimeColorOverrides;
use crate::dynamic_color::runtime_palette;
use crate::report::write_color_scheme_report;
use crate::screen;
use crate::screen::palette_sync::apply_palette_to_screens;

/// Configuration values owned by the terminal engine. Applying these together
/// keeps both screens, runtime colors, and published snapshots consistent.
pub struct RuntimeSettings<'a> {
    pub kitty_cursor_movement: config41::KittyCursorMovement,
    pub sgr_pixel_origin: config41::SgrPixelOrigin,
    pub default_pointer: cursor_icon::CursorIcon,
    pub grabbed_pointer: cursor_icon::CursorIcon,
    pub allow_shift_escape: bool,
    pub cursor_style: CursorStyle,
    pub emoji: EmojiCompatibilityMode,
    pub s8c1t: config41::S8C1T,
    pub status_display: StatusDisplayKind,
    pub scrollback_lines: u32,
    pub permissions: &'a FeaturePermissions,
    pub limits: TerminalLimits,
    pub palette: &'a ColorPalette,
}

impl<'a> From<&'a config41::Config> for RuntimeSettings<'a> {
    fn from(config: &'a config41::Config) -> Self {
        Self {
            kitty_cursor_movement: config.compatibility.kitty_cursor_movement,
            sgr_pixel_origin: config.compatibility.sgr_pixel_origin,
            default_pointer: config.compatibility.default_pointer,
            grabbed_pointer: config.compatibility.grabbed_pointer,
            allow_shift_escape: config.allow_shift_escape,
            cursor_style: config.cursor_style,
            emoji: config.compatibility.emoji,
            s8c1t: config.compatibility.s8c1t,
            status_display: match config.status_line {
                config41::StatusLineMode::Off => StatusDisplayKind::None,
                config41::StatusLineMode::Indicator => StatusDisplayKind::Indicator,
            },
            scrollback_lines: config.scrollback_lines,
            permissions: &config.feature_permissions,
            limits: config.limits,
            palette: &config.palette,
        }
    }
}

impl crate::PaneCore {
    pub(crate) fn apply_settings_with_views(
        &mut self,
        views: &mut [crate::ClientView],
        settings: RuntimeSettings<'_>,
    ) {
        if self.default_cursor_style != settings.cursor_style {
            set_default_cursor_style(
                &mut self.default_cursor_style,
                &mut self.cursor_style,
                settings.cursor_style,
            );
        }
        self.kitty_cursor_movement = settings.kitty_cursor_movement;
        self.sgr_pixel_origin = settings.sgr_pixel_origin;
        self.modes.default_pointer = settings.default_pointer;
        self.modes.grabbed_pointer = settings.grabbed_pointer;
        crate::osc::pointer::select(&mut self.modes, self.active.is_alternate);
        self.modes.allow_shift_escape = settings.allow_shift_escape;
        if !settings.allow_shift_escape {
            self.modes.shift_escape = false;
        }
        if self.modes.s8c1t != settings.s8c1t {
            self.modes.s8c1t = settings.s8c1t;
            self.modes.select_c1(crate::C1Mode::SevenBit);
        }
        if !self.emoji_mode_overridden {
            set_emoji_compatibility_mode(&mut self.emoji_compatibility_mode, settings.emoji);
        }
        if self.default_status_display != settings.status_display {
            let grid_before = self.grid_shape();
            let primary_grid_before = {
                let (_, vp) = self.primary_screen_and_viewport();
                (vp.cols, vp.rows)
            };
            crate::metadata::set_default_status_display(
                &mut self.active,
                &mut self.stash,
                &mut self.viewport,
                &self.colors.palette,
                &mut self.default_status_display,
                settings.status_display,
                Some(&mut self.metadata),
                views,
            );
            let grid_changed = self.grid_shape() != grid_before;
            let primary_changed = {
                let (_, vp) = self.primary_screen_and_viewport();
                (vp.cols, vp.rows) != primary_grid_before
            };
            if grid_changed || primary_changed {
                self.on_geometry_changed_with_views(views, false);
            }
        }
        set_scrollback_policy(
            &mut self.active,
            &mut self.stash,
            &self.viewport,
            settings.scrollback_lines,
        );
        for view in views.iter_mut() {
            view.clamp_viewport_offset(self);
        }
        self.settle_scrollback_with_views(views);
        set_feature_permissions(&mut self.protocol, settings.permissions.clone());
        set_terminal_limits(&mut self.protocol, settings.limits);
        let report_palette_change =
            self.modes.color_scheme_reporting && &self.colors.base_palette != settings.palette;
        set_palette(
            &mut self.active,
            &mut self.stash,
            &mut self.colors.palette,
            &mut self.colors.base_palette,
            &mut self.colors.dec_color,
            &self.colors.runtime_colors,
            settings.palette.clone(),
        );
        self.flush_palette_rows();
        if report_palette_change {
            write_color_scheme_report(
                &mut self.host_reports.pending_color_scheme_reports,
                self.modes.c1_mode,
                self.colors.base_palette.bg,
            );
        }
        for view in views.iter_mut() {
            view.on_presentation_changed();
        }
    }

    pub(crate) fn set_cell_dimensions_with_views(
        &mut self,
        views: &mut [crate::ClientView],
        width: u32,
        height: u32,
    ) {
        let cell_size = (width.max(1), height.max(1));
        if (self.metrics.cell_width, self.metrics.cell_height) != cell_size {
            let mut reading_positions = crate::snapshot_dirty::ReadingAnchors::capture(self, views);
            for screen in [&mut self.active, &mut self.stash] {
                screen.image_cell_size = cell_size;
                for placement in screen.images.values_mut().chain(
                    screen
                        .archive
                        .images_mut()
                        .flat_map(|images| images.values_mut()),
                ) {
                    placement.update_cell_size(cell_size);
                }
            }
            reading_positions.restore(self, views);
            (self.metrics.cell_width, self.metrics.cell_height) = cell_size;
            self.on_geometry_changed_with_views(views, false);
        }
    }
}

impl crate::Terminal {
    /// Apply live settings without lowering the existing scrollback limit.
    /// Lowering the limit before confirmation would discard rows even if a
    /// subsequent reload restores it.
    pub fn apply_settings_preserving_scrollback(
        &mut self,
        mut settings: RuntimeSettings<'_>,
    ) {
        let primary = self.pane.primary_screen();
        settings.scrollback_lines = settings.scrollback_lines.max(primary.grid.scrollback_limit);
        self.apply_settings(settings);
    }

    /// Apply terminal settings atomically with respect to snapshot
    /// invalidation. Queue any subscribed palette update for the terminal
    /// thread.
    pub fn apply_settings(
        &mut self,
        settings: RuntimeSettings<'_>,
    ) {
        self.pane
            .apply_settings_with_views(std::slice::from_mut(&mut self.view), settings);
    }

    /// Replace only the protocol feature-permission gates without touching
    /// scrollback, palette rows, or grid geometry.
    pub fn set_feature_permissions(
        &mut self,
        permissions: FeaturePermissions,
    ) {
        set_feature_permissions(&mut self.pane.protocol, permissions);
    }

    /// Update the pixel dimensions used by image protocols. Zero is clamped to
    /// one pixel, matching the minimum rendered cell size.
    pub fn set_cell_dimensions(
        &mut self,
        width: u32,
        height: u32,
    ) {
        self.pane.set_cell_dimensions_with_views(
            std::slice::from_mut(&mut self.view),
            width,
            height,
        );
    }
}

/// Replace the default cursor style.
pub(crate) fn set_default_cursor_style(
    default_cursor_style: &mut CursorStyle,
    cursor_style: &mut CursorStyle,
    style: CursorStyle,
) {
    *default_cursor_style = style;
    *cursor_style = style;
}

/// Replace the default legacy emoji compatibility mode.
pub(crate) fn set_emoji_compatibility_mode(
    emoji_compatibility_mode: &mut EmojiCompatibilityMode,
    mode: EmojiCompatibilityMode,
) {
    *emoji_compatibility_mode = mode;
}

/// Replace the base palette and rebase DEC color-table entries that still
/// matched the old theme defaults.
pub(crate) fn set_palette(
    active: &mut Screen,
    stash: &mut Screen,
    palette: &mut Arc<ColorPalette>,
    base_palette: &mut ColorPalette,
    dec_color: &mut Arc<DecColorState>,
    runtime_colors: &RuntimeColorOverrides,
    new_palette: ColorPalette,
) {
    if *base_palette == new_palette {
        return;
    }
    let old_table = dec_color.table;
    let old_runtime_palette = runtime_palette(base_palette, runtime_colors);
    let new_runtime_palette = runtime_palette(&new_palette, runtime_colors);
    rebase_theme_entries(
        Arc::make_mut(dec_color),
        &old_runtime_palette,
        &new_runtime_palette,
    );
    *base_palette = new_palette;
    let updated = effective_palette(&new_runtime_palette, dec_color);
    if updated == **palette && old_table == dec_color.table {
        return;
    }
    *palette = Arc::new(updated);
    apply_palette_to_screens(active, stash, palette, dec_color);
}

/// Replace terminal feature-permission gates.
pub(crate) fn set_feature_permissions(
    protocol: &mut TerminalProtocolState,
    permissions: FeaturePermissions,
) {
    if protocol.feature_permissions.kitty_graphics_files != permissions.kitty_graphics_files
        || protocol.feature_permissions.kitty_graphics_temporary_media
            != permissions.kitty_graphics_temporary_media
    {
        protocol.kitty_file_policy_generation =
            protocol.kitty_file_policy_generation.wrapping_add(1);
    }
    if protocol.feature_permissions.clipboard != permissions.clipboard {
        protocol.kitty_clipboard.cancel();
        protocol.paste_grant = None;
    }
    if !permissions.notifications {
        protocol.notifications.clear();
    }
    protocol.feature_permissions = permissions;
}

/// Replace terminal resource limits for protocol-owned state.
/// A zero macro storage budget clears definitions. Positive budgets keep
/// existing definitions and constrain future writes.
pub(crate) fn set_terminal_limits(
    protocol: &mut TerminalProtocolState,
    limits: TerminalLimits,
) {
    if limits.macro_storage_bytes == 0 {
        protocol.macros.clear();
    }
    protocol.limits = limits;
}

/// Apply a new scrollback row limit to the primary screen.
///
/// The budget belongs to the primary screen specifically. An alternate screen
/// is a fixed-size page with no history by definition, so it keeps its zero --
/// and while one is up it is `active`, which is why the caller has to say which
/// screen is which rather than handing over whichever one is on display.
pub(crate) fn set_scrollback_policy(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &Viewport,
    limit: u32,
) {
    let (primary, viewport) = screen::primary_screen_and_viewport_mut(active, stash, viewport);
    primary.grid.scrollback_limit = limit;
    primary.trim_scrollback(&viewport);
}

/// Replace the default status-line display mode and resize screens as needed.
pub(crate) fn set_default_status_display(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    palette: &ColorPalette,
    default_status_display: &mut StatusDisplayKind,
    status_display: StatusDisplayKind,
    views: &mut [crate::ClientView],
) {
    crate::metadata::set_default_status_display(
        active,
        stash,
        viewport,
        palette,
        default_status_display,
        status_display,
        None,
        views,
    );
}

#[cfg(test)]
mod tests {
    use config41::CursorShape;
    use palette::Srgb;

    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn applying_unchanged_status_default_preserves_the_application_display() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[2$~");
        assert_eq!(
            crate::view::status_display_kind(term.active()),
            StatusDisplayKind::HostWritable
        );
        let config = config41::Config {
            status_line: config41::StatusLineMode::Off,
            ..config41::Config::default()
        };
        term.inner.apply_settings((&config).into());
        assert_eq!(term.viewport().rows, 23);
        assert_eq!(
            crate::view::status_display_kind(term.active()),
            StatusDisplayKind::HostWritable
        );
    }

    #[test]
    fn config_default_cursor_style_overrides_xterm_default() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.set_default_cursor_style(CursorStyle {
            shape: CursorShape::Underline,
            blink: false,
        });
        assert_eq!(term.pane.default_cursor_style.shape, CursorShape::Underline);
        assert!(!term.pane.default_cursor_style.blink);
        assert_eq!(term.pane.cursor_style.shape, CursorShape::Underline);
        assert!(!term.pane.cursor_style.blink);
    }

    #[test]
    fn an_unconfirmed_settings_reload_keeps_existing_scrollback() {
        let mut term = TestTerm::new(16, 2, 100, 16, 8);
        for i in 0..50 {
            term.process(format!("line {i}\r\n").as_bytes());
        }
        let baseline = term.pane.active.grid.rows.len();
        let partial_save = config41::Config {
            scrollback_lines: 5,
            ..Default::default()
        };
        term.process(b"\x1b[?1049h");
        term.apply_settings_preserving_scrollback((&partial_save).into());
        term.process(b"\x1b[?1049l");
        assert_eq!(term.pane.active.grid.rows.len(), baseline);
        term.process(b"more output\r\n");
        assert_eq!(term.pane.active.grid.rows.len(), baseline + 1);
    }

    #[test]
    fn settings_immediately_retire_evicted_primary_command_metadata() {
        for alternate in [false, true] {
            let mut term = TestTerm::new(10, 2, 100, 16, 8);
            term.process(b"\x1b]133;A\x07$ cmd\x1b]133;B\x07\r\n\x1b]133;C\x07one\r\ntwo\r\nthree");
            let prompt = term.pane.metadata.current_prompt_row.unwrap();
            assert!(term.pane.metadata.command_metas.contains_key(&prompt));
            if alternate {
                term.process(b"\x1b[?1049h");
            }
            let config = config41::Config {
                scrollback_lines: 0,
                ..Default::default()
            };

            term.apply_settings((&config).into());

            let primary = if alternate {
                &term.pane.stash
            } else {
                &term.pane.active
            };
            assert!(primary.grid.total_popped as u64 > prompt);
            assert!(!term.pane.metadata.command_metas.contains_key(&prompt));
        }
    }

    #[test]
    fn set_scrollback_limit_takes_effect_on_next_push() {
        let mut term = TestTerm::new(8, 2, 100, 16, 8);
        for i in 0..50u32 {
            term.process(format!("line{i}\n").as_bytes());
        }
        term.set_scrollback_policy(5);
        for i in 0..20u32 {
            term.process(format!("after{i}\n").as_bytes());
        }
        let max_expected = term.pane.viewport.rows as usize + 5;
        assert!(
            term.pane.active.grid.rows.len() <= max_expected,
            "grid kept {} rows after lowering limit to 5 (max {})",
            term.pane.active.grid.rows.len(),
            max_expected,
        );
    }

    /// The budget belongs to the primary screen. Applying it to whichever
    /// screen happens to be on display leaves the primary stale for as long as
    /// a full-screen app is up, and hands the alternate screen a history it is
    /// not supposed to have.
    #[test]
    fn set_scrollback_limit_targets_the_primary_screen_behind_an_alt_screen() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        for i in 0..50u32 {
            term.process(format!("line{i}\n").as_bytes());
        }
        term.process(b"\x1b[?1049h");
        assert!(term.on_alt_screen());

        term.set_scrollback_policy(7);

        assert_eq!(
            term.pane.active.grid.scrollback_limit, 0,
            "the alternate screen must keep its zero budget"
        );
        assert_eq!(
            term.pane.stash.grid.scrollback_limit, 7,
            "the primary screen behind the app should have taken the new budget"
        );

        term.process(b"\x1b[?1049l");
        assert_eq!(term.pane.active.grid.scrollback_limit, 7);
    }

    #[test]
    fn alt_status_line_does_not_shorten_primary_scrollback_retention() {
        let mut term = TestTerm::new(8, 4, 0, 16, 8);
        term.process(b"one\r\ntwo\r\nthree\r\nfour");
        let rows: Vec<_> = (0..4).map(|row| term.row_text(row)).collect();
        term.process(b"\x1b[?1049h\x1b[2$~");
        assert_eq!(term.viewport().rows, 3);
        term.set_scrollback_policy(0);
        term.process(b"\x1b[?1049l");
        assert_eq!(
            (0..4).map(|row| term.row_text(row)).collect::<Vec<_>>(),
            rows
        );
    }

    #[test]
    fn trimming_plain_scrollback_returns_a_scrolled_view_to_the_cursor() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven");
        term.set_viewport_offset(3);
        term.set_scrollback_policy(0);
        assert_eq!(term.viewport_offset(), 0);
        assert!(term.pane.active.cursor_visible);

        // Restoring a larger scrollback limit and printing new output must keep
        // the view at the live bottom rather than resurrecting the cleared
        // offset.
        term.set_scrollback_policy(100);
        term.process(b"\r\neight");
        assert_eq!(term.viewport_offset(), 0);
    }

    #[test]
    fn test_term_status_display_change_preserves_reading_position() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"row0\r\nrow1\r\nrow2\r\nrow3\r\nrow4\r\nrow5\r\nrow6");
        assert_eq!(term.scroll_viewport_up(2), 2);
        assert_eq!(term.row_text(0).trim_end(), "row1");

        term.set_default_status_display(StatusDisplayKind::Indicator);
        assert_eq!(term.row_text(0).trim_end(), "row1");
    }

    #[test]
    fn set_palette_updates_grid_defaults_and_existing_default_cells() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"ab");
        let old = term.palette().clone();
        let mut new = old.clone();
        new.fg = Srgb::new(10, 20, 30);
        new.bg = Srgb::new(40, 50, 60);

        term.set_palette(new.clone());

        assert_eq!(term.pane.colors.palette.fg, new.fg);
        assert_eq!(term.pane.colors.palette.bg, new.bg);
        assert_eq!(term.pane.active.grid.default_fg, new.fg);
        assert_eq!(term.pane.active.grid.default_bg, new.bg);
        assert_eq!(term.pane.active.grid.rows[0].meta[0].fg, new.fg);
        assert_eq!(term.pane.active.grid.rows[0].meta[0].bg, new.bg);
        assert_eq!(term.pane.active.pen.fg, new.fg);
        assert_eq!(term.pane.active.pen.bg, new.bg);
    }

    #[test]
    fn set_palette_preserves_non_default_foreground_colors() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[31mx");
        let old_fg = term.pane.active.grid.rows[0].meta[0].fg;
        let mut new = term.palette().clone();
        new.fg = Srgb::new(10, 20, 30);
        new.bg = Srgb::new(40, 50, 60);

        term.set_palette(new);

        assert_eq!(term.pane.active.grid.rows[0].meta[0].fg, old_fg);
    }

    #[test]
    fn set_palette_updates_existing_ansi_colors() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[31;41;58;5;1mX");
        let mut new = term.palette().clone();
        let new_red = Srgb::new(9, 10, 11);
        new.ansi[1] = new_red;

        term.set_palette(new);

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(row.meta[0].fg, new_red);
        assert_eq!(row.meta[0].bg, new_red);
        assert_eq!(row.meta[0].underline_color, Some(new_red));
        assert_eq!(term.pane.active.pen.fg, new_red);
        assert_eq!(term.pane.active.pen.bg, new_red);
        assert_eq!(term.pane.active.pen.underline_color, Some(new_red));
    }

    #[test]
    fn set_palette_preserves_truecolor_values_outside_palette() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        let explicit = Srgb::new(1, 2, 3);
        term.process(b"\x1b[38;2;1;2;3;48;2;4;5;6;58;2;7;8;9mX");
        let mut new = term.palette().clone();
        new.fg = Srgb::new(10, 20, 30);
        new.bg = Srgb::new(40, 50, 60);
        new.ansi[1] = Srgb::new(70, 80, 90);

        term.set_palette(new);

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(row.meta[0].fg, explicit);
        assert_eq!(row.meta[0].bg, Srgb::new(4, 5, 6));
        assert_eq!(row.meta[0].underline_color, Some(Srgb::new(7, 8, 9)));
    }

    #[test]
    fn set_palette_distinguishes_equal_indexed_and_truecolor_values() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[31mA\x1b[38;2;205;0;0mB");
        let mut new = term.palette().clone();
        let new_red = Srgb::new(9, 10, 11);
        new.set_indexed_color(1, new_red);

        term.set_palette(new);

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(row.meta[0].fg, new_red);
        assert_eq!(row.meta[1].fg, Srgb::new(205, 0, 0));
    }
}
