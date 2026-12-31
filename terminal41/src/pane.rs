//! Canonical per-pane terminal emulation state shared across attached views.

#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use clip41::Clipboard;
use config41::ColorPalette;
use config41::CursorStyle;
use config41::EmojiCompatibilityMode;
use config41::FeaturePermissions;
use config41::StatusLineMode;
use config41::TerminalLimits;
use utils41::Instant;

use crate::DecColorState;
use crate::DecModifierKey;
use crate::LocalFunctionKeyControl;
use crate::ModifierKeyControl;
use crate::activity::TerminalActivity;
use crate::client_view::ClientView;
use crate::dec::color::effective_palette;
use crate::dec::color::state_from_palette as dec_color_state_from_palette;
use crate::dynamic_color::RuntimeColorOverrides;
use crate::host;
use crate::io::keyboard::KittyKeyboardState;
use crate::metadata::TerminalMetadata;
use crate::mode;
use crate::protocol_state::TerminalImageState;
use crate::protocol_state::TerminalModes;
use crate::protocol_state::TerminalProtocolState;
use crate::protocol_state::Vt52CursorAddr;
use crate::report::write_visibility_report;
use crate::screen;
use crate::screen::MIN_MAIN_ROWS;
use crate::screen::Screen;
use crate::screen::StatusDisplayKind;
use crate::screen::grid::Viewport;
use crate::screen::hyperlink::HyperlinkRegistry;
use crate::settings;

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
    /// Cell width in pixels. Stored for kitty display-sizing (`c=`/`r=` keys).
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

static NEXT_PANE_ID: AtomicU64 = AtomicU64::new(1);

/// Search-specific invalidation computed once per pane mutation and pushed to
/// every attached [`ClientView`] so views preserve incremental search progress
/// across narrow edits and search-neutral control sequences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SearchInvalidation {
    None,
    Full,
    Rows(Range<u64>),
    UnwrappedRows(Range<u64>),
}

/// Snapshot row-invalidation scope computed once per pane mutation and pushed
/// to every attached [`ClientView`] so unchanged row generations stay cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotInvalidation {
    All,
    DocumentRows { first: u64, last: u64 },
    StatusLine,
}

/// Borrowed view of a [`screen::grid::MutatedRegion`] translated into document
/// coordinates by adding `doc_origin`, avoiding per-action heap allocations.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EditedRegionRef<'a> {
    pub(crate) region: &'a screen::grid::MutatedRegion,
    pub(crate) doc_origin: u64,
}

/// Scoped mutable access to non-screen [`PaneCore`] state.
///
/// Exposing only fields that do not require view-level screen or geometry
/// synchronization prevents callers from replacing the canonical [`PaneCore`]
/// or mutating screen buffers out from under attached [`ClientView`]s.
#[derive(Debug)]
pub struct PaneMut<'a> {
    pub clipboard: &'a mut Clipboard,
    pub modes: &'a mut TerminalModes,
    pub metadata: &'a mut TerminalMetadata,
    pub protocol: &'a mut TerminalProtocolState,
}

/// Canonical per-pane VTE state independent of any single attached viewer.
///
/// Screen, geometry, palette, and scrollback mutations flow through an owning
/// [`crate::Terminal`] (single view) or [`crate::PaneSession`] (zero or more
/// attached [`ClientView`]s) so every attached view receives push updates
/// synchronously and stays consistent with canonical pane state.
#[derive(Debug)]
pub struct PaneCore {
    pub(crate) pane_id: u64,
    /// Currently visible screen buffer.
    pub(crate) active: Screen,
    /// Inactive screen buffer used for primary/alternate-screen swapping.
    pub(crate) stash: Screen,
    /// Window-sized viewport shared by the active and stashed screens.
    pub(crate) viewport: Viewport,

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

    /// Interns OSC 8 hyperlink targets so each cell only has to carry a
    /// 4-byte id. Lives on the pane (not per-screen) so a link active when
    /// the alt screen is entered keeps resolving on return.
    pub hyperlinks: HyperlinkRegistry,

