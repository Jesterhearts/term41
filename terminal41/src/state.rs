#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use clip41::Clipboard;
use config41::ColorPalette;
use config41::CursorStyle;
use config41::EmojiCompatibilityMode;
use config41::FeaturePermissions;
use config41::StatusLineMode;
use config41::TerminalLimits;

use crate::DecColorState;
use crate::DecModifierKey;
use crate::LocalFunctionKeyControl;
use crate::ModifierKeyControl;
use crate::activity::TerminalActivity;
use crate::dec::color::effective_palette;
use crate::dec::color::state_from_palette as dec_color_state_from_palette;
use crate::dynamic_color::RuntimeColorOverrides;
use crate::io::keyboard::KittyKeyboardState;
use crate::metadata::TerminalMetadata;
use crate::mode;
use crate::protocol_state::TerminalImageState;
use crate::protocol_state::TerminalModes;
use crate::protocol_state::TerminalProtocolState;
use crate::protocol_state::Vt52CursorAddr;
use crate::screen;
use crate::screen::MIN_MAIN_ROWS;
use crate::screen::Screen;
use crate::screen::StatusDisplayKind;
use crate::screen::grid::Viewport;
use crate::screen::hyperlink::HyperlinkRegistry;
use crate::selection::Selection;
use crate::selection::search::SearchState;
use crate::settings;
use crate::snapshot::SnapshotState;

/// A lock-free check that the terminal still uses the captured grid and fonts.
#[derive(Debug, Clone)]
pub struct GridMetricsStamp(Arc<AtomicBool>);

impl GridMetricsStamp {
    pub fn is_current(&self) -> bool {
        !self.0.load(Ordering::Acquire)
    }
}

/// Resident glyph-coverage probe for APC `25a1;q;cp=...` queries.
///
/// Implementations must never block on font discovery or measure glyph
/// advances; terminal cell widths are always deterministic.
pub trait GlyphCoverage: std::fmt::Debug + Send + Sync {
    /// Return whether resident system fonts cover `ch`, or `None` when unknown.
    fn covers(
        &self,
        ch: char,
    ) -> Option<bool>;

    /// Optional identity for deduplicating unchanged coverage updates and
    /// preserving [`GridMetricsStamp`] validity.
    fn identity(&self) -> Option<[usize; 5]> {
        None
    }
}

impl GlyphCoverage for font41::FontCoverage {
    fn covers(
        &self,
        ch: char,
    ) -> Option<bool> {
        Self::covers(self, ch)
    }

    fn identity(&self) -> Option<[usize; 5]> {
        Some(Self::identity(self))
    }
}

#[derive(Debug)]
pub(crate) struct DisplayMetrics {
    /// Cell height in pixels, used to convert sixel image pixel height to rows.
    pub(crate) cell_height: u32,
    /// Cell width in pixels. Stored for kitty display-sizing (`c=`/`r=` keys)
    /// once that path is wired up.
    pub(crate) cell_width: u32,
    pub(crate) glyph_coverage: Option<Arc<dyn GlyphCoverage>>,
    glyph_coverage_identity: Option<[usize; 5]>,
    grid_metrics_stamp: Option<GridMetricsStamp>,
}

#[derive(Debug, Default)]
pub(crate) struct HostReportQueues {
    /// Latest host resize report awaiting delivery by the terminal thread.
    /// A burst of resizes can replace this report before the thread wakes.
    pub(crate) pending_resize_report: Vec<u8>,

    /// Permission replies awaiting delivery by the terminal thread.
    pub(crate) pending_host_replies: Vec<u8>,
    pub(crate) defer_kitty_file_denials: bool,

    /// Configured palette change reports awaiting delivery by the terminal
    /// thread.
    pub(crate) pending_color_scheme_reports: Vec<u8>,

