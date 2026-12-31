//! Single-viewer [`Terminal`] facade composing canonical [`PaneCore`] state
//! with one attached [`ClientView`].

#![allow(clippy::too_many_arguments)]

use std::sync::Arc;

use clip41::Clipboard;
use config41::ColorPalette;
use config41::EmojiCompatibilityMode;
use config41::FeaturePermissions;
use config41::StatusLineMode;
use config41::TerminalLimits;

use crate::ClientView;
use crate::DecColorState;
use crate::DecModifierKey;
use crate::LocalFunctionKeyControl;
use crate::ModifierKeyControl;
use crate::PaneCore;
use crate::PaneMut;
use crate::PaneSession;
use crate::Screen;
use crate::ViewId;
use crate::Viewport;
use crate::pane::GlyphCoverage;
use crate::pane::GridMetricsStamp;
use crate::selection::Selection;
use crate::selection::search::SearchState;

/// Complete mutable terminal state for one single-viewer tab.
///
/// Composes canonical per-pane VTE state ([`PaneCore`]) with one attached
/// viewer ([`ClientView`]) updated directly on every pane mutation. Upgrade to
/// multi-view sessions via [`Self::into_session`] or construct a
/// [`PaneSession`] directly.
#[derive(Debug)]
pub struct Terminal {
    pub(crate) pane: PaneCore,
    pub(crate) view: ClientView,
}