    /// Kitty keyboard protocol mode stack. Apps push richer key encodings
    /// here when they want unambiguous Ctrl+letter, Shift+Enter, etc.
    pub kitty_keyboard: KittyKeyboardState,

    /// Configured cursor shape and blink used when an app asks for the
    /// default cursor style.
    pub default_cursor_style: CursorStyle,

    /// Runtime cursor shape and blink, settable via DECSCUSR (`CSI Ps SP q`)
    /// and cursor-blink private mode 12.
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

    /// State machine for the VT52 `ESC Y Pr Pc` direct cursor address.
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
    /// Neutral pre-update scene captured when `DECSET 2026` begins, used as a
    /// fallback for brand-new views attaching mid-update.
    pub(crate) synchronized_scene: Option<Arc<crate::snapshot::SynchronizedScene>>,
    pub(crate) synchronized_update_epoch: u64,
    pub(crate) geometry_invalidated: Arc<AtomicBool>,
    /// Monotonic counter incremented on every host- or protocol-driven
    /// geometry change (grid resize, cell dimensions, DECCOLM, status line).
    pub(crate) geometry_generation: u64,
}

impl PaneCore {
    /// Create a pane with primary and alternate screen buffers.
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
        let mut pane = Self {
            pane_id: NEXT_PANE_ID.fetch_add(1, Ordering::Relaxed),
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
            synchronized_scene: None,
            synchronized_update_epoch: 0,
            geometry_invalidated: Arc::default(),
            geometry_generation: 0,
        };
        let PaneCore {
            active,
            stash,
            viewport,
            colors: PaletteState { palette, .. },
            default_status_display: current_default_status_display,
            images,
            ..
        } = &mut pane;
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
            &mut [],
        );
        pane
    }

    pub(crate) fn with_pane_mut<R>(
        &mut self,
        mutate: impl FnOnce(PaneMut<'_>) -> R,
    ) -> R {
        mutate(PaneMut {
            clipboard: &mut self.clipboard,
            modes: &mut self.modes,
            metadata: &mut self.metadata,
            protocol: &mut self.protocol,
        })
    }

    pub fn active(&self) -> &Screen {
        &self.active
    }

    pub fn viewport(&self) -> &Viewport {
        &self.viewport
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

    pub(crate) fn primary_screen_and_viewport(&self) -> (&Screen, Viewport) {
        if self.active.is_alternate {
            let total_rows = screen::total_rows(&self.active, &self.viewport);
            let rows = total_rows
                .saturating_sub(screen::status_line_rows(&self.stash))
                .max(1);
            (
                &self.stash,
                Viewport {
                    rows,
                    cols: self.viewport.cols,
                    top: 0,
                },
            )
        } else {
            (&self.active, self.viewport)
        }
    }

    pub fn palette(&self) -> &ColorPalette {
        &self.colors.palette
    }

    /// Synchronize single-view `cell_watch` vs multi-view `track_mutated_rows`
    /// selection damage tracking with the currently attached views.
    pub(crate) fn sync_view_tracking(
        &mut self,
        views: &[ClientView],
    ) {
        match views {
            [single] => {
                self.active.grid.edits.track_mutated_rows = false;
                self.stash.grid.edits.track_mutated_rows = false;
                self.active.grid.edits.mutated_rows.clear();
                self.stash.grid.edits.mutated_rows.clear();
                self.active.grid.edits.damaged_rows.clear();
                self.stash.grid.edits.cell_watch = None;
                self.stash.grid.edits.damaged_rows.clear();
                single.watch_selected_rows(self);
            }
            [] => {
                self.active.grid.edits.cell_watch = None;
                self.stash.grid.edits.cell_watch = None;
                self.active.grid.edits.damaged_rows.clear();
                self.stash.grid.edits.damaged_rows.clear();
                self.active.grid.edits.track_mutated_rows = false;
                self.stash.grid.edits.track_mutated_rows = false;
                self.active.grid.edits.mutated_rows.clear();
                self.stash.grid.edits.mutated_rows.clear();
            }
            many => {
                self.active.grid.edits.cell_watch = None;
                self.stash.grid.edits.cell_watch = None;
                self.active.grid.edits.damaged_rows.clear();
                self.stash.grid.edits.damaged_rows.clear();
                let track = many.iter().any(ClientView::has_selection);
                self.active.grid.edits.track_mutated_rows = track;
                self.stash.grid.edits.track_mutated_rows = track;
                if !track {
                    self.active.grid.edits.mutated_rows.clear();
                    self.stash.grid.edits.mutated_rows.clear();
                }
            }
        }
    }

    pub(crate) fn invalidate_geometry_stamp(&mut self) {
        self.geometry_invalidated.store(true, Ordering::Release);
        self.geometry_invalidated = Arc::default();
        self.geometry_generation = self.geometry_generation.wrapping_add(1);
    }

    /// Whether `DECSET 2026` synchronized output is active at `now`.
    pub fn synchronized_update_active_at(
        &self,
        now: Instant,
    ) -> bool {
        self.modes
            .synchronized_update_since
            .is_some_and(|start| host::synchronized_update_active_at(start, now))
    }

    pub(crate) fn clear_synchronized_scene_with_views(
        &mut self,
        views: &mut [ClientView],
    ) {
        self.synchronized_scene = None;
        for view in views {
            view.synchronized_scene = None;
        }
    }

    /// Expire an overdue `DECSET 2026` synchronized-output watchdog and drop
    /// cached pre-update scenes on the pane and all attached views. Returns
    /// whether synchronized output remains active at `now`.
    pub(crate) fn expire_synchronized_update_with_views(
        &mut self,
        views: &mut [ClientView],
        now: Instant,
    ) -> bool {
        let active = self.synchronized_update_active_at(now);
        if !active {
            self.modes.synchronized_update_since = None;
            self.clear_synchronized_scene_with_views(views);
        }
        active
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

    /// Whether live output has overwritten cells inside the current prompt's
    /// command range.
    pub fn command_cells_overwritten(&self) -> bool {
        self.metadata
            .current_prompt_row
            .and_then(|row| self.metadata.command_metas.get(&row))
            .is_some_and(|meta| meta.command_cells_overwritten)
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
            .map(|pending| pending.prompt_id)
    }

    /// The local file URI reported at an authenticated shell prompt.
    pub fn local_reported_directory(&self) -> Option<&std::path::Path> {
        (self.trusted_shell_prompt() && self.metadata.current_directory_is_local_uri)
            .then_some(self.metadata.current_directory.as_deref())
            .flatten()
    }

    pub(crate) fn local_reported_directory_shared(&self) -> Option<Arc<std::path::Path>> {
        (self.trusted_shell_prompt() && self.metadata.current_directory_is_local_uri)
            .then(|| self.metadata.current_directory.as_ref().map(Arc::clone))
            .flatten()
    }

    /// Return the logical name and the physical path captured by this prompt.
    pub fn shell_prompt_directory(&self) -> Option<(&std::path::Path, &std::path::Path)> {
        self.trusted_shell_prompt()
            .then_some(self.shell_prompt_trust.draft.directory.as_deref())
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
            .then_some(self.shell_prompt_trust.draft.history.as_deref())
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

    /// Whether VT macro definition/invocation is allowed for this pane.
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

    pub(crate) fn place_sixel_image_with_views(
        &mut self,
        views: &mut [ClientView],
        image: image41::DecodedImage,
    ) {
        self.sync_view_tracking(views);
        let size = (image.width, image.height);
        let baseline = crate::snapshot_dirty::ProtocolBaseline::capture(self, views, true);
        let hint = crate::graphics::place_sixel_image(
            self,
            image,
            size,
            crate::graphics::SixelPlan::Replace,
        );
        baseline.reconcile(self, views, hint);
        self.settle_scrollback_with_views(views);
    }

    /// Reject one kitty graphics file request.
    pub fn deny_kitty_file_request(
        &mut self,
        request: crate::KittyFileRequest,
    ) -> crate::TerminalEffects {
        crate::graphics::reject_kitty_file(request)
    }

    /// Cycle the runtime emoji compatibility mode and return the new mode.
    pub fn cycle_emoji_compatibility_mode(&mut self) -> EmojiCompatibilityMode {
        self.emoji_mode_overridden = true;
        self.emoji_compatibility_mode = self.emoji_compatibility_mode.next();
        self.emoji_compatibility_mode
    }

    pub(crate) fn resize_with_views(
        &mut self,
        views: &mut [ClientView],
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
        let cols_changed = self.viewport.cols != cols;
        crate::metadata::resize_buffers(
            &mut self.active,
            &mut self.stash,
            &mut self.viewport,
            cols,
            rows,
            &mut self.metadata,
            views,
        );
        self.on_geometry_changed_with_views(views, cols_changed);
    }

    pub(crate) fn on_geometry_changed_with_views(
        &mut self,
        views: &mut [ClientView],
        cols_changed: bool,
    ) {
        self.modes.clear_locator_position();
        self.invalidate_grid_metrics();
        self.invalidate_geometry_stamp();
        if cols_changed {
            self.metadata.right_prompt = Default::default();
        }
        crate::snapshot_dirty::reconcile_command_metadata(self);
        // Always consume pending edit records here so selection damage is
        // validated once against the pre-resize baseline before
        // on_geometry_changed recaptures a new baseline, and never re-checked
        // by reconcile_after_action (which already receives full search and
        // snapshot invalidation from on_geometry_changed). Clear reusable
        // journal buffers in place after reconciling views to keep their
        // allocated capacities.
        self.active.grid.edits.combined_predecessor_row = None;
        let changed_wrap_rows = self.active.grid.edits.changed_wrap_rows.take();
        let sized_text_changed = std::mem::take(&mut self.active.grid.edits.sized_text_changed);
        if views.len() <= 1 && !self.active.grid.edits.damaged_rows.is_empty() {
            let damaged = &mut self.active.grid.edits.damaged_rows;
            damaged.sort_unstable_by_key(|damage| damage.row);
            damaged.dedup_by_key(|damage| damage.row);
        }
        let (edited_region, wrap_rows, sized_text_changed) = if !cols_changed && views.len() > 1 {
            let doc_origin = screen::active_document_offset(&self.active);
            (
                (!self.active.grid.edits.mutated_rows.is_empty()).then_some(EditedRegionRef {
                    region: &self.active.grid.edits.mutated_rows,
                    doc_origin,
                }),
                changed_wrap_rows
                    .map(|rows| doc_origin + rows.start as u64..doc_origin + rows.end as u64),
                sized_text_changed,
            )
        } else {
            (None, None, false)
        };

        for view in views.iter_mut() {
            view.on_geometry_changed(
                self,
                cols_changed,
                &self.active.grid.edits.scrolled_rows,
                &self.active.grid.edits.erased_sized_cells,
                &self.active.grid.edits.damaged_rows,
                edited_region,
                wrap_rows.as_ref(),
                sized_text_changed,
            );
        }
        self.active.grid.edits.scrolled_rows.clear();
        self.active.grid.edits.erased_sized_cells.clear();
        self.active.grid.edits.damaged_rows.clear();
        self.active.grid.edits.mutated_rows.clear();
        self.stash.grid.edits.scrolled_rows.clear();
        self.stash.grid.edits.erased_sized_cells.clear();
        self.stash.grid.edits.damaged_rows.clear();
        self.stash.grid.edits.mutated_rows.clear();
        self.stash.grid.edits.combined_predecessor_row = None;
        self.stash.grid.edits.changed_wrap_rows = None;
        self.stash.grid.edits.sized_text_changed = false;
        self.sync_view_tracking(views);
    }

    /// Queue a mode 2048 report after the host finishes resizing the pane
    /// and its PTY.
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

    pub(crate) fn flush_palette_rows(&mut self) {
        screen::palette_sync::flush_palette_rows(&mut self.active, &mut self.stash, &self.viewport);
    }

    pub(crate) fn settle_scrollback_with_views(
        &mut self,
        views: &mut [ClientView],
    ) {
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
        self.active.grid.edits.combined_predecessor_row = None;
        let changed_wrap_rows = self.active.grid.edits.changed_wrap_rows.take();
        let sized_text_changed = std::mem::take(&mut self.active.grid.edits.sized_text_changed);

        let multi_view = views.len() > 1;
        if !multi_view && !self.active.grid.edits.damaged_rows.is_empty() {
            let damaged = &mut self.active.grid.edits.damaged_rows;
            damaged.sort_unstable_by_key(|damage| damage.row);
            damaged.dedup_by_key(|damage| damage.row);
        }
        let (edited_region, wrap_rows) = if multi_view {
            let doc_origin = screen::active_document_offset(&self.active);
            let edited_region =
                (!self.active.grid.edits.mutated_rows.is_empty()).then_some(EditedRegionRef {
                    region: &self.active.grid.edits.mutated_rows,
                    doc_origin,
                });
            let wrap_rows = changed_wrap_rows
                .map(|rows| doc_origin + rows.start as u64..doc_origin + rows.end as u64);
            (edited_region, wrap_rows)
        } else {
            (None, None)
        };

        let mut any_selection_cleared = false;
        for view in views.iter_mut() {
            if trimmed_blocks {
                view.clamp_viewport_offset(self);
            }
            let had_selection = view.selection.is_some();
            if multi_view {
                if had_selection
                    && !view
                        .invalidate_scrolled_selection(self, &self.active.grid.edits.scrolled_rows)
                {
                    view.invalidate_mutated_selection(
                        self,
                        edited_region,
                        wrap_rows.as_ref(),
                        sized_text_changed,
                        true,
                    );
                }
            } else {
                view.validate_retained_selection(
                    self,
                    &self.active.grid.edits.scrolled_rows,
                    &self.active.grid.edits.damaged_rows,
                );
            }
            if had_selection && view.selection.is_none() {
                any_selection_cleared = true;
            }
        }
        self.active.grid.edits.scrolled_rows.clear();
        self.active.grid.edits.damaged_rows.clear();
        self.active.grid.edits.mutated_rows.clear();
        self.stash.grid.edits.scrolled_rows.clear();
        self.stash.grid.edits.damaged_rows.clear();
        self.stash.grid.edits.mutated_rows.clear();
        self.stash.grid.edits.combined_predecessor_row = None;
        self.stash.grid.edits.changed_wrap_rows = None;
        self.stash.grid.edits.sized_text_changed = false;
        if any_selection_cleared {
            self.sync_view_tracking(views);
        }
    }

    // Both buffers travel across a screen switch. Their sum advances only
    // when one actually scrolls.
    pub(crate) fn scroll_generation(&self) -> u64 {
        self.active
            .scroll_generation
            .wrapping_add(self.stash.scroll_generation)
    }

    pub(crate) fn pace_scroll_since(
        &self,
        before: u64,
    ) -> bool {
        self.smooth_scroll_pacing() && self.scroll_generation() != before
    }

    pub(crate) fn smooth_scroll_pacing(&self) -> bool {
        self.modes.smooth_scroll && self.modes.synchronized_update_since.is_none()
    }

    /// Return whether the session view is currently marked hidden.
    pub fn is_view_hidden(&self) -> bool {
        self.view_hidden
    }

    /// Update the session view's visibility. Use `false` when it may be visible
    /// or when the host cannot determine visibility. Returns whether a new
    /// report is pending so the host can wake the terminal thread.
    pub fn set_view_hidden(
        &mut self,
        hidden: bool,
    ) -> bool {
        if self.view_hidden == hidden {
            return false;
        }
        self.view_hidden = hidden;
        if !self.modes.visibility_reporting {
            return false;
        }
        write_visibility_report(
            &mut self.host_reports.pending_visibility_reports,
            self.modes.c1_mode,
            hidden,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;

    #[test]
    fn column_resize_clears_cell_watch_on_active_grid() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"hello world");
        let sel = crate::selection::start_document_selection(
            term.pane().active(),
            0,
            0,
            crate::selection::SelectionMode::Word,
        );
        term.inner.set_selection(sel);
        assert!(term.pane().active.grid.edits.cell_watch.is_some());

        term.resize(11, 4);
        assert!(!term.inner.has_selection());
        assert!(term.pane().active.grid.edits.cell_watch.is_none());
        assert!(term.pane().stash.grid.edits.cell_watch.is_none());
    }

    #[test]
    fn scroll_region_line_feeds_preserve_edit_journal_capacity() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2;24r\x1b[24;1H\n");
        let cap_after_warmup = term.pane().active.grid.edits.scrolled_rows.capacity();
        assert!(cap_after_warmup > 0);
        let ptr_after_warmup = term.pane().active.grid.edits.scrolled_rows.as_ptr();

        for _ in 0..100 {
            term.process(b"\n");
        }
        assert!(term.pane().active.grid.edits.scrolled_rows.is_empty());
        assert_eq!(
            term.pane().active.grid.edits.scrolled_rows.capacity(),
            cap_after_warmup
        );
        assert_eq!(
            term.pane().active.grid.edits.scrolled_rows.as_ptr(),
            ptr_after_warmup
        );
    }

    #[test]
    fn multi_view_erasing_many_sized_glyphs_compares_each_selected_row_once() {
        let mut session = crate::PaneSession::new(super::PaneCore::with_clipboard(
            120,
            4,
            100,
            config41::StatusLineMode::Off,
            config41::FeaturePermissions::default(),
            config41::TerminalLimits::default(),
            16,
            8,
            config41::ColorPalette::default(),
            clip41::Clipboard::in_memory(),
        ));
        let mut processor = crate::TerminalProcessor::new();
        let mut payload = String::new();
        for _ in 0..30 {
            // Each 2x2 OSC 66 glyph occupies 2 columns on row 0 and row 1;
            // erasing row 0 removes each glyph block in turn, producing 30
            // separate spans touching row 1.
            payload.push_str("\x1b]66;s=2;A\x07");
        }
        // Keep row 1 populated past the lower slices so erasing row 0 leaves
        // row 1 in the rendered layout with identical extracted text.
        payload.push_str("\x1b[2;101Hkeep");
        processor.process_bytes_into_session(&mut session, payload.as_bytes());

        let v1 = session.attach_view();
        let v2 = session.attach_view();
        let sel = crate::selection::Selection {
            anchor: crate::selection::SelectionPoint { row: 1, col: 0 },
            head: crate::selection::SelectionPoint { row: 1, col: 119 },
            mode: crate::selection::SelectionMode::Line,
            origin: crate::selection::SelectionPoint { row: 1, col: 0 },
        };
        session.set_selection(v1, Some(sel.clone()));
        session.set_selection(v2, Some(sel));

        crate::selection::ROWS_COMPARED.set(0);
        // Erase row 0 (1-based row 1): invalidates 30 separate lower-slice
        // spans on row 1 while leaving row 1's extracted text unchanged.
        processor.process_bytes_into_session(&mut session, b"\x1b[1;1H\x1b[2K");
        assert!(session.view(v1).unwrap().has_selection());
        assert!(session.view(v2).unwrap().has_selection());
        // Exactly 1 baseline comparison per view (2 total), not 30 per view.
        assert_eq!(crate::selection::ROWS_COMPARED.get(), 2);
    }
}