    pub(crate) pending_visibility_reports: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct PaletteState {
    /// Runtime color palette. Stored here so SGR resets, OSC color queries,
    /// and the renderer can all resolve themed colors.
    pub(crate) palette: Arc<ColorPalette>,
    /// User/theme palette before DEC color-table overrides are applied.
    pub(crate) base_palette: ColorPalette,
    /// DEC color-table and lookup-mode state.
    pub(crate) dec_color: Arc<DecColorState>,
    /// Per-session OSC indexed and dynamic-color overrides.
    #[doc(hidden)]
    pub(crate) runtime_colors: Arc<RuntimeColorOverrides>,
    pub(crate) color_stack: crate::dynamic_color::ColorStack,
}

/// Complete mutable terminal state for one tab.
#[derive(Debug)]
pub struct Terminal {
    /// Currently visible screen buffer.
    pub(crate) active: Screen,
    /// Inactive screen buffer used for primary/alternate-screen swapping.
    pub(crate) stash: Screen,
    /// Window-sized viewport shared by the active and stashed screens.
    pub(crate) viewport: Viewport,
    /// Per-viewer primary-screen scrollback offset (`0` = live bottom).
    pub(crate) viewport_offset: u32,
    seen_scrollback_reset_epoch: u64,

    pub(crate) metrics: DisplayMetrics,

    /// System clipboard gateway. Shared between OSC 52 and mouse-driven
    /// copy/paste paths.
    pub clipboard: Clipboard,
    pub(crate) pending_clipboard_read: crate::io::clipboard::ClipboardReads,

    /// Terminal-level modes toggled by escape sequences (DECSET/DECRST,
    /// mode 2004, mode 2026, etc.) and reset together by RIS.
    pub modes: TerminalModes,

    pub(crate) host_reports: HostReportQueues,

    /// Host visibility persists across terminal resets.
    pub(crate) view_hidden: bool,

    /// Active text selection, if any. Positions use absolute row indices so
    /// the selection stays locked to content across scrollback trimming.
    pub(crate) selection: Option<Selection>,
    selection_revision: u64,
    pub(crate) selected_text_baseline: crate::selection::SelectionTextBaseline,
    /// Original cell text for a selection created by closing search.
    pub(crate) search_selection_cells: Option<crate::selection::search::SearchSelectionCells>,

    pub(crate) search: SearchState,

    /// Interns OSC 8 hyperlink targets so each cell only has to carry a
    /// 4-byte id. Lives on the terminal (not per-screen) so a link active
    /// when the alt screen is entered keeps resolving on return.
    pub hyperlinks: HyperlinkRegistry,

    /// Kitty keyboard protocol mode stack. Apps push richer key encodings
    /// here when they want unambiguous Ctrl+letter, Shift+Enter, etc. The
    /// effective flags drive the application's keyboard encoder.
    pub kitty_keyboard: KittyKeyboardState,

    /// Configured cursor shape and blink used when an app asks for the
    /// default cursor style.
    pub default_cursor_style: CursorStyle,

    /// Runtime cursor shape and blink, settable via DECSCUSR (`CSI Ps SP q`)
    /// and cursor-blink private mode 12. The renderer reads this each frame;
    /// the blink phase itself is owned by the renderer.
    pub cursor_style: CursorStyle,

    /// Cursor style saved while an application owns the 1049 alternate screen.
    pub(crate) saved_alt_cursor_style: Option<CursorStyle>,

    /// Saved private mode states for XTSAVE/XTRESTORE (CSI ? Ps s / r).
    pub(crate) saved_private_modes: HashMap<mode::PrivateMode, bool>,

    /// Shell/app metadata surfaced to the host and prompt-selection tools.
    pub metadata: TerminalMetadata,
    pub(crate) shell_prompt_trust: crate::prompt::trust::ShellPromptTrust,

    /// Application activity reported via OSC 7501 and OSC 9;4.
    pub(crate) activity: TerminalActivity,

    /// Image-protocol transmission/storage state plus image-id allocation.
    pub(crate) images: TerminalImageState,

    pub(crate) colors: PaletteState,

