//! Multi-view pane session owning one canonical [`PaneCore`] and zero or more
//! attached [`ClientView`]s updated via direct push.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use utils41::Instant;

use crate::ClientView;
use crate::GlyphCoverage;
use crate::PaneCore;
use crate::PaneMut;
use crate::TermSnapshot;
use crate::Terminal;
use crate::TerminalEffects;
use crate::prompt;
use crate::screen;
use crate::selection;
use crate::selection::Selection;
use crate::settings::RuntimeSettings;
use crate::view::ScrollTarget;
use crate::view::SearchAction;

static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(1);

/// Stable identifier for one [`ClientView`] attached to a [`PaneSession`] or
/// [`Terminal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewId(u64);

impl ViewId {
    pub(crate) fn next() -> Self {
        Self(NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

/// Multi-view pane container pairing one canonical [`PaneCore`] with zero or
/// more attached [`ClientView`]s.
///
/// Every pane mutation (PTY output, resize, settings reload, image placement,
/// synchronized-update capture/expiry) pushes updates synchronously to all
/// attached views. Attached views cannot drift from canonical pane state.
#[derive(Debug)]
pub struct PaneSession {
    pub(crate) pane: PaneCore,
    pub(crate) views: Vec<ClientView>,
}

impl PaneSession {
    /// Create a pane session with no attached views.
    pub fn new(mut pane: PaneCore) -> Self {
        pane.sync_view_tracking(&[]);
        Self {
            pane,
            views: Vec::new(),
        }
    }

    /// Upgrade a single-view [`Terminal`] into a multi-view [`PaneSession`],
    /// preserving the existing view and returning its [`ViewId`].
    ///
    /// Once owned by a [`PaneSession`], the migrated view keeps its current
    /// `client_grid_size` independently of later canonical pane resizes until
    /// updated explicitly via [`Self::set_client_grid_size`].
    pub fn from_terminal(mut terminal: Terminal) -> (Self, ViewId) {
        terminal.view.detach_from_pane_grid_size();
        let id = terminal.view.id();
        let mut session = Self {
            pane: terminal.pane,
            views: vec![terminal.view],
        };
        session.pane.sync_view_tracking(&session.views);
        (session, id)
    }

    /// Attach a fresh view initialized to the pane's current viewport size.
    pub fn attach_view(&mut self) -> ViewId {
        let cols = self.pane.viewport.cols;
        let rows = screen::total_rows(&self.pane.active, &self.pane.viewport);
        self.attach_view_with_grid_size(cols, rows)
    }

    /// Attach a fresh view recording explicit client window grid dimensions
    /// `(cols, rows)` for leader sizing/promotion without resizing the
    /// canonical pane or cropping canonical snapshots.
    pub fn attach_view_with_grid_size(
        &mut self,
        cols: u32,
        rows: u32,
    ) -> ViewId {
        let view = ClientView::new_for_pane(&self.pane, cols, rows);
        let id = view.id();
        self.views.push(view);
        self.pane.sync_view_tracking(&self.views);
        id
    }

    /// Detach the view identified by `id`. Returns whether the view existed.
    pub fn detach_view(
        &mut self,
        id: ViewId,
    ) -> bool {
        let Some(index) = self.views.iter().position(|view| view.id() == id) else {
            return false;
        };
        self.views.swap_remove(index);
        self.pane.sync_view_tracking(&self.views);
        true
    }

    /// Number of currently attached views.
    pub fn view_count(&self) -> usize {
        self.views.len()
    }

    /// Iterate over the IDs of all attached views.
    pub fn view_ids(&self) -> impl Iterator<Item = ViewId> + '_ {
        self.views.iter().map(ClientView::id)
    }

    /// Borrow one attached view by [`ViewId`].
    pub fn view(
        &self,
        id: ViewId,
    ) -> Option<&ClientView> {
        self.views.iter().find(|view| view.id() == id)
    }

    /// Borrow all currently attached views.
    pub fn views(&self) -> &[ClientView] {
        &self.views
    }

    /// Capture a read-only [`crate::InputMirror`] for one attached view.
    pub fn input_mirror(
        &self,
        id: ViewId,
    ) -> Option<crate::InputMirror> {
        let view = self.view(id)?;
        Some(crate::InputMirror::capture_unchecked(&self.pane, view))
    }

    /// Borrow the canonical per-pane VTE state.
    pub fn pane(&self) -> &PaneCore {
        &self.pane
    }

    /// Mutate non-screen canonical pane fields (protocol permissions,
    /// clipboard, modes, metadata). Screen, geometry, scrollback, and settings
    /// mutations are exposed on [`PaneSession`] so attached views always stay
    /// in sync.
    pub fn with_pane_mut<R>(
        &mut self,
        mutate: impl FnOnce(PaneMut<'_>) -> R,
    ) -> R {
        self.pane.with_pane_mut(mutate)
    }

    pub(crate) fn split_mut(&mut self) -> (&mut PaneCore, &mut [ClientView]) {
        (&mut self.pane, &mut self.views)
    }

    fn view_index(
        &self,
        id: ViewId,
    ) -> Option<usize> {
        self.views.iter().position(|view| view.id() == id)
    }

    /// Resize the canonical screen buffers and push the reflow/resize update
    /// to every attached view.
    ///
    /// Non-leader views retain their own `client_grid_size`; update a view's
    /// client dimensions separately with [`Self::set_client_grid_size`].
    pub fn resize(
        &mut self,
        cols: u32,
        rows: u32,
    ) {
        self.pane.resize_with_views(&mut self.views, cols, rows);
    }

    /// Apply live settings while preserving any larger scrollback limit.
    pub fn apply_settings_preserving_scrollback(
        &mut self,
        mut settings: RuntimeSettings<'_>,
    ) {
        let primary = self.pane.primary_screen();
        settings.scrollback_lines = settings.scrollback_lines.max(primary.grid.scrollback_limit);
        self.apply_settings(settings);
    }

    /// Apply pane settings atomically and push invalidations to all views.
    pub fn apply_settings(
        &mut self,
        settings: RuntimeSettings<'_>,
    ) {
        self.pane
            .apply_settings_with_views(&mut self.views, settings);
    }

    /// Update pixel cell dimensions used by image protocols and push geometry
    /// updates to all attached views.
    pub fn set_cell_dimensions(
        &mut self,
        width: u32,
        height: u32,
    ) {
        self.pane
            .set_cell_dimensions_with_views(&mut self.views, width, height);
    }

    /// Keep resident glyph coverage in sync with the renderer.
    pub fn set_glyph_coverage(
        &mut self,
        coverage: Option<Arc<dyn GlyphCoverage>>,
    ) {
        self.pane.set_glyph_coverage(coverage);
    }

    /// Queue a mode 2048 resize report after the host finishes resizing the
    /// session and its PTY.
    pub fn queue_resize_report(&mut self) {
        self.pane.queue_resize_report();
    }

    /// Return whether the session is currently marked hidden.
    pub fn is_view_hidden(&self) -> bool {
        self.pane.is_view_hidden()
    }

    /// Update the host's aggregate visibility decision for this session and
    /// queue a mode 2033 visibility report when subscribed.
    pub fn set_view_hidden(
        &mut self,
        hidden: bool,
    ) -> bool {
        self.pane.set_view_hidden(hidden)
    }

    /// Keep Kitty file overflow replies with the permission requests so a host
    /// that settles requests asynchronously can deliver them in order.
    pub fn defer_kitty_file_denials(&mut self) {
        self.pane.defer_kitty_file_denials();
    }

    /// Queue a reply from a host permission decision so it is delivered in
    /// order after earlier effects.
    pub fn queue_host_reply(
        &mut self,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        self.pane.queue_host_reply(bytes)
    }

    /// Append replies generated by the host while handling a PTY batch,
    /// deferring them behind any pending clipboard read.
    pub fn append_pty_replies(
        &mut self,
        effects: &mut TerminalEffects,
        bytes: Vec<u8>,
    ) {
        self.pane.append_pty_replies(effects, bytes);
    }

    /// Accept authenticated command prompts from hooks installed for this
    /// session.
    pub fn set_shell_prompt_token(
        &mut self,
        token: Option<&str>,
    ) {
        self.pane.set_shell_prompt_token(token);
    }

    /// Set the deterministic width policy for East Asian Ambiguous graphemes.
    pub fn set_ambiguous_width(
        &mut self,
        policy: crate::AmbiguousWidth,
    ) {
        self.pane.set_ambiguous_width(policy);
    }

    /// Capture a stamp after applying grid and font metrics under the session
    /// lock.
    pub fn grid_metrics_stamp(&mut self) -> crate::GridMetricsStamp {
        self.pane.grid_metrics_stamp()
    }

    /// Cycle the runtime emoji compatibility mode and return the new mode.
    pub fn cycle_emoji_compatibility_mode(&mut self) -> config41::EmojiCompatibilityMode {
        self.pane.cycle_emoji_compatibility_mode()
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

    /// Map a canonical snapshot viewport row for one attached view to a live
    /// host mouse row, matching [`Self::snapshot_at`] and
    /// [`crate::screen::RenderedLayout`].
    pub fn host_mouse_row_at_viewport_row(
        &self,
        id: ViewId,
        viewport_row: u32,
    ) -> Option<u32> {
        self.view(id)?
            .host_mouse_row_at_viewport_row(&self.pane, viewport_row)
    }

    /// Expire an overdue `DECSET 2026` synchronized-output watchdog across the
    /// pane and all attached views. Returns whether synchronized output remains
    /// active at `now`.
    pub fn expire_synchronized_update(
        &mut self,
        now: Instant,
    ) -> bool {
        self.pane
            .expire_synchronized_update_with_views(&mut self.views, now)
    }

    /// Place a decoded sixel image at the current cursor position and push
    /// scrollback/selection/snapshot updates to all attached views.
    pub fn place_sixel_image(
        &mut self,
        image: image41::DecodedImage,
    ) {
        self.pane
            .place_sixel_image_with_views(&mut self.views, image);
    }

    /// Apply one approved kitty graphics file request.
    pub fn apply_kitty_file_request(
        &mut self,
        request: crate::KittyFileRequest,
    ) -> TerminalEffects {
        if request.allowed_by_pane(&self.pane) {
            self.apply_prepared_kitty_file(request.prepare_with_limits(self.pane.protocol.limits))
        } else {
            self.deny_kitty_file_request(request)
        }
    }

    /// Apply a kitty graphics file result prepared off-lock.
    pub fn apply_prepared_kitty_file(
        &mut self,
        file: crate::PreparedKittyFile,
    ) -> TerminalEffects {
        crate::graphics::apply_kitty_file_with_access(
            crate::processing::TerminalAccess::Session(self),
            file,
        )
    }

    /// Reject one kitty graphics file request.
    pub fn deny_kitty_file_request(
        &mut self,
        request: crate::KittyFileRequest,
    ) -> TerminalEffects {
        self.pane.deny_kitty_file_request(request)
    }

    /// Echo accepted keyboard text in ANSI half-duplex mode.
    pub fn echo_keyboard_input(
        &mut self,
        bytes: &[u8],
    ) -> bool {
        crate::apply::echo_keyboard_input_with_access(
            crate::processing::TerminalAccess::Session(self),
            bytes,
        )
    }

    /// Enforce scrollback limits and push eviction updates to all attached
    /// views.
    pub fn settle_scrollback(&mut self) {
        self.pane.settle_scrollback_with_views(&mut self.views);
    }

    /// Current effective scrollback offset for one attached view.
    pub fn viewport_offset(
        &self,
        id: ViewId,
    ) -> Option<u32> {
        Some(self.view(id)?.viewport_offset(&self.pane))
    }

    /// Record one view's client window grid dimensions `(cols, rows)` for
    /// leader sizing/promotion without resizing the canonical pane or changing
    /// canonical snapshot layout.
    pub fn set_client_grid_size(
        &mut self,
        id: ViewId,
        cols: u32,
        rows: u32,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        self.views[index].set_client_grid_size(cols, rows);
        true
    }

    /// Scroll one view upward into history.
    pub fn scroll_viewport_up(
        &mut self,
        id: ViewId,
        lines: u32,
    ) -> Option<u32> {
        let index = self.view_index(id)?;
        Some(self.views[index].scroll_viewport_up(&self.pane, lines))
    }

    /// Scroll one view downward toward the live bottom.
    pub fn scroll_viewport_down(
        &mut self,
        id: ViewId,
        lines: u32,
    ) -> Option<u32> {
        let index = self.view_index(id)?;
        Some(self.views[index].scroll_viewport_down(&self.pane, lines))
    }

    /// Move one view to a bounded scrollback offset.
    pub fn set_viewport_offset(
        &mut self,
        id: ViewId,
        offset: u32,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        self.views[index].set_viewport_offset(&self.pane, offset);
        true
    }

    /// Jump one view to a prompt or bookmark.
    pub fn scroll_to(
        &mut self,
        id: ViewId,
        target: ScrollTarget,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        self.views[index].scroll_to(&self.pane, target);
        true
    }

    /// Replace one view's selection and synchronize pane selection tracking.
    pub fn set_selection(
        &mut self,
        id: ViewId,
        selection: Option<Selection>,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        self.views[index].set_selection_for_pane(&self.pane, selection);
        self.pane.sync_view_tracking(&self.views);
        true
    }

    /// Clear one view's selection and return whether a selection was present.
    pub fn clear_selection(
        &mut self,
        id: ViewId,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        let cleared = self.views[index].clear_selection_internal();
        if cleared {
            self.pane.sync_view_tracking(&self.views);
        }
        cleared
    }

    /// Copy one view's active selection using the pane's clipboard gateway.
    pub fn copy_selection(
        &self,
        id: ViewId,
        kind: clip41::ClipboardKind,
    ) -> bool {
        let Some(view) = self.view(id) else {
            return false;
        };
        view.copy_selection(&self.pane, kind);
        true
    }

    /// Select the command text associated with a prompt in one view.
    pub fn select_command_for_prompt(
        &mut self,
        id: ViewId,
        prompt: prompt::PromptRef,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        let selected = self.views[index].select_command_for_prompt(&self.pane, prompt);
        if selected {
            self.pane.sync_view_tracking(&self.views);
        }
        selected
    }

    /// Update search, selection, and viewport for one view.
    pub fn update_search(
        &mut self,
        id: ViewId,
        action: SearchAction<'_>,
    ) -> bool {
        self.update_search_with_deadline(id, action, selection::search::scan_deadline())
    }

    pub(crate) fn update_search_with_deadline(
        &mut self,
        id: ViewId,
        action: SearchAction<'_>,
        deadline: Instant,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        if self.views[index].update_search_with_deadline(&self.pane, action, deadline) {
            self.pane.sync_view_tracking(&self.views);
        }
        true
    }

    /// Mark every cached row dirty for one view.
    pub fn invalidate_snapshot_rows(
        &mut self,
        id: ViewId,
    ) -> bool {
        let Some(index) = self.view_index(id) else {
            return false;
        };
        self.views[index].invalidate_snapshot_rows();
        true
    }

    /// Whether live image and sticky-prompt geometry still belongs to one
    /// view's snapshot.
    pub fn matches_render_snapshot(
        &self,
        id: ViewId,
        snapshot: &TermSnapshot,
    ) -> bool {
        self.view(id)
            .is_some_and(|view| view.matches_render_snapshot(&self.pane, snapshot))
    }

    /// Sample a render snapshot for one attached view at `Instant::now()`.
    pub fn snapshot_terminal(
        &mut self,
        id: ViewId,
    ) -> Option<TermSnapshot> {
        self.snapshot_at(id, Instant::now())
    }

    /// Sample a render snapshot for one attached view at `now`.
    pub fn snapshot_at(
        &mut self,
        id: ViewId,
        now: Instant,
    ) -> Option<TermSnapshot> {
        self.pane
            .expire_synchronized_update_with_views(&mut self.views, now);
        let index = self.view_index(id)?;
        Some(crate::snapshot::snapshot_view_at(
            &self.pane,
            &mut self.views[index],
            now,
        ))
    }
}