impl Terminal {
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
        let pane = PaneCore::with_clipboard(
            cols,
            rows,
            scrollback_limit,
            default_status_display,
            feature_permissions,
            limits,
            cell_height,
            cell_width,
            palette,
            clipboard,
        );
        let view = ClientView::new_embedded(&pane);
        Self { pane, view }
    }

    /// Upgrade this single-viewer `Terminal` into a multi-view [`PaneSession`],
    /// preserving the embedded view and returning its [`ViewId`].
    pub fn into_session(self) -> (PaneSession, ViewId) {
        PaneSession::from_terminal(self)
    }

    /// Borrow the canonical per-pane VTE state.
    pub fn pane(&self) -> &PaneCore {
        &self.pane
    }

    /// Mutate non-screen canonical pane fields (clipboard, protocol
    /// permissions, modes, metadata). Screen, geometry, scrollback, and
    /// settings mutations go through [`Terminal`] or [`PaneSession`] so
    /// attached views never fall out of sync.
    pub fn with_pane_mut<R>(
        &mut self,
        mutate: impl FnOnce(PaneMut<'_>) -> R,
    ) -> R {
        self.pane.with_pane_mut(mutate)
    }

    pub(crate) fn pane_mut(&mut self) -> &mut PaneCore {
        &mut self.pane
    }

    /// Borrow the embedded viewer state.
    pub fn view(&self) -> &ClientView {
        &self.view
    }

    pub(crate) fn split_mut(&mut self) -> (&mut PaneCore, &mut [ClientView]) {
        (&mut self.pane, std::slice::from_mut(&mut self.view))
    }

    pub fn active(&self) -> &Screen {
        self.pane.active()
    }

    pub fn viewport(&self) -> &Viewport {
        self.pane.viewport()
    }

    /// Current effective scrollback offset (`0` = live bottom). Alternate
    /// screens and active VT420 page memory always view offset `0`.
    pub fn viewport_offset(&self) -> u32 {
        self.view.viewport_offset(&self.pane)
    }

    pub fn on_alt_screen(&self) -> bool {
        self.pane.on_alt_screen()
    }

    pub fn palette(&self) -> &ColorPalette {
        self.pane.palette()
    }

    pub fn selection(&self) -> Option<&Selection> {
        self.view.selection()
    }

    /// Read the current search state. Use [`Self::update_search`] to change it.
    pub fn search(&self) -> &SearchState {
        self.view.search()
    }

    pub fn selection_revision(&self) -> u64 {
        self.view.selection_revision()
    }

    /// Replace the selection and invalidate its published highlights together.
    pub fn set_selection(
        &mut self,
        selection: Option<Selection>,
    ) {
        self.view.set_selection_for_pane(&self.pane, selection);
        self.pane
            .sync_view_tracking(std::slice::from_ref(&self.view));
    }

    /// Clear a selection and return whether any selection state was present.
    pub fn clear_selection(&mut self) -> bool {
        let cleared = self.view.clear_selection_internal();
        if cleared {
            self.pane
                .sync_view_tracking(std::slice::from_ref(&self.view));
        }
        cleared
    }

    /// Accept authenticated command prompts from hooks installed for this
    /// session.
    pub fn set_shell_prompt_token(
        &mut self,
        token: Option<&str>,
    ) {
        self.pane.set_shell_prompt_token(token);
    }

    /// Whether the current command prompt came from the local shell hooks.
    pub fn trusted_shell_prompt(&self) -> bool {
        self.pane.trusted_shell_prompt()
    }

    pub fn has_seen_authenticated_shell_prompt(&self) -> bool {
        self.pane.has_seen_authenticated_shell_prompt()
    }

    /// Identify the current authenticated prompt independently of its grid row.
    pub fn shell_prompt_id(&self) -> Option<u64> {
        self.pane.shell_prompt_id()
    }

    pub fn bash_multiline_replay(&self) -> bool {
        self.pane.bash_multiline_replay()
    }

    /// Whether an abbreviation reported by an authenticated Fish prompt may
    /// match the draft.
    pub fn fish_abbreviation_may_match(
        &self,
        draft: &str,
    ) -> bool {
        self.pane.fish_abbreviation_may_match(draft)
    }

    pub fn last_executed_shell_prompt(&self) -> Option<u64> {
        self.pane.last_executed_shell_prompt()
    }

    pub fn shell_prompt_allows_history(
        &self,
        prompt: u64,
    ) -> bool {
        self.pane.shell_prompt_allows_history(prompt)
    }

    /// Check whether the prompt allowed recording and whether any
    /// shell-reported history text matches the submitted command.
    pub fn shell_prompt_history_matches(
        &self,
        prompt: u64,
        command: &str,
    ) -> bool {
        self.pane.shell_prompt_history_matches(prompt, command)
    }

    pub fn fish_prompt_awaiting_history(&self) -> Option<u64> {
        self.pane.fish_prompt_awaiting_history()
    }

    pub fn shell_prompt_awaiting_execution(&self) -> Option<u64> {
        self.pane.shell_prompt_awaiting_execution()
    }

    /// The local file URI reported at an authenticated shell prompt.
    pub fn local_reported_directory(&self) -> Option<&std::path::Path> {
        self.pane.local_reported_directory()
    }

    /// Return the logical name and the physical path captured by this prompt.
    pub fn shell_prompt_directory(&self) -> Option<(&std::path::Path, &std::path::Path)> {
        self.pane.shell_prompt_directory()
    }

    /// Prefer the physical path captured by the hook for filesystem operations.
    /// Older hooks may only have reported a local URI.
    pub fn shell_filesystem_directory(&self) -> Option<&std::path::Path> {
        self.pane.shell_filesystem_directory()
    }

    /// The effective history file reported by the local shell.
    pub fn shell_prompt_history_path(&self) -> Option<&std::path::Path> {
        self.pane.shell_prompt_history_path()
    }

    /// The history file or disabled state reported by the local shell.
    pub fn shell_prompt_history_file(&self) -> Option<&crate::ShellHistoryFile> {
        self.pane.shell_prompt_history_file()
    }

    /// Borrow the DEC color state currently affecting rendering.
    pub fn dec_color_state(&self) -> &DecColorState {
        self.pane.dec_color_state()
    }

    /// Return DRCS glyphs in the format expected by the font rasterizer.
    pub fn drcs_render_glyphs(&self) -> font41::DrcsGlyphMap {
        self.pane.drcs_render_glyphs()
    }

    /// Whether VT macro definition/invocation is allowed for this terminal.
    pub fn macro_feature_enabled(&self) -> bool {
        self.pane.macro_feature_enabled()
    }

    /// Whether DEC user-defined keys and related keyboard controls are allowed.
    pub fn udk_feature_enabled(&self) -> bool {
        self.pane.udk_feature_enabled()
    }

    pub fn user_defined_key(
        &self,
        selector: u16,
    ) -> Option<Vec<u8>> {
        self.pane.user_defined_key(selector)
    }

    pub fn programmed_udk_selectors(&self) -> Vec<u16> {
        self.pane.programmed_udk_selectors()
    }

    pub fn udks_locked(&self) -> bool {
        self.pane.udks_locked()
    }

    pub fn local_function_key_control(
        &self,
        selector: u16,
    ) -> Option<LocalFunctionKeyControl> {
        self.pane.local_function_key_control(selector)
    }

    pub fn modifier_key_control(
        &self,
        key: DecModifierKey,
    ) -> ModifierKeyControl {
        self.pane.modifier_key_control(key)
    }

    pub fn dec_modifier_key_report(
        &self,
        key: DecModifierKey,
        pressed: bool,
    ) -> Option<Vec<u8>> {
        self.pane.dec_modifier_key_report(key, pressed)
    }

    /// Current cell width in pixels.
    pub fn cell_width(&self) -> u32 {
        self.pane.cell_width()
    }

    /// Current cell height in pixels.
    pub fn cell_height(&self) -> u32 {
        self.pane.cell_height()
    }

    /// Keep resident glyph coverage in sync with the renderer for APC `25a1`
    /// queries and grid-metrics invalidation. Mode 2027 grid cell widths do not
    /// depend on font glyph advances.
    pub fn set_glyph_coverage(
        &mut self,
        coverage: Option<Arc<dyn GlyphCoverage>>,
    ) {
        self.pane.set_glyph_coverage(coverage);
    }

    /// Current deterministic width policy for East Asian Ambiguous graphemes.
    pub fn ambiguous_width(&self) -> crate::AmbiguousWidth {
        self.pane.ambiguous_width()
    }

    /// Set the deterministic width policy for East Asian Ambiguous graphemes.
    pub fn set_ambiguous_width(
        &mut self,
        policy: crate::AmbiguousWidth,
    ) {
        self.pane.set_ambiguous_width(policy);
    }

    /// Capture a stamp after applying grid and font metrics under the terminal
    /// lock.
    pub fn grid_metrics_stamp(&mut self) -> GridMetricsStamp {
        self.pane.grid_metrics_stamp()
    }

    pub fn kitty_images(&self) -> &image41::kitty::KittyImageStore {
        self.pane.kitty_images()
    }

    /// Place a fully-decoded sixel image at the current cursor position.
    pub fn place_sixel_image(
        &mut self,
        image: image41::DecodedImage,
    ) {
        self.pane
            .place_sixel_image_with_views(std::slice::from_mut(&mut self.view), image);
    }

    /// Apply one approved kitty graphics file request.
    pub fn apply_kitty_file_request(
        &mut self,
        request: crate::KittyFileRequest,
    ) -> crate::TerminalEffects {
        if request.allowed_by(self) {
            self.apply_prepared_kitty_file(request.prepare_with_limits(self.pane.protocol.limits))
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
        self.pane.deny_kitty_file_request(request)
    }

    /// Capture a wait-free handle for validating [`crate::KittyFileRequest`]
    /// policy generations without locking the terminal.
    pub fn kitty_file_policy_handle(&self) -> crate::KittyFilePolicyHandle {
        crate::KittyFilePolicyHandle::from_protocol(&self.pane.protocol)
    }

    /// Capture a read-only [`crate::InputMirror`] for zero-RTT input routing.
    pub fn input_mirror(&self) -> crate::InputMirror {
        crate::InputMirror::capture_unchecked(&self.pane, &self.view)
    }

    /// Whether a non-empty selection is active.
    pub fn has_selection(&self) -> bool {
        self.view.has_selection()
    }

    /// Cycle the runtime emoji compatibility mode and return the new mode.
    pub fn cycle_emoji_compatibility_mode(&mut self) -> EmojiCompatibilityMode {
        self.pane.cycle_emoji_compatibility_mode()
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
        self.pane
            .resize_with_views(std::slice::from_mut(&mut self.view), cols, rows);
    }

    /// Record that a host-queued resize epoch has been applied so the next
    /// published snapshot and input mirror carry it to the frontend.
    pub fn mark_host_resize_epoch(
        &mut self,
        epoch: u64,
    ) {
        self.view.mark_host_resize_epoch(epoch);
    }

    /// Queue a mode 2048 report after the host finishes resizing the terminal
    /// and its PTY. The caller must wake the terminal thread to deliver it.
    pub fn queue_resize_report(&mut self) {
        self.pane.queue_resize_report();
    }

    /// Mark every cached terminal row dirty. UI code should call this after
    /// mutating renderer-visible state such as selection or search matches.
    pub fn invalidate_snapshot_rows(&mut self) {
        self.view.invalidate_snapshot_rows();
    }

    /// Whether live image and sticky-prompt geometry still belongs to this
    /// snapshot.
    pub fn matches_render_snapshot(
        &self,
        snapshot: &crate::TermSnapshot,
    ) -> bool {
        self.view.matches_render_snapshot(&self.pane, snapshot)
    }

    /// Return whether the session view is currently marked hidden.
    pub fn is_view_hidden(&self) -> bool {
        self.pane.is_view_hidden()
    }

    /// Update the session view's visibility.
    pub fn set_view_hidden(
        &mut self,
        hidden: bool,
    ) -> bool {
        self.pane.set_view_hidden(hidden)
    }

    /// Capture the keyboard encoding modes for the active screen.
    pub fn keyboard_modes(&self) -> crate::KeyboardModes {
        self.pane.keyboard_modes()
    }

    pub fn paste_scope(&self) -> clip41::mime::PasteScope {
        self.pane.paste_scope()
    }

    /// If programs cannot request clipboard data, keep ordinary user pastes.
    pub fn paste_events_enabled(&self) -> bool {
        self.pane.paste_events_enabled()
    }

    #[cfg(feature = "native-session")]
    pub fn kitty_paste_event(
        &mut self,
        kind: clip41::ClipboardKind,
        formats: clip41::mime::PasteFormats,
        recipient: Option<(pty_pipe41::PtyForeground, u32)>,
        nonce: Option<[u8; 24]>,
    ) -> Vec<u8> {
        self.pane.kitty_paste_event(kind, formats, recipient, nonce)
    }
}