    /// State machine for the VT52 `ESC Y Pr Pc` direct cursor address. After
    /// `ESC Y` is dispatched, the next 1-2 byte actions carry the row and
    /// column values. This field persists across `apply` calls so the state
    /// survives the per-action dispatch boundary.
    pub(crate) vt52_cursor_addr: Vt52CursorAddr,
    /// Configured status-line mode used when resetting screens.
    pub default_status_display: StatusDisplayKind,
    /// User-selected legacy emoji compatibility mode.
    pub emoji_compatibility_mode: EmojiCompatibilityMode,
    /// Deterministic width policy for East Asian Ambiguous graphemes under Mode
    /// 2027.
    pub ambiguous_width: crate::AmbiguousWidth,
    /// Vertical motion for Kitty graphics that move the cursor.
    pub kitty_cursor_movement: config41::KittyCursorMovement,
    /// Pixel coordinate convention for SGR mouse reports.
    pub sgr_pixel_origin: config41::SgrPixelOrigin,
    pub(crate) emoji_mode_overridden: bool,
    /// Security-sensitive optional protocol state and feature storage.
    pub protocol: TerminalProtocolState,
    /// Row-level snapshot invalidation state. The dirty rows live in one
    /// sidecar vector instead of on individual [`crate::Row`] values.
    pub(crate) snapshot: SnapshotState,
    pub(crate) synchronized_scene: Option<std::sync::Arc<crate::snapshot::SynchronizedScene>>,
}

impl Terminal {
    pub fn active(&self) -> &Screen {
        &self.active
    }

    pub fn viewport(&self) -> &Viewport {
        &self.viewport
    }

    /// Current effective scrollback offset (`0` = live bottom). Alternate
    /// screens and active VT420 page memory always view offset `0`.
    pub fn viewport_offset(&self) -> u32 {
        if self.viewport_offset == 0
            || self.active.is_alternate
            || screen::page_memory_active(&self.active)
            || self.active.scrollback_reset_epoch != self.seen_scrollback_reset_epoch
        {
            return 0;
        }
        self.viewport_offset
    }

    /// Apply any pending scrollback reset from the primary screen in O(1)
    /// without recomputing rendered layout.
    pub(crate) fn sync_scrollback_reset_epoch(&mut self) -> bool {
        let primary_epoch = self.primary_screen().scrollback_reset_epoch;
        if primary_epoch != self.seen_scrollback_reset_epoch {
            self.viewport_offset = 0;
            self.seen_scrollback_reset_epoch = primary_epoch;
            return true;
        }
        false
    }

    /// Sync the viewer's scrollback offset after scrollback resets or trims.
    pub(crate) fn reconcile_viewport_offset(&mut self) {
        if self.sync_scrollback_reset_epoch() {
            return;
        }
        if self.viewport_offset != 0 {
            let (primary, viewport) = screen::primary_screen_and_viewport_mut(
                &mut self.active,
                &mut self.stash,
                &self.viewport,
            );
            if !screen::page_memory_active(primary) {
                let max = screen::rendered_scrollback_len(primary, &viewport);
                self.viewport_offset = self.viewport_offset.min(max);
            }
        }
    }

    pub fn on_alt_screen(&self) -> bool {
        self.active.is_alternate
    }

    pub(crate) fn primary_screen(&self) -> &Screen {
        if self.on_alt_screen() {
            &self.stash
        } else {
            &self.active
        }
    }

    pub fn palette(&self) -> &ColorPalette {
        &self.colors.palette
    }

    pub fn selection(&self) -> Option<&Selection> {
        self.selection.as_ref()
    }

    /// Read the current search state. Use [`Self::update_search`] to change it.
    pub fn search(&self) -> &SearchState {
        &self.search
    }

    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    /// Replace the selection and invalidate its published highlights together.
    pub fn set_selection(
        &mut self,
        selection: Option<Selection>,
    ) {
        self.selection = selection;
        self.search_selection_cells = None;
        self.selection_changed();
    }

    /// Clear a selection and return whether any selection state was present.
    pub fn clear_selection(&mut self) -> bool {
        let cleared = self.selection.take().is_some();
        if cleared {
            self.selection_removed();
        }
        cleared
    }

    pub(crate) fn selection_removed(&mut self) {
        self.search_selection_cells = None;
        self.stash.grid.edits.cell_watch = None;
        self.stash.grid.edits.damaged_rows.clear();
        self.selection_changed();
    }

    fn selection_changed(&mut self) {
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.selected_text_baseline = crate::selection::SelectionTextBaseline::capture(
            self.selection.as_ref(),
            &self.active,
            &self.viewport,
        );
        self.active.grid.edits.damaged_rows.clear();
        self.watch_selected_rows();
        self.snapshot.mark_all();
    }

    /// Create a terminal with primary and alternate screen buffers.
    ///
    /// `rows` is the total height, including any visible status line. A
    /// height or width below one is treated as one.
    pub fn new(
        cols: u32,
        rows: u32,
        scrollback_limit: u32,
        default_status_display: StatusLineMode,
        feature_permissions: FeaturePermissions,
        limits: TerminalLimits,
        cell_height: u32,
        cell_width: u32,
        palette: ColorPalette,
    ) -> Self {
        Self::with_clipboard(
            cols,
            rows,
            scrollback_limit,
            default_status_display,
            feature_permissions,
            limits,
            cell_height,
            cell_width,
            palette,
            Clipboard::new(),
        )
    }

    /// Construct without initializing the process clipboard.
    pub fn with_clipboard(
        cols: u32,
        rows: u32,
        scrollback_limit: u32,
        default_status_display: StatusLineMode,
        feature_permissions: FeaturePermissions,
        limits: TerminalLimits,
        cell_height: u32,
        cell_width: u32,
        palette: ColorPalette,
        clipboard: Clipboard,
    ) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(MIN_MAIN_ROWS);
        let default_status_display = match default_status_display {
            StatusLineMode::Off => StatusDisplayKind::None,
            StatusLineMode::Indicator => StatusDisplayKind::Indicator,
        };
        let base_palette = palette;
        let dec_color = dec_color_state_from_palette(&base_palette);
        let palette = effective_palette(&base_palette, &dec_color);
        let mut terminal = Self {
            active: Screen::new(
                cols,
                rows,
                scrollback_limit,
                palette.fg,
                palette.bg,
                palette.status_line_fg(),
                palette.status_line_bg(),
            ),
            // The alternate screen does not retain scrollback.
            stash: Screen::new(
                cols,
                rows,
                0,
                palette.fg,
                palette.bg,
                palette.status_line_fg(),
                palette.status_line_bg(),
            ),
            viewport: Viewport { rows, cols, top: 0 },
            viewport_offset: 0,
            seen_scrollback_reset_epoch: 0,
            metrics: DisplayMetrics {
                cell_height,
                cell_width,
                glyph_coverage: None,
                glyph_coverage_identity: None,
                grid_metrics_stamp: None,
            },
            clipboard,
            pending_clipboard_read: Default::default(),
            modes: TerminalModes::new(),
            host_reports: HostReportQueues::default(),
            view_hidden: false,
            selection: None,
            selection_revision: 0,
            selected_text_baseline: Default::default(),
            search_selection_cells: None,
            search: SearchState::new(),
            hyperlinks: HyperlinkRegistry::new(),
            kitty_keyboard: KittyKeyboardState::new(),
            default_cursor_style: CursorStyle::default(),
            cursor_style: CursorStyle::default(),
            saved_alt_cursor_style: None,
            saved_private_modes: HashMap::new(),
            metadata: TerminalMetadata::default(),
            shell_prompt_trust: crate::prompt::trust::ShellPromptTrust::default(),
            activity: TerminalActivity::default(),
            images: TerminalImageState::default(),
            colors: PaletteState {
                palette: Arc::new(palette),
                base_palette,
                dec_color: Arc::new(dec_color),
                runtime_colors: Arc::default(),
                color_stack: Default::default(),
            },
            vt52_cursor_addr: Vt52CursorAddr::Idle,
            default_status_display,
            emoji_compatibility_mode: EmojiCompatibilityMode::Auto,
            ambiguous_width: crate::AmbiguousWidth::Narrow,
            kitty_cursor_movement: Default::default(),
            sgr_pixel_origin: Default::default(),
            emoji_mode_overridden: false,
            protocol: TerminalProtocolState {
                feature_permissions,
                limits,
                ..TerminalProtocolState::default()
            },
            snapshot: SnapshotState::default(),
            synchronized_scene: None,
        };
        let Terminal {
            active,
            stash,
            viewport,
            colors: crate::state::PaletteState { palette, .. },
            default_status_display: current_default_status_display,
            images,
            ..
        } = &mut terminal;
        stash.inline_image_budget = active.inline_image_budget.clone();
        active.kitty_placements = images.kitty_images.placement_lookup();
        stash.kitty_placements = active.kitty_placements.clone();
        stash.is_alternate = true;
        active.image_cell_size = (cell_width.max(1), cell_height.max(1));
        stash.image_cell_size = active.image_cell_size;
        settings::set_default_status_display(
            active,
            stash,
            viewport,
            palette,
            current_default_status_display,
            default_status_display,
            None,
        );
        terminal
    }

    /// Accept authenticated command prompts from hooks installed for this
    /// session.
    pub fn set_shell_prompt_token(
        &mut self,
        token: Option<&str>,
    ) {
        self.shell_prompt_trust.set_token(token);
        self.metadata.shell_revision += 1;
        self.metadata.right_prompt = Default::default();
    }

    /// Whether the current command prompt came from the local shell hooks.
    pub fn trusted_shell_prompt(&self) -> bool {
        self.shell_prompt_trust.draft.authenticated
            && !self.active.is_alternate
            && self.metadata.shell_integration_phase == crate::ShellIntegrationPhase::Command
    }

    pub fn has_seen_authenticated_shell_prompt(&self) -> bool {
        self.shell_prompt_trust.config.prompt_id != 0
    }

    /// Identify the current authenticated prompt independently of its grid row.
    pub fn shell_prompt_id(&self) -> Option<u64> {
        self.trusted_shell_prompt()
            .then_some(self.shell_prompt_trust.config.prompt_id)
    }

    pub fn bash_multiline_replay(&self) -> bool {
        self.trusted_shell_prompt() && self.shell_prompt_trust.draft.bash_multiline_replay
    }

    /// Whether an abbreviation reported by an authenticated Fish prompt may
    /// match the draft.
    pub fn fish_abbreviation_may_match(
        &self,
        draft: &str,
    ) -> bool {
        self.trusted_shell_prompt() && self.shell_prompt_trust.fish_abbreviation_may_match(draft)
    }

    pub fn last_executed_shell_prompt(&self) -> Option<u64> {
        self.shell_prompt_trust
            .history
            .executed_prompt
            .map(|(prompt, _)| prompt)
    }

    pub fn shell_prompt_allows_history(
        &self,
        prompt: u64,
    ) -> bool {
        self.shell_prompt_trust.history.executed_prompt == Some((prompt, true))
    }

    /// Check whether the prompt allowed recording and whether any
    /// shell-reported history text matches the submitted command.
    pub fn shell_prompt_history_matches(
        &self,
        prompt: u64,
        command: &str,
    ) -> bool {
        self.shell_prompt_allows_history(prompt)
            && self
                .shell_prompt_trust
                .history
                .accepted_history_text
                .as_deref()
                .is_none_or(|accepted| accepted == command)
    }

    pub fn fish_prompt_awaiting_history(&self) -> Option<u64> {
        self.shell_prompt_trust.fish_prompt_awaiting_history()
    }

    pub fn shell_prompt_awaiting_execution(&self) -> Option<u64> {
        self.shell_prompt_trust
            .pending
            .execution_prompt
            .map(|(prompt, _)| prompt)
    }

    /// The local file URI reported at an authenticated shell prompt.
    pub fn local_reported_directory(&self) -> Option<&std::path::Path> {
        (self.trusted_shell_prompt() && self.metadata.current_directory_is_local_uri)
            .then_some(self.metadata.current_directory.as_deref())
            .flatten()
    }

    /// Return the logical name and the physical path captured by this prompt.
    pub fn shell_prompt_directory(&self) -> Option<(&std::path::Path, &std::path::Path)> {
        self.trusted_shell_prompt()
            .then_some(self.shell_prompt_trust.draft.directory.as_ref())
            .flatten()
            .map(|(logical, physical)| (logical.as_path(), physical.as_path()))
    }

    /// Prefer the physical path captured by the hook for filesystem operations.
    /// Older hooks may only have reported a local URI.
    pub fn shell_filesystem_directory(&self) -> Option<&std::path::Path> {
        self.shell_prompt_directory()
            .map(|(_, physical)| physical)
            .or_else(|| self.local_reported_directory())
    }

    /// The effective history file reported by the local shell.
    pub fn shell_prompt_history_path(&self) -> Option<&std::path::Path> {
        self.shell_prompt_history_file()?.path()
    }

    /// The history file or disabled state reported by the local shell.
    pub fn shell_prompt_history_file(&self) -> Option<&crate::ShellHistoryFile> {
        self.trusted_shell_prompt()
            .then_some(self.shell_prompt_trust.draft.history.as_ref())
            .flatten()
    }

    /// Borrow the DEC color state currently affecting rendering.
    pub fn dec_color_state(&self) -> &DecColorState {
        &self.colors.dec_color
    }

    /// Return DRCS glyphs in the format expected by the font rasterizer.
    pub fn drcs_render_glyphs(&self) -> font41::DrcsGlyphMap {
        self.protocol.drcs.render_glyphs()
    }

    /// Whether VT macro definition/invocation is allowed for this terminal.
    pub fn macro_feature_enabled(&self) -> bool {
        self.protocol.macro_feature_enabled()
    }

    /// Whether DEC user-defined keys and related keyboard controls are allowed.
    pub fn udk_feature_enabled(&self) -> bool {
        self.protocol.udk_feature_enabled()
    }

    pub fn user_defined_key(
        &self,
        selector: u16,
    ) -> Option<Vec<u8>> {
        self.udk_feature_enabled().then_some(())?;
        self.protocol
            .udks
            .definition(selector)
            .map(ToOwned::to_owned)
    }

    pub fn programmed_udk_selectors(&self) -> Vec<u16> {
        if self.udk_feature_enabled() {
            self.protocol.udks.programmed_selectors()
        } else {
            Vec::new()
        }
    }

    pub fn udks_locked(&self) -> bool {
        self.udk_feature_enabled() && self.protocol.udks.locked()
    }

    pub fn local_function_key_control(
        &self,
        selector: u16,
    ) -> Option<LocalFunctionKeyControl> {
        self.udk_feature_enabled().then_some(())?;
        self.protocol.udks.local_function_key(selector)
    }

    pub fn modifier_key_control(
        &self,
        key: DecModifierKey,
    ) -> ModifierKeyControl {
        if self.udk_feature_enabled() {
            self.protocol.udks.modifier_key(key)
        } else {
            ModifierKeyControl::Modifier
        }
    }

    pub fn dec_modifier_key_report(
        &self,
        key: DecModifierKey,
        pressed: bool,
    ) -> Option<Vec<u8>> {
        (self.modifier_key_control(key) == ModifierKeyControl::Report).then(|| {
            let mut out = Vec::new();
            crate::dec::udk::write_modifier_report(&mut out, self.modes.c1_mode, key, pressed);
            out
        })
    }

    /// Current cell width in pixels.
    pub fn cell_width(&self) -> u32 {
        self.metrics.cell_width
    }

    /// Current cell height in pixels.
    pub fn cell_height(&self) -> u32 {
        self.metrics.cell_height
    }

    /// Keep resident glyph coverage in sync with the renderer for APC `25a1`
    /// queries and grid-metrics invalidation. Mode 2027 grid cell widths do not
    /// depend on font glyph advances.
    pub fn set_glyph_coverage(
        &mut self,
        coverage: Option<Arc<dyn GlyphCoverage>>,
    ) {
        let next_identity = coverage.as_deref().and_then(GlyphCoverage::identity);
        let unchanged = match (&self.metrics.glyph_coverage, &coverage) {
            (None, None) => true,
            (Some(current), Some(_)) => {
                match (self.metrics.glyph_coverage_identity, next_identity) {
                    (Some(prev_id), Some(next_id)) => {
                        prev_id == next_id && current.identity() == Some(prev_id)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        if !unchanged {
            self.invalidate_grid_metrics();
        }
        self.metrics.glyph_coverage = coverage;
        self.metrics.glyph_coverage_identity = next_identity;
    }

    /// Current deterministic width policy for East Asian Ambiguous graphemes.
    pub fn ambiguous_width(&self) -> crate::AmbiguousWidth {
        self.ambiguous_width
    }

    /// Set the deterministic width policy for East Asian Ambiguous graphemes.
    pub fn set_ambiguous_width(
        &mut self,
        policy: crate::AmbiguousWidth,
    ) {
        self.ambiguous_width = policy;
    }

    /// Capture a stamp after applying grid and font metrics under the terminal
    /// lock.
    pub fn grid_metrics_stamp(&mut self) -> GridMetricsStamp {
        self.metrics
            .grid_metrics_stamp
            .get_or_insert_with(|| GridMetricsStamp(Arc::default()))
            .clone()
    }

    pub(crate) fn invalidate_grid_metrics(&mut self) {
        if let Some(stamp) = self.metrics.grid_metrics_stamp.take() {
            stamp.0.store(true, Ordering::Release);
        }
    }

    pub(crate) fn grid_shape(&self) -> (u32, u32, bool) {
        (
            self.viewport.cols,
            self.viewport.rows,
            crate::screen::status_line_visible(&self.active),
        )
    }

    pub fn kitty_images(&self) -> &image41::kitty::KittyImageStore {
        &self.images.kitty_images
    }

    /// Place a fully-decoded sixel image at the current cursor position.
    pub fn place_sixel_image(
        &mut self,
        image: image41::DecodedImage,
    ) {
        let size = (image.width, image.height);
        let baseline = crate::snapshot_dirty::ProtocolBaseline::capture(self, true);
        let hint =
            crate::graphics::place_sixel_image(self, image, size, crate::image::SixelPlan::Replace);
        baseline.reconcile(self, hint);
        self.settle_scrollback();
    }

    /// Apply one approved kitty graphics file request.
    pub fn apply_kitty_file_request(
        &mut self,
        request: crate::KittyFileRequest,
    ) -> crate::TerminalEffects {
        if request.allowed_by(self) {
            self.apply_prepared_kitty_file(request.prepare_with_limits(self.protocol.limits))
        } else {
            self.deny_kitty_file_request(request)
        }
    }

    /// Apply a file result prepared without holding the terminal lock.
    pub fn apply_prepared_kitty_file(
        &mut self,
        file: crate::PreparedKittyFile,
    ) -> crate::TerminalEffects {
        crate::graphics::apply_kitty_file_with_access(
            crate::processing::TerminalAccess::Exclusive(self),
            file,
        )
    }

    /// Release the shared terminal lock while rendering an approved frame.
    pub fn apply_prepared_kitty_file_shared(
        guard: &mut parking_lot::MutexGuard<'_, Self>,
        file: crate::PreparedKittyFile,
    ) -> crate::TerminalEffects {
        crate::graphics::apply_kitty_file_with_access(
            crate::processing::TerminalAccess::Shared(guard),
            file,
        )
    }

    /// Reject one kitty graphics file request.
    pub fn deny_kitty_file_request(
        &mut self,
        request: crate::KittyFileRequest,
    ) -> crate::TerminalEffects {
        crate::graphics::reject_kitty_file(request)
    }

    /// Whether a non-empty selection is active.
    pub fn has_selection(&self) -> bool {
        self.selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    /// Cycle the runtime emoji compatibility mode and return the new mode.
    pub fn cycle_emoji_compatibility_mode(&mut self) -> EmojiCompatibilityMode {
        self.emoji_mode_overridden = true;
        self.emoji_compatibility_mode = self.emoji_compatibility_mode.next();
        self.emoji_compatibility_mode
    }

    /// Resize the active/stashed screen buffers and viewport.
    ///
    /// `rows` is the total height, including any visible status line. At one
    /// row or less, the main display uses the only row.
    pub fn resize(
        &mut self,
        cols: u32,
        rows: u32,
    ) {
        let cols = cols.max(1);
        let rows = rows.max(MIN_MAIN_ROWS);
        if self.viewport.cols == cols
            && crate::screen::total_rows(&self.active, &self.viewport) == rows
        {
            return;
        }
        self.sync_scrollback_reset_epoch();
        let cols_changed = self.viewport.cols != cols;
        crate::metadata::resize_buffers(
            &mut self.active,
            &mut self.stash,
            &mut self.viewport,
            cols,
            rows,
            &mut self.metadata,
            Some(&mut self.viewport_offset),
        );
        self.on_geometry_changed(cols_changed);
    }

    pub(crate) fn on_geometry_changed(
        &mut self,
        cols_changed: bool,
    ) {
        self.sync_scrollback_reset_epoch();
        self.modes.clear_locator_position();
        self.snapshot.invalidate_grid();
        self.invalidate_grid_metrics();
        if cols_changed {
            self.metadata.right_prompt = Default::default();
            self.clear_selection();
        }
        self.search.invalidate();
        self.validate_retained_selection();
        if !cols_changed && let Some(selection) = self.selection.as_ref() {
            self.selected_text_baseline = crate::selection::SelectionTextBaseline::capture(
                Some(selection),
                &self.active,
                &self.viewport,
            );
            if self.search_selection_cells.is_some() {
                self.search_selection_cells =
                    crate::selection::search::SearchSelectionCells::capture(
                        selection,
                        &self.active,
                        &self.viewport,
                    );
            }
        }
        crate::snapshot_dirty::reconcile_command_metadata(self);
        self.snapshot.mark_all();
    }

    /// Queue a mode 2048 report after the host finishes resizing the terminal
    /// and its PTY. The caller must wake the terminal thread to deliver it.
    pub fn queue_resize_report(&mut self) {
        if let Some(size) = self.record_text_area_resize() {
            self.host_reports.pending_resize_report.clear();
            size.write_resize_report(
                self.modes.c1_mode,
                &mut self.host_reports.pending_resize_report,
            );
        }
    }

    pub(crate) fn record_text_area_resize(&mut self) -> Option<crate::report::TextAreaSize> {
        let size = self.unreported_text_area_size()?;
        self.modes.in_band_resize = Some(size);
        Some(size)
    }

    pub(crate) fn unreported_text_area_size(&self) -> Option<crate::report::TextAreaSize> {
        let last_size = self.modes.in_band_resize?;
        let size = crate::report::TextAreaSize::new(
            &self.viewport,
            (self.metrics.cell_width, self.metrics.cell_height),
        );
        (size != last_size).then_some(size)
    }

    /// Mark every cached terminal row dirty. UI code should call this after
    /// mutating renderer-visible state such as selection or search matches.
    pub fn invalidate_snapshot_rows(&mut self) {
        self.snapshot.mark_all();
    }

    /// Whether live image and sticky-prompt geometry still belongs to this
    /// snapshot.
    pub fn matches_render_snapshot(
        &self,
        snapshot: &crate::TermSnapshot,
    ) -> bool {
        // Mutations mark rows dirty before the producer publishes their next
        // snapshot. Checking the live generation also covers that interval.
        self.snapshot.generation() == snapshot.generation
            && self.viewport.cols == snapshot.viewport_cols
            && self.viewport.rows == snapshot.viewport_rows
            && self.viewport_offset() == snapshot.viewport_offset
            && self.active.is_alternate == snapshot.on_alt_screen
    }

    pub(crate) fn flush_palette_rows(&mut self) {
        screen::palette_sync::flush_palette_rows(&mut self.active, &mut self.stash, &self.viewport);
    }

    /// Enforce scrollback limits and retire evicted metadata and selections.
    pub(crate) fn settle_scrollback(&mut self) {
        let min_abs = self.primary_screen().grid.total_popped as u64;
        self.metadata.command_metas.retire_before(min_abs);
        let (primary, viewport) = screen::primary_screen_and_viewport_mut(
            &mut self.active,
            &mut self.stash,
            &self.viewport,
        );
        let trimmed_blocks = screen::trim_scrollback_blocks(primary, &viewport);
        if primary
            .grid
            .edits
            .command_cells
            .as_ref()
            .is_some_and(|(prompt, _)| *prompt < min_abs)
        {
            primary.grid.edits.command_cells = None;
        }
        if trimmed_blocks {
            self.reconcile_viewport_offset();
        } else {
            self.sync_scrollback_reset_epoch();
        }
        self.validate_retained_selection();
    }
}
