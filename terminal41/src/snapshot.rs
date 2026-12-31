use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

static NEXT_SYNC_SCENE_RESET_GEN: AtomicU64 = AtomicU64::new(1 << 63);

use font41::attrs::CellAttrs;
use palette::Srgb;
use tracing::debug_span;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use utils41::Instant;
use utils41::blend_colors;

use crate::ClientView;
use crate::ColorPalette;
use crate::LineAttr;
use crate::PaneCore;
use crate::StatusDisplayKind;
use crate::Terminal;
use crate::host;
use crate::prompt;
use crate::screen::ActiveDisplay;
use crate::selection::is_document_cell_active_match;
use crate::selection::is_document_cell_match;
use crate::selection::is_rendered_row_cell_selected;
use crate::selection::search_active;
use crate::selection::search_state;
use crate::view;

/// Per-row snapshot of terminal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSnapshot {
    /// Row index in the rendered terminal surface. Visible terminal rows start
    /// at 0; a visible status line uses `viewport_rows`.
    pub screen_row: u32,
    /// Monotonic generation of this row. Renderers can skip rows whose
    /// generation matches the last generation they consumed.
    pub generation: u64,
    pub cells: Vec<smol_str::SmolStr>,
    /// Unoccupied columns between the indicator's left text and right badge.
    /// Empty for other rows. Spaces within the text are not padding.
    pub status_padding: std::ops::Range<usize>,
    pub attrs: Vec<CellAttrs>,
    pub fg: Vec<Srgb<u8>>,
    pub bg: Vec<Srgb<u8>>,
    /// Source identity corresponding to each foreground color.
    pub fg_source: Vec<crate::ColorSource>,
    /// Source identity corresponding to each background color.
    pub bg_source: Vec<crate::ColorSource>,
    pub underline_color: Vec<Option<Srgb<u8>>>,
    pub has_link: Vec<bool>,
    /// Coalesced display-column ranges mapped to their resolved OSC 8 URI.
    /// Empty for rows with no visible OSC 8 hyperlinks.
    pub link_urls: Vec<(std::ops::Range<u32>, Arc<str>)>,
    pub line_attr: LineAttr,
    /// Sized text drawn in this row, in column order, including lower slices.
    pub sized_text: Vec<crate::TextSlice>,
    /// Empty highlight masks mean every column is false.
    pub selected: Vec<bool>,
    pub matched: Vec<bool>,
    pub active_match: Vec<bool>,
    /// Shell-integration: this row starts a prompt.
    pub prompt_start: bool,
    /// Verified exit status for the gutter. Other prompts use a neutral marker.
    pub exit_status: Option<i32>,
    /// Renderer-only row inserted between command blocks.
    pub block_separator: bool,
    /// Renderer-only prompt row pinned over the viewport top.
    pub sticky_prompt: bool,
    pub selection_row: Option<crate::selection::CapturedRow>,
}

impl RowSnapshot {
    /// Build a synthetic row with uniform colors and explicit source identity.
    pub fn synthetic(
        cells: Vec<smol_str::SmolStr>,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
        color_source: crate::ColorSource,
    ) -> Self {
        let cols = cells.len();
        Self {
            screen_row: 0,
            generation: 0,
            cells,
            status_padding: 0..0,
            attrs: vec![CellAttrs::default(); cols],
            fg: vec![fg; cols],
            bg: vec![bg; cols],
            fg_source: vec![color_source; cols],
            bg_source: vec![color_source; cols],
            underline_color: vec![None; cols],
            has_link: vec![false; cols],
            link_urls: Vec::new(),
            line_attr: LineAttr::Normal,
            sized_text: Vec::new(),
            selected: Vec::new(),
            matched: Vec::new(),
            active_match: Vec::new(),
            prompt_start: false,
            exit_status: None,
            block_separator: false,
            sticky_prompt: false,
            selection_row: None,
        }
    }

    /// Build a blank row whose colors have default source identity.
    pub fn blank(
        screen_row: u32,
        generation: u64,
        cols: usize,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) -> Self {
        Self {
            screen_row,
            generation,
            ..Self::synthetic(
                vec![blank_cell(); cols],
                fg,
                bg,
                crate::ColorSource::Default,
            )
        }
    }

    pub fn sized_text_at(
        &self,
        col: usize,
    ) -> Option<&crate::TextSlice> {
        crate::TextSlice::at(&self.sized_text, col)
    }

    /// Resolve the OSC 8 hyperlink URI at display column `col`, if any.
    pub fn hyperlink_url(
        &self,
        col: u32,
    ) -> Option<&str> {
        self.link_urls
            .iter()
            .find(|(cols, _)| cols.contains(&col))
            .map(|(_, url)| url.as_ref())
    }
}

/// Snapshot of the search bar state for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSnapshot {
    pub query: String,
    pub mode: crate::selection::SearchMode,
    pub results: crate::selection::SearchResults,
}

/// Affine mapping from displayed viewport rows in a rendered [`TermSnapshot`]
/// to live host mouse rows.
///
/// Viewport rows in `viewport_start .. viewport_start + len` map linearly to
/// host rows `host_start .. host_start + len`. Empty mappings are normalized to
/// `viewport_start = 0, host_start = 0, len = 0`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostMouseRowMap {
    pub viewport_start: u32,
    pub host_start: u32,
    pub len: u32,
}

impl HostMouseRowMap {
    pub(crate) fn from_layout(
        screen: &crate::Screen,
        viewport: &crate::Viewport,
        layout: crate::screen::RenderedLayout,
    ) -> Self {
        if screen.is_alternate || crate::screen::page_memory_active(screen) {
            return Self {
                viewport_start: 0,
                host_start: 0,
                len: viewport.rows,
            };
        }
        let live_local_start = layout.archive_rows + layout.active_view_top;
        let live_local_len = layout.viewport_rows.min(
            screen
                .grid
                .rows
                .len()
                .saturating_sub(layout.active_view_top),
        );
        let live_local_end = live_local_start + live_local_len;
        let visible_start = layout.view_top;
        let visible_end = layout.view_top + layout.visible_rows;
        let overlap_start = visible_start.max(live_local_start);
        let overlap_end = visible_end.min(live_local_end);
        if overlap_start >= overlap_end {
            return Self::default();
        }
        Self {
            viewport_start: (layout.row_offset + (overlap_start - visible_start)) as u32,
            host_start: (overlap_start - live_local_start) as u32,
            len: (overlap_end - overlap_start) as u32,
        }
    }

    /// Map a zero-based displayed viewport row to a zero-based live host mouse
    /// row, or `None` if `viewport_row` is padding or scrolled history.
    pub fn host_row(
        self,
        viewport_row: u32,
    ) -> Option<u32> {
        let delta = viewport_row.checked_sub(self.viewport_start)?;
        if delta >= self.len {
            return None;
        }
        self.host_start.checked_add(delta)
    }
}

/// All terminal state needed for one render frame, captured under the lock.
#[derive(Debug, Clone)]
pub struct TermSnapshot {
    pub visuals: SnapshotVisuals,
    /// Monotonic generation of any renderer-visible terminal change.
    pub generation: u64,
    /// Every row in the visible viewport, plus the visible status line when
    /// present.
    pub rows: Vec<Arc<RowSnapshot>>,
    pub total_rows: u32,
    pub viewport_rows: u32,
    pub viewport_cols: u32,
    /// Non-zero when the viewport is scrolled back from the live bottom.
    pub viewport_offset: u32,
    /// Affine projection from displayed viewport rows in this frame to live
    /// host mouse rows, derived from the frame's `RenderedLayout`.
    pub host_mouse_rows: HostMouseRowMap,
    pub status_line_row: Option<u32>,
    pub status_display: StatusDisplayKind,
    pub drcs_glyphs: font41::DrcsGlyphMap,
    /// Identity of the glyph definitions, shared by snapshots with the same
    /// map.
    pub drcs_generation: u64,
    pub dec_color: Arc<crate::DecColorState>,
    pub palette: Arc<ColorPalette>,
    pub runtime_colors: Arc<crate::RuntimeColorOverrides>,
    pub search_active: bool,
    pub search: Option<SearchSnapshot>,
    /// Cursor position (row, col) if visible and not scrolled off.
    pub cursor: Option<(u32, u32)>,
    pub input_caret: Option<(u32, u32)>,
    pub cursor_style: crate::CursorStyle,
    /// DECSCNM - screen-wide reverse video. When true, default fg/bg are
    /// swapped and per-cell REVERSE is XORed with this.
    pub screen_reverse: bool,
    pub on_alt_screen: bool,
    /// True while the command editor should not render or intercept input.
    pub command_editor_hidden: bool,
    pub mouse_tracking: crate::MouseTracking,
    /// True when `XTSHIFTESCAPE` routes Shift+mouse directly to the
    /// application.
    pub reports_shift_mouse: bool,
    pub synchronized_update_active: bool,
    pub synchronized_scene: Option<Arc<SynchronizedScene>>,
    pub current_title: Option<String>,
    pub current_directory: Option<Arc<std::path::Path>>,
    pub activity: Option<crate::TabActivity>,
    /// Monotonic counter incremented whenever the snapshot shape changes and
    /// consumers must discard cached rows before applying this snapshot.
    pub reset_generation: u64,
}

impl TermSnapshot {
    /// Map a zero-based displayed viewport row in this frame to a zero-based
    /// live host mouse row, or `None` over padding or scrolled history.
    pub fn host_mouse_row_at_viewport_row(
        &self,
        viewport_row: u32,
    ) -> Option<u32> {
        self.host_mouse_rows.host_row(viewport_row)
    }

    /// Resolve the OSC 8 hyperlink URI at `(screen_row, col)`, matching
    /// [`RowSnapshot::screen_row`] (and any pinned sticky prompt applied to row
    /// `0`). Callers converting pointer coordinates must map bottom-aligned
    /// display rows to `screen_row` first.
    pub fn hyperlink_url(
        &self,
        screen_row: u32,
        col: u32,
    ) -> Option<&str> {
        if screen_row >= self.viewport_rows || col >= self.viewport_cols {
            return None;
        }
        self.rows
            .iter()
            .find(|row| row.screen_row == screen_row)?
            .hyperlink_url(col)
    }
}

/// Content that must be sampled from the same grid as the published rows.
/// Changes to grid or cell dimensions invalidate the captured geometry.
/// Ordinary output can safely overtake it.
#[derive(Clone, Default)]
pub struct SnapshotVisuals {
    resized: Arc<AtomicBool>,
    pane_resized: Arc<AtomicBool>,
    owner_pane_id: u64,
    owner_view_id: u64,
    /// Latest host resize epoch applied when this snapshot was captured.
    pub host_resize_epoch: u64,
    /// Set at publication when tracing frame age, before the buffer swap.
    pub published_at: Option<Instant>,
    pub sticky_prompt: Option<Arc<RowSnapshot>>,
    /// Placements sampled at nominal row pitch and capture time.
    pub images: Arc<[crate::VisibleImage]>,
    image_sampler: Option<Arc<crate::screen::placement::screen_images::SnapshotImageSampler>>,
}

impl std::fmt::Debug for SnapshotVisuals {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("SnapshotVisuals")
            .field("image_count", &self.images.len())
            .field("sticky_prompt", &self.sticky_prompt.is_some())
            .finish()
    }
}

impl SnapshotVisuals {
    pub fn resized(&self) -> bool {
        self.resized.load(Ordering::Acquire) || self.pane_resized.load(Ordering::Acquire)
    }

    /// Stable identity `(pane_id, view_id)` of the snapshot source so row
    /// caches reset whenever a renderer switches views or panes.
    pub fn source_id(&self) -> (u64, u64) {
        (self.owner_pane_id, self.owner_view_id)
    }

    pub(crate) fn matches_owner(
        &self,
        pane_id: u64,
        view_id: u64,
    ) -> bool {
        self.owner_pane_id == pane_id && self.owner_view_id == view_id
    }

    /// Sample visible image placements at the renderer's actual row pitch and
    /// frame timestamp without touching live terminal state.
    pub fn sample_images(
        &self,
        pitch: impl FnOnce() -> f32,
        now: Instant,
    ) -> Arc<[crate::VisibleImage]> {
        let Some(sampler) = &self.image_sampler else {
            return Arc::clone(&self.images);
        };
        let row_pitch = pitch();
        if !sampler.needs_resample(row_pitch) {
            return Arc::clone(&self.images);
        }
        sampler.sample(row_pitch, now)
    }
}

pub struct SynchronizedScene {
    pub snapshot: Arc<TermSnapshot>,
    pub images: Arc<[crate::VisibleImage]>,
    pub sampled_at: utils41::Instant,
}

impl std::fmt::Debug for SynchronizedScene {
    fn fmt(
        &self,
        fmt: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        fmt.debug_struct("SynchronizedScene")
            .field("generation", &self.snapshot.generation)
            .field("image_count", &self.images.len())
            .finish()
    }
}
pub(crate) fn bind_synchronized_scene_to_view(
    scene: &SynchronizedScene,
    view_id: u64,
    resized: Arc<AtomicBool>,
) -> Arc<SynchronizedScene> {
    let mut snapshot = (*scene.snapshot).clone();
    snapshot.visuals.owner_view_id = view_id;
    snapshot.visuals.resized = resized;
    Arc::new(SynchronizedScene {
        images: scene.images.clone(),
        snapshot: Arc::new(snapshot),
        sampled_at: scene.sampled_at,
    })
}

pub(crate) fn capture_synchronized_scene(
    pane: &mut PaneCore,
    views: &mut [ClientView],
) {
    let now = Instant::now();
    pane.expire_synchronized_update_with_views(views, now);
    pane.synchronized_update_epoch = pane.synchronized_update_epoch.wrapping_add(1).max(1);
    let epoch = pane.synchronized_update_epoch;
    let mut neutral_scene: Option<Arc<SynchronizedScene>> = None;

    for view in views.iter_mut() {
        let captured = snapshot_view_at(pane, view, now);
        let images = captured.visuals.images.clone();
        if neutral_scene.is_none()
            && view.viewport_offset(pane) == 0
            && !view.has_selection()
            && !view.search.is_active()
        {
            let mut shared = captured.clone();
            // Decouple the neutral fallback scene from this view's
            // client-specific resize invalidation flag while keeping
            // pane-level resize invalidation via `pane_resized`.
            shared.visuals.resized = Arc::default();
            shared.reset_generation = NEXT_SYNC_SCENE_RESET_GEN.fetch_add(1, Ordering::Relaxed);
            neutral_scene = Some(Arc::new(SynchronizedScene {
                images: images.clone(),
                snapshot: Arc::new(shared),
                sampled_at: now,
            }));
        }
        let view_scene = Arc::new(SynchronizedScene {
            images,
            snapshot: Arc::new(captured),
            sampled_at: now,
        });
        view.synchronized_scene = Some((epoch, view_scene));
    }

    let pane_scene = neutral_scene.unwrap_or_else(|| {
        let mut ephemeral = ClientView::new_ephemeral(pane);
        let mut neutral = snapshot_view_at(pane, &mut ephemeral, now);
        neutral.reset_generation = NEXT_SYNC_SCENE_RESET_GEN.fetch_add(1, Ordering::Relaxed);
        let neutral = Arc::new(neutral);
        Arc::new(SynchronizedScene {
            images: neutral.visuals.images.clone(),
            snapshot: neutral,
            sampled_at: now,
        })
    });
    pane.synchronized_scene = Some(pane_scene);
}

fn capture_visuals(
    now: Instant,
    pane: &PaneCore,
    view: &mut ClientView,
    snapshot: &mut TermSnapshot,
    layout: crate::screen::RenderedLayout,
) {
    snapshot.visuals.sticky_prompt = cached_sticky_prompt(pane, view, layout);
    let screen = pane.active();
    if screen.images.is_empty()
        && !pane.kitty_images().has_virtual_placements()
        && !screen.archive.has_images()
    {
        return;
    }
    let nominal_height = pane.cell_height();
    let row_pitch = if snapshot.search_active {
        nominal_height.saturating_mul(snapshot.total_rows).max(1) as f32
            / snapshot.total_rows.saturating_add(1) as f32
    } else {
        nominal_height as f32
    };
    // `view41::terminal_cell_pitch` stays >= nominal unless Find is open. With
    // Find open, steady-state 1-row panes can compress down to 0.5px when the
    // pane is shorter than one cell; multi-row panes keep a tight 0.5x floor so
    // scrollback images far above the viewport are not retained unnecessarily.
    let min_render_pitch = if snapshot.search_active && snapshot.total_rows <= 1 {
        0.5
    } else {
        (row_pitch.min(nominal_height.max(1) as f32) * 0.5).max(1.0)
    };
    let (images, image_sampler) = crate::screen::placement::screen_images::capture_snapshot_images(
        screen,
        pane.viewport(),
        view.viewport_offset(pane),
        (pane.cell_width(), nominal_height),
        row_pitch,
        min_render_pitch,
        pane.kitty_images(),
        now,
        Some(layout),
    );
    snapshot.visuals.images = images;
    snapshot.visuals.image_sampler = image_sampler;
}

pub fn sticky_prompt_for_snapshot(
    terminal: &Terminal,
    snap: &TermSnapshot,
) -> Option<RowSnapshot> {
    sticky_prompt_for_view_snapshot(terminal.pane(), terminal.view(), snap)
}

pub fn sticky_prompt_for_view_snapshot(
    pane: &PaneCore,
    view: &ClientView,
    snap: &TermSnapshot,
) -> Option<RowSnapshot> {
    if !view.belongs_to_pane(pane) || !snap.visuals.matches_owner(pane.pane_id, view.view_id_raw())
    {
        return None;
    }
    if !view.matches_render_snapshot(pane, snap) {
        return snap.visuals.sticky_prompt.as_deref().cloned();
    }
    if pane.on_alt_screen() || snap.on_alt_screen {
        return None;
    }
    let prompt = view::sticky_prompt_above_view(
        pane.active(),
        pane.viewport(),
        view.viewport_offset(pane),
        snap.viewport_rows,
    )?;
    let generation = snap
        .generation
        .wrapping_mul(1_099_511_628_211)
        .wrapping_add(prompt.rendered_row)
        .wrapping_add(1);
    Some(snapshot_sticky_prompt_for_view(
        pane, view, prompt, generation,
    ))
}

pub type TermSnapshotInput = triple_buffer::Input<Arc<TermSnapshot>>;
pub type TermSnapshotOutput = triple_buffer::Output<Arc<TermSnapshot>>;
pub type TermSnapshotPublisher = TermSnapshotInput;

/// Row-generation state for terminal snapshots.
///
/// Keep renderer invalidation in this single sidecar vector rather than on
/// `Row` itself.
#[derive(Debug, Default)]
pub(crate) struct SnapshotState {
    resized: Arc<AtomicBool>,
    // Empty means every row needs the next snapshot's generation. Keep the
    // allocation so repeated scrolls between snapshots only clear the length.
    row_generations: Vec<u64>,
    // Only the current viewport's grid rows. Status and pinned prompts are
    // synthesized separately and can depend on state outside the grid.
    cached_rows: Vec<Arc<RowSnapshot>>,
    cached_status_row: Option<CachedStatusRow>,
    cached_sticky_prompt: Option<CachedStickyPrompt>,
    sticky_generation: u64,
    generation: u64,
    reset_generation: u64,
    shape: Option<SnapshotShape>,
    published_layout: Option<crate::screen::RenderedLayout>,
}

impl SnapshotState {
    pub(crate) fn invalidate_grid(&mut self) {
        self.resized.store(true, Ordering::Release);
        self.resized = Arc::default();
    }

    pub(crate) fn resized_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.resized)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn reset_generation(&self) -> u64 {
        self.reset_generation
    }

    pub(crate) fn advance_generation_past(
        &mut self,
        min_generation: u64,
    ) {
        if self.generation < min_generation {
            self.generation = min_generation;
        }
    }

    pub(crate) fn max_scene_generation(scene: &SynchronizedScene) -> u64 {
        scene
            .snapshot
            .rows
            .iter()
            .map(|row| row.generation)
            .chain(
                scene
                    .snapshot
                    .visuals
                    .sticky_prompt
                    .as_ref()
                    .map(|row| row.generation),
            )
            .chain(std::iter::once(scene.snapshot.generation))
            .max()
            .unwrap_or(0)
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation
    }

    pub(crate) fn mark_row(
        &mut self,
        row: u32,
    ) {
        self.mark_rows(row, row);
    }

    fn mark_row_with_generation(
        &mut self,
        row: u32,
        generation: u64,
    ) {
        let idx = row as usize;
        if idx >= self.row_generations.len() {
            self.row_generations.resize(idx + 1, 0);
        }
        self.row_generations[idx] = generation;
    }

    pub(crate) fn mark_rows(
        &mut self,
        start: u32,
        end: u32,
    ) {
        let generation = self.next_generation();
        if self.row_generations.is_empty() {
            return;
        }
        for row in start.min(end)..=start.max(end) {
            self.mark_row_with_generation(row, generation);
        }
    }

    pub(crate) fn mark_all(&mut self) {
        // Live geometry checks must reject the old snapshot immediately.
        self.sticky_generation = self.next_generation();
        self.row_generations.clear();
    }

    pub(crate) fn published_active_row(
        &self,
        local: usize,
    ) -> Option<u32> {
        let layout = self.published_layout?;
        let row = (layout.archive_rows + local).checked_sub(layout.view_top)?;
        (row < layout.visible_rows).then_some(row as u32)
    }

    pub(crate) fn has_published_layout(&self) -> bool {
        self.published_layout.is_some()
    }

    pub(crate) fn published_document_row(
        &self,
        doc_row: u64,
    ) -> Option<u32> {
        let layout = self.published_layout?;
        let local = layout.document_row_to_local(doc_row)?;
        let row = local.checked_sub(layout.view_top)?;
        (row < layout.visible_rows).then_some(row as u32)
    }

    pub(crate) fn published_status_line_row(&self) -> Option<u32> {
        self.shape.and_then(|shape| shape.status_line_row)
    }

    pub(crate) fn mark_sticky_prompt_if_touched(
        &mut self,
        first: u64,
        last: u64,
    ) {
        if self.cached_sticky_prompt.as_ref().is_some_and(|cached| {
            cached
                .active_absolute_row
                .is_some_and(|row| (first..=last).contains(&row))
        }) {
            self.sticky_generation = self.next_generation();
        }
    }

    pub(crate) fn mark_sticky_prompt_if_document_row_touched(
        &mut self,
        first: u64,
        last: u64,
    ) {
        if self
            .cached_sticky_prompt
            .as_ref()
            .is_some_and(|cached| (first..=last).contains(&cached.key.rendered_row))
        {
            self.sticky_generation = self.next_generation();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotShape {
    on_alt_screen: bool,
    total_rows: u32,
    viewport_rows: u32,
    rendered_terminal_rows: u32,
    rendered_view_top: u32,
    viewport_cols: u32,
    status_line_row: Option<u32>,
}

pub fn terminal_snapshot_buffer(
    terminal: &mut Terminal
) -> (TermSnapshotPublisher, TermSnapshotOutput) {
    let (input, output) = triple_buffer::triple_buffer(&Arc::new(snapshot_terminal(terminal)));
    (input, output)
}

pub fn publish_terminal_snapshot(
    terminal: &mut Terminal,
    publisher: &mut TermSnapshotPublisher,
) {
    publish_terminal_snapshot_at(terminal, publisher, Instant::now());
}

pub(crate) fn publish_terminal_snapshot_at(
    terminal: &mut Terminal,
    publisher: &mut TermSnapshotPublisher,
    now: Instant,
) {
    let mut snapshot = snapshot_at(terminal, now);
    if tracing::enabled!(target: "term41_freshness", tracing::Level::TRACE) {
        snapshot.visuals.published_at = Some(Instant::now());
    }
    publisher.write(Arc::new(snapshot));
}

/// Sample the viewport synchronously. This consumes row changes and retains
/// shared rows for later snapshots. The caller can invalidate its renderer
/// cache when it needs a full redraw.
pub fn snapshot_terminal(terminal: &mut Terminal) -> TermSnapshot {
    snapshot_at(terminal, Instant::now())
}
/// Like `snapshot_terminal`, but sample images and synchronized output at
/// `now`.
pub fn snapshot_at(
    terminal: &mut Terminal,
    now: Instant,
) -> TermSnapshot {
    terminal
        .pane
        .expire_synchronized_update_with_views(std::slice::from_mut(&mut terminal.view), now);
    snapshot_view_at(&terminal.pane, &mut terminal.view, now)
}

/// Sample the viewport for one attached [`ClientView`] without mutating
/// [`PaneCore`].
pub(crate) fn snapshot_view_at(
    pane: &PaneCore,
    view: &mut ClientView,
    now: Instant,
) -> TermSnapshot {
    let vp_rows = pane.viewport.rows;
    let vp_cols = pane.viewport.cols;
    let search_active = search_active(&view.search);
    let status_line_row = crate::screen::status_line_row(&pane.active).map(|_| vp_rows);
    let layout = crate::screen::RenderedLayout::compute(
        &pane.active,
        &pane.viewport,
        vp_rows,
        view.viewport_offset(pane),
    );
    let layout = view.refresh_search_matches(
        pane,
        layout,
        Some(crate::selection::search::scan_deadline()),
    );
    let rendered_terminal_rows = layout.visible_rows as u32;
    let rendered_view_top = layout.view_top as u32;
    let terminal_rows = vp_rows;
    let total_rows = terminal_rows + u32::from(status_line_row.is_some());
    let shape = SnapshotShape {
        on_alt_screen: pane.on_alt_screen(),
        total_rows,
        viewport_rows: terminal_rows,
        rendered_terminal_rows,
        rendered_view_top,
        viewport_cols: vp_cols,
        status_line_row,
    };
    if view.snapshot.shape != Some(shape) {
        view.snapshot.mark_all();
        view.snapshot.cached_rows.clear();
        view.snapshot.shape = Some(shape);
        view.snapshot.reset_generation = view.snapshot.reset_generation.wrapping_add(1).max(1);
    }
    view.snapshot.published_layout = Some(layout);
    ensure_snapshot_len(&mut view.snapshot, total_rows as usize);

    let mut rows = Vec::with_capacity(total_rows as usize);
    debug_span!("copying visible rows").in_scope(|| {
        for row in 0..rendered_terminal_rows {
            let generation = row_generation(&view.snapshot, row);
            if let Some(cached) = view.snapshot.cached_rows.get(row as usize)
                && cached.generation == generation
            {
                rows.push(Arc::clone(cached));
                continue;
            }
            let document_row = layout.local_to_document_row(layout.view_top + row as usize);
            let snapshot = snapshot_rendered_row(pane, view, row, generation, document_row);
            let snapshot = Arc::new(snapshot);
            let cache = &mut view.snapshot.cached_rows;
            if let Some(slot) = cache.get_mut(row as usize) {
                *slot = Arc::clone(&snapshot);
            } else {
                cache.push(Arc::clone(&snapshot));
            }
            rows.push(snapshot);
        }
    });

    if status_line_row.is_some()
        && let Some(status_row) = cached_status_line_row(pane, view, vp_cols)
    {
        rows.push(status_row);
    }

    let search = search_state(&view.search).map(|s| SearchSnapshot {
        query: s.query().to_owned(),
        mode: s.mode(),
        results: s.results(),
    });

    let viewport_offset = view.viewport_offset(pane);
    let input_caret = if viewport_offset == 0 {
        if pane.active.active_display == ActiveDisplay::Status {
            crate::screen::status_line_input_caret_col(&pane.active)
                .map(|col| (terminal_rows, col.min(vp_cols.saturating_sub(1))))
        } else {
            Some((
                layout
                    .cursor_viewport_row(pane.active.cursor.row, layout.view_top)
                    .saturating_sub(layout.row_offset as u32),
                crate::screen::visible_cursor_column(&pane.active, &pane.viewport),
            ))
        }
    } else {
        None
    };

    let synchronized_update_active = pane.synchronized_update_active_at(now);
    let synchronized_scene = if synchronized_update_active {
        let epoch = pane.synchronized_update_epoch;
        view.synchronized_scene
            .as_ref()
            .and_then(|(scene_epoch, scene)| (*scene_epoch == epoch).then(|| Arc::clone(scene)))
            .or_else(|| {
                pane.synchronized_scene.as_ref().map(|scene| {
                    bind_synchronized_scene_to_view(
                        scene,
                        view.view_id_raw(),
                        view.snapshot.resized_flag(),
                    )
                })
            })
    } else {
        view.synchronized_scene = None;
        None
    };
    let current_directory = pane.metadata.current_directory.clone();
    let mut snapshot = TermSnapshot {
        visuals: SnapshotVisuals {
            resized: view.snapshot.resized.clone(),
            pane_resized: Arc::clone(&pane.geometry_invalidated),
            owner_pane_id: pane.pane_id,
            owner_view_id: view.view_id_raw(),
            host_resize_epoch: view.host_resize_epoch,
            published_at: None,
            sticky_prompt: None,
            images: Arc::default(),
            image_sampler: None,
        },
        generation: view.snapshot.generation,
        rows,
        total_rows,
        viewport_rows: terminal_rows,
        viewport_cols: vp_cols,
        viewport_offset,
        host_mouse_rows: HostMouseRowMap::from_layout(&pane.active, &pane.viewport, layout),
        status_line_row,
        status_display: view::status_display_kind(&pane.active),
        drcs_glyphs: pane.drcs_render_glyphs(),
        drcs_generation: pane.protocol.drcs.render_generation(),
        dec_color: Arc::clone(&pane.colors.dec_color),
        palette: Arc::clone(&pane.colors.palette),
        runtime_colors: Arc::clone(&pane.colors.runtime_colors),
        search_active,
        search,
        cursor: input_caret.filter(|_| pane.active.cursor_visible),
        input_caret,
        cursor_style: pane.cursor_style,
        screen_reverse: pane.modes.screen_reverse,
        on_alt_screen: pane.on_alt_screen(),
        command_editor_hidden: command_editor_hidden(pane),
        mouse_tracking: pane.modes.mouse_tracking,
        reports_shift_mouse: pane.modes.reports_shift_mouse(),
        synchronized_update_active,
        synchronized_scene,
        current_title: pane.metadata.current_title.clone(),
        current_directory,
        activity: pane.activity.for_tab(),
        reset_generation: view.snapshot.reset_generation,
    };
    if !synchronized_update_active {
        capture_visuals(now, pane, view, &mut snapshot, layout);
    }
    snapshot
}

fn command_editor_hidden(pane: &PaneCore) -> bool {
    if pane.metadata.shell_integration_phase == crate::ShellIntegrationPhase::Output {
        return true;
    }
    pane.metadata.shell_integration_phase != crate::ShellIntegrationPhase::Command
        && (host::mouse_tracking_enabled(pane.modes.mouse_tracking)
            || pane.active.app_cursor_keys
            || pane.active.app_keypad)
}

fn ensure_snapshot_len(
    snapshot: &mut SnapshotState,
    len: usize,
) {
    if len > snapshot.row_generations.len() {
        snapshot.row_generations.resize(len, snapshot.generation);
    }
}

fn row_generation(
    snapshot: &SnapshotState,
    screen_row: u32,
) -> u64 {
    let idx = screen_row as usize;
    snapshot.row_generations[idx]
}

fn snapshot_rendered_row(
    pane: &PaneCore,
    view: &ClientView,
    row: u32,
    generation: u64,
    document_row: Option<u64>,
) -> RowSnapshot {
    use crate::screen::DocumentRowRef;
    let blank = || blank_terminal_row(row, pane.viewport.cols, &pane.colors.palette, generation);
    let screen = &pane.active;
    let Some(id) = document_row else {
        return blank();
    };
    match crate::screen::resolve_document_row(screen, id) {
        None => blank(),
        Some(DocumentRowRef::Separator) => {
            let mut row = blank();
            row.block_separator = true;
            row.selection_row = Some(crate::selection::CapturedRow::new(
                &crate::Row::default(),
                id,
            ));
            row
        }
        Some(DocumentRowRef::Active { local, .. }) => snapshot_grid_row(
            pane,
            view,
            row,
            &screen.grid.rows[local],
            generation,
            Some(id),
        ),
        Some(DocumentRowRef::Archived { block, local, .. }) => snapshot_grid_row(
            pane,
            view,
            row,
            &block.grid.rows[local],
            generation,
            Some(id),
        ),
    }
}

fn snapshot_grid_row(
    pane: &PaneCore,
    view: &ClientView,
    row: u32,
    grid_row: &crate::Row,
    generation: u64,
    document_row: Option<u64>,
) -> RowSnapshot {
    let cols = grid_row.line_attr.display_cols(pane.viewport.cols);

    let (selected, matched, active_match) = document_row.map_or_else(
        || (Vec::new(), Vec::new(), Vec::new()),
        |id| snapshot_highlights(pane, view, grid_row, cols, id),
    );
    let mut snapshot = RowSnapshot {
        screen_row: row,
        generation,
        cells: grid_row.cells.clone(),
        status_padding: 0..0,
        attrs: grid_row.meta.iter().map(|cell| cell.attrs).collect(),
        fg: grid_row.meta.iter().map(|cell| cell.fg).collect(),
        bg: grid_row.meta.iter().map(|cell| cell.bg).collect(),
        fg_source: grid_row.meta.iter().map(|cell| cell.fg_index()).collect(),
        bg_source: grid_row.meta.iter().map(|cell| cell.bg_index()).collect(),
        underline_color: grid_row
            .meta
            .iter()
            .map(|cell| cell.underline_color)
            .collect(),
        has_link: grid_row
            .meta
            .iter()
            .map(|cell| cell.link.is_some())
            .collect(),
        link_urls: snapshot_row_link_urls(pane, grid_row, document_row),
        line_attr: grid_row.line_attr,
        sized_text: grid_row.sized_text.clone(),
        selected,
        matched,
        active_match,
        prompt_start: document_row.is_some() && grid_row.marks.prompt_start,
        exit_status: document_row.and_then(|_| grid_row.marks.authenticated_prompt?.exit_status),
        block_separator: false,
        sticky_prompt: false,
        selection_row: document_row.map(|id| crate::selection::CapturedRow::new(grid_row, id)),
    };
    crate::screen::palette_sync::resolve_snapshot(
        &pane.active,
        grid_row,
        document_row.is_none(),
        &mut snapshot.fg,
        &mut snapshot.bg,
        &mut snapshot.underline_color,
    );
    normalize_snapshot_row(&mut snapshot, pane.viewport.cols, &pane.colors.palette);
    snapshot
}

fn snapshot_row_link_urls(
    pane: &PaneCore,
    grid_row: &crate::Row,
    document_row: Option<u64>,
) -> Vec<(std::ops::Range<u32>, Arc<str>)> {
    if grid_row.sized_text.is_empty() && grid_row.meta.iter().all(|cell| cell.link.is_none()) {
        return Vec::new();
    }
    let cols = pane.viewport.cols;
    let mut spans: Vec<(std::ops::Range<u32>, Arc<str>)> = Vec::new();
    let mut active: Option<(u32, crate::screen::hyperlink::HyperlinkId, Arc<str>)> = None;
    for col in 0..cols {
        let link_id = match document_row.and_then(|doc_row| {
            crate::selection::rendered_selection_point(&pane.active, doc_row, col)
        }) {
            Some((point, resolved)) => resolved.meta.get(point.col as usize).and_then(|c| c.link),
            None => {
                let (_, logical_col) = grid_row.text_hit(col);
                grid_row.meta.get(logical_col as usize).and_then(|c| c.link)
            }
        };
        match (active.as_mut(), link_id) {
            (Some((_, cur_id, _)), Some(id)) if *cur_id == id => {}
            _ => {
                if let Some((start, _, uri)) = active.take() {
                    spans.push((start..col, uri));
                }
                if let Some(id) = link_id
                    && let Some(uri) = pane.hyperlinks.get_arc(id)
                {
                    active = Some((col, id, uri));
                }
            }
        }
    }
    if let Some((start, _, uri)) = active {
        spans.push((start..cols, uri));
    }
    spans
}

fn snapshot_highlights(
    pane: &PaneCore,
    view: &ClientView,
    grid_row: &crate::Row,
    cols: u32,
    absolute: u64,
) -> (Vec<bool>, Vec<bool>, Vec<bool>) {
    let search = &view.search;
    let highlight = search.is_active() && !search.results_pending() && !search.matches().is_empty();
    let mut selected = view
        .selection
        .as_ref()
        .map_or_else(Vec::new, |_| vec![false; cols as usize]);
    let mut matched = if highlight {
        vec![false; cols as usize]
    } else {
        Vec::new()
    };
    let mut active_match = matched.clone();
    if view.selection.is_some() || highlight {
        let limit = if highlight || view.is_search_selection {
            crate::selection::search::searchable_cells(grid_row, pane.viewport.cols).len() as u32
        } else {
            cols
        };
        let text = grid_row.text();
        let columns_per_cell = u32::from(grid_row.line_attr.text_layout().0.columns_per_cell());
        // Ordinary rows visit anchors in column order. Lower slices of sized
        // text can jump back to earlier rows, so keep point lookups for those.
        let sequential = grid_row.sized_text.is_empty();
        let first = if highlight && sequential {
            search
                .matches()
                .partition_point(|span| span.end_row < absolute)
        } else {
            search.matches().len()
        };
        let mut matches = search.matches().range(first..).peekable();
        for index in 0..cols {
            let (offset, col) = text.logical_text_hit(index);
            let offset = u64::from(offset);
            let index = index as usize;
            let searchable = offset != 0 || col < limit;
            if let Some(selection) = &view.selection
                && (!view.is_search_selection || searchable)
            {
                let scale = if offset == 0 { columns_per_cell } else { 1 };
                selected[index] = is_rendered_row_cell_selected(
                    Some(selection),
                    absolute.saturating_sub(offset),
                    col,
                    scale,
                );
            }
            if highlight && searchable {
                let id = absolute.saturating_sub(offset);
                matched[index] = if sequential {
                    while matches
                        .next_if(|span| (span.end_row, span.end_col) < (id, col))
                        .is_some()
                    {}
                    matches.peek().is_some_and(|span| span.contains(id, col))
                } else {
                    is_document_cell_match(search, id, col)
                };
                active_match[index] = is_document_cell_active_match(search, id, col);
            }
        }
    }
    (selected, matched, active_match)
}

/// Snapshot a pinned document row using the same selection and match flags as
/// its normal position in the viewport.
pub fn snapshot_sticky_prompt(
    terminal: &Terminal,
    prompt: crate::view::StickyPrompt<'_>,
    generation: u64,
) -> RowSnapshot {
    snapshot_sticky_prompt_for_view(terminal.pane(), terminal.view(), prompt, generation)
}

/// Snapshot a pinned document row for a specific [`ClientView`].
pub(crate) fn snapshot_sticky_prompt_for_view(
    pane: &PaneCore,
    view: &ClientView,
    prompt: crate::view::StickyPrompt<'_>,
    generation: u64,
) -> RowSnapshot {
    debug_assert!(view.belongs_to_pane(pane));
    let mut snapshot = snapshot_grid_row(
        pane,
        view,
        0,
        &prompt.row,
        generation,
        Some(prompt.rendered_row),
    );
    snapshot.sticky_prompt = true;
    snapshot
}

#[derive(Debug, PartialEq, Eq)]
struct StickyPromptKey {
    rendered_row: u64,
    row_version: u64,
    palette_generation: u64,
    selection_revision: u64,
    search_active: bool,
}

#[derive(Debug)]
struct CachedStickyPrompt {
    key: StickyPromptKey,
    active_absolute_row: Option<u64>,
    row: Arc<RowSnapshot>,
}

fn cached_sticky_prompt(
    pane: &PaneCore,
    view: &mut ClientView,
    layout: crate::screen::RenderedLayout,
) -> Option<Arc<RowSnapshot>> {
    let prompt = crate::navigation::sticky_prompt_in_layout(&pane.active, layout)?;
    let key = StickyPromptKey {
        rendered_row: prompt.rendered_row,
        row_version: view.snapshot.sticky_generation,
        palette_generation: pane.active.palette_generation,
        selection_revision: view.selection_revision(),
        search_active: search_active(&view.search),
    };
    if let Some(cached) = &view.snapshot.cached_sticky_prompt
        && cached.key == key
    {
        return Some(Arc::clone(&cached.row));
    }
    let generation = view
        .snapshot
        .generation()
        .wrapping_mul(1_099_511_628_211)
        .wrapping_add(key.rendered_row)
        .wrapping_add(1);
    let prompt = view::StickyPrompt {
        row: std::borrow::Cow::Borrowed(prompt.row),
        rendered_row: prompt.rendered_row,
        active_absolute_row: prompt.active_absolute_row,
    };
    let active_absolute_row = prompt.active_absolute_row;
    let row = Arc::new(snapshot_sticky_prompt_for_view(
        pane, view, prompt, generation,
    ));
    view.snapshot.cached_sticky_prompt = Some(CachedStickyPrompt {
        key,
        active_absolute_row,
        row: Arc::clone(&row),
    });
    Some(row)
}

#[derive(Debug, PartialEq, Eq)]
enum StatusRowKey {
    HostWritable {
        generation: u64,
    },
    Indicator {
        text: String,
        udks: UdkIndicator,
        cols: u32,
        row: u32,
        palette_generation: u64,
    },
}

#[derive(Debug)]
struct CachedStatusRow {
    key: StatusRowKey,
    row: Arc<RowSnapshot>,
}

fn cached_status_line_row(
    pane: &PaneCore,
    view: &mut ClientView,
    cols: u32,
) -> Option<Arc<RowSnapshot>> {
    let row = pane.viewport.rows;
    let key = if pane.active.status_display == StatusDisplayKind::Indicator {
        StatusRowKey::Indicator {
            text: prompt::format_indicator_status(
                pane.metadata.current_directory.as_deref(),
                pane.metadata.current_prompt_row,
                &pane.metadata.command_metas,
                pane.primary_screen(),
            ),
            udks: UdkIndicator {
                enabled: pane.udk_feature_enabled(),
                locked: pane.udks_locked(),
                keys: pane.programmed_udk_selectors(),
            },
            cols,
            row,
            palette_generation: pane.active.palette_generation,
        }
    } else {
        StatusRowKey::HostWritable {
            generation: row_generation(&view.snapshot, row),
        }
    };
    if let Some(cached) = &view.snapshot.cached_status_row
        && cached.key == key
    {
        return Some(Arc::clone(&cached.row));
    }
    let snapshot = match &key {
        StatusRowKey::HostWritable { generation } => snapshot_grid_row(
            pane,
            view,
            row,
            crate::screen::status_line_row(&pane.active)?,
            *generation,
            None,
        ),
        StatusRowKey::Indicator { text, udks, .. } => {
            view.snapshot.mark_row(row);
            status_line_indicator_row(
                text,
                udks,
                cols,
                &pane.colors.palette,
                row,
                row_generation(&view.snapshot, row),
            )
        }
    };
    let row = Arc::new(snapshot);
    view.snapshot.cached_status_row = Some(CachedStatusRow {
        key,
        row: Arc::clone(&row),
    });
    Some(row)
}

fn normalize_snapshot_row(
    row: &mut RowSnapshot,
    cols: u32,
    palette: &ColorPalette,
) {
    let cols = cols as usize;
    row.cells.resize(cols, blank_cell());
    row.attrs.resize(cols, CellAttrs::default());
    row.fg.resize(cols, palette.fg);
    row.bg.resize(cols, palette.bg);
    row.fg_source.resize(cols, crate::ColorSource::Default);
    row.bg_source.resize(cols, crate::ColorSource::Default);
    row.underline_color.resize(cols, None);
    row.has_link.resize(cols, false);
}

fn blank_terminal_row(
    screen_row: u32,
    cols: u32,
    palette: &ColorPalette,
    generation: u64,
) -> RowSnapshot {
    RowSnapshot::blank(
        screen_row,
        generation,
        cols as usize,
        palette.fg,
        palette.bg,
    )
}

fn blank_cell() -> smol_str::SmolStr {
    smol_str::SmolStr::new_inline(" ")
}

#[derive(Debug, PartialEq, Eq)]
struct UdkIndicator {
    enabled: bool,
    locked: bool,
    keys: Vec<u16>,
}

fn status_line_indicator_row(
    text: &str,
    udks: &UdkIndicator,
    cols: u32,
    palette: &ColorPalette,
    screen_row: u32,
    generation: u64,
) -> RowSnapshot {
    let mut row = RowSnapshot::blank(
        screen_row,
        generation,
        cols as usize,
        palette.status_line_fg(),
        palette.status_line_bg(),
    );
    let right = format_udk_indicator(udks);
    let right_width = status_text_width(&right);
    let right_start = (cols as usize).saturating_sub(right_width);
    let left_budget = right_start.saturating_sub(2 * usize::from(!right.is_empty()));
    let clipped_left = clip_status_line_tail(text, left_budget);

    let mut col = 0;
    for grapheme in clipped_left.graphemes(true) {
        col = set_status_cell(&mut row, col, grapheme, palette.status_line_fg());
    }
    row.status_padding = col.min(right_start)..right_start;

    if !right.is_empty() {
        let mut col = right_start;
        let warning_fg = Srgb::new(224, 116, 116);
        let dim_fg = blend_colors(palette.status_line_fg(), palette.status_line_bg(), 0.45);
        let mut in_badge = false;
        for grapheme in right.graphemes(true) {
            if grapheme == "[" {
                in_badge = true;
            }
            let fg = if in_badge { warning_fg } else { dim_fg };
            col = set_status_cell(&mut row, col, grapheme, fg);
            if grapheme == "]" {
                in_badge = false;
            }
        }
    }

    row
}

fn set_status_cell(
    row: &mut RowSnapshot,
    idx: usize,
    grapheme: &str,
    fg: Srgb<u8>,
) -> usize {
    let width = status_grapheme_width(grapheme);
    let end = idx + width;
    if end > row.cells.len() {
        return row.cells.len();
    }
    row.cells[idx] = grapheme.into();
    row.cells[idx + 1..end].fill(crate::screen::row::continuation_cell());
    row.fg[idx..end].fill(fg);
    end
}

fn format_udk_indicator(udks: &UdkIndicator) -> String {
    if !udks.enabled {
        return String::new();
    }
    if udks.keys.is_empty() {
        return "UDK enabled".to_string();
    }
    let mut out = if udks.locked {
        "UDK locked".to_string()
    } else {
        "UDK".to_string()
    };
    for key in udks
        .keys
        .iter()
        .copied()
        .filter_map(vte_mode41::udk_selector_label)
    {
        out.push(' ');
        out.push('[');
        out.push_str(key);
        out.push(']');
    }
    out
}

fn status_grapheme_width(grapheme: &str) -> usize {
    grapheme.width().clamp(1, 2)
}

fn status_text_width(text: &str) -> usize {
    text.graphemes(true).map(status_grapheme_width).sum()
}

fn clip_status_line_tail(
    text: &str,
    cols: usize,
) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;

    if status_text_width(text) <= cols {
        return Cow::Borrowed(text);
    }
    let marker = &"... "[..cols.min(4)];
    let mut remaining = cols - marker.len();
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let width = status_grapheme_width(grapheme);
        if width > remaining {
            break;
        }
        remaining -= width;
        start = index;
    }
    Cow::Owned(format!("{marker}{}", &text[start..]))
}

#[cfg(test)]
mod tests {
    use config41::StatusLineMode;
    use utils41::Instant;

    use super::*;
    use crate::FeaturePermissions;
    use crate::TerminalLimits;
    use crate::TerminalProcessor;
    use crate::test_support::TestTerm;
    use crate::view::SearchAction;

    #[test]
    fn snapshots_share_unchanged_directories_and_preserve_exact_spelling() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.pane.metadata.current_directory = Some(std::path::Path::new("project").into());
        let first = snapshot_terminal(&mut term.inner)
            .current_directory
            .unwrap();
        let second = snapshot_terminal(&mut term.inner)
            .current_directory
            .unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        term.pane.metadata.current_directory = Some(std::path::Path::new("project/").into());
        let changed = snapshot_terminal(&mut term.inner)
            .current_directory
            .unwrap();
        assert_eq!(changed.as_os_str(), "project/");
        term.pane.metadata.current_directory = None;
        assert!(
            snapshot_terminal(&mut term.inner)
                .current_directory
                .is_none()
        );
    }

    #[test]
    fn synchronized_update_hides_partial_output_across_slower_pty_reads() {
        use std::time::Duration;

        let mut term = crate::test_support::TestTerm::new_80x24();
        term.process(b"old\r\x1b[?2026hN");
        term.pane.modes.synchronized_update_since =
            Some(Instant::now() - Duration::from_millis(50));

        let pending = snapshot_terminal(&mut term.inner);
        assert!(pending.synchronized_update_active);
        let committed = pending.synchronized_scene.unwrap();
        assert_eq!(&committed.snapshot.rows[0].cells[..3], ["o", "l", "d"]);

        term.process(b"EW\x1b[?2026l");
        let completed = snapshot_terminal(&mut term.inner);
        assert!(!completed.synchronized_update_active);
        assert!(completed.synchronized_scene.is_none());
        assert_eq!(&completed.rows[0].cells[..3], ["N", "E", "W"]);
    }

    #[test]
    fn a_late_synchronized_update_end_leaves_the_watchdog_frame_visible() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[?2026hA");
        let expired = Instant::now() - crate::SYNCHRONIZED_UPDATE_TIMEOUT;
        term.pane.modes.synchronized_update_since = Some(expired);

        let recovered = snapshot_terminal(&mut term.inner);
        assert!(!recovered.synchronized_update_active);
        assert!(recovered.synchronized_scene.is_none());
        assert!(term.pane.modes.synchronized_update_since.is_none());
        assert_eq!(&recovered.rows[0].cells[..2], ["A", " "]);

        term.process(b"B\x1b[?2026l\x1b[?2026l");
        let ended = snapshot_terminal(&mut term.inner);
        assert!(!ended.synchronized_update_active);
        assert_eq!(&ended.rows[0].cells[..2], ["A", "B"]);
        assert!(term.pane.modes.synchronized_update_since.is_none());
    }

    #[test]
    fn synchronized_update_can_begin_again_after_watchdog_expiry() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[?2026hA");
        let expired = Instant::now() - crate::SYNCHRONIZED_UPDATE_TIMEOUT;
        term.pane.modes.synchronized_update_since = Some(expired);

        term.process(b"B\x1b[?2026hC");
        let pending = snapshot_terminal(&mut term.inner);
        assert!(pending.synchronized_update_active);
        assert!(term.pane.modes.synchronized_update_since.unwrap() > expired);
        let committed = pending.synchronized_scene.unwrap();
        assert_eq!(&committed.snapshot.rows[0].cells[..3], ["A", "B", " "]);
    }

    #[test]
    fn a_second_synchronized_update_keeps_the_latest_completed_frame() {
        for next in *b"hr" {
            let mut terminal = crate::test_support::TestTerm::new_80x24().inner;
            let mut processor = TerminalProcessor::new();
            let mut bytes = b"\x1b[?25l\x1b[?2026h\x1b[?2026sA\x1b[?2026l\x1b[?2026".to_vec();
            bytes.extend([next, b'B']);
            processor.process_bytes(&mut terminal, &bytes);
            let incoming = snapshot_terminal(&mut terminal);
            assert!(incoming.synchronized_update_active);
            let scene = incoming.synchronized_scene.unwrap();
            assert_eq!(scene.snapshot.rows[0].cells[0], "A");
            assert_eq!(scene.snapshot.rows[0].cells[1], " ");
            assert_eq!(incoming.rows[0].cells[1], "B");
            assert_eq!(scene.snapshot.cursor, None);
            assert_eq!(scene.snapshot.input_caret, Some((0, 1)));
            assert_eq!(incoming.input_caret, Some((0, 2)));
        }
    }
    use crate::selection::SelectionMode;
    use crate::selection::extend_rendered_selection;
    use crate::selection::extend_selection;
    use crate::selection::start_rendered_selection;
    use crate::selection::start_selection;

    fn row_text(row: &RowSnapshot) -> String {
        row.cells.concat()
    }

    #[test]
    fn indicator_labels_every_programmable_function_key() {
        let mut term = TestTerm::new(132, 24, 100, 16, 8);
        term.pane.protocol.feature_permissions.udks = config41::ProgramAllowlist::AllowAll;
        term.process(b"\x1b[1$~");
        let definitions = (16..=35)
            .map(|selector| format!("{selector}/41"))
            .collect::<Vec<_>>()
            .join(";");
        term.process(format!("\x1bP0;1|{definitions}\x1b\\").as_bytes());

        assert_eq!(
            term.programmed_udk_selectors(),
            [17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34]
        );
        let snapshot = snapshot_terminal(&mut term.inner);
        assert!(snapshot.status_line_row.is_some());
        let indicator = snapshot.rows.last().expect("status row");
        assert!(row_text(indicator).ends_with(concat!(
            "UDK [F6] [F7] [F8] [F9] [F10] [F11] [F12] [F13]",
            " [F14] [F15] [F16] [F17] [F18] [F19] [F20]"
        )));
    }

    #[test]
    fn status_line_indicator_right_aligns_programmed_udks() {
        let palette = ColorPalette::default();
        let row = status_line_indicator_row(
            "cwd",
            &UdkIndicator {
                enabled: true,
                locked: false,
                keys: vec![17, 24],
            },
            36,
            &palette,
            0,
            0,
        );

        assert_eq!(row_text(&row), "cwd                   UDK [F6] [F12]");
        assert_eq!(row.status_padding, 3..22);
        let badge_start = row_text(&row).find("[F6]").expect("badge");
        assert_eq!(row.fg[badge_start], Srgb::new(224, 116, 116));
        assert_eq!(row.fg[badge_start + 1], Srgb::new(224, 116, 116));
    }

    #[test]
    fn status_line_indicator_shows_enabled_udks_without_programmed_keys() {
        let palette = ColorPalette::default();
        let row = status_line_indicator_row(
            "",
            &UdkIndicator {
                enabled: true,
                locked: false,
                keys: vec![],
            },
            16,
            &palette,
            0,
            0,
        );

        assert_eq!(row_text(&row), "     UDK enabled");
    }

    #[test]
    fn status_line_indicator_clips_left_text_with_ascii_dots() {
        let row = status_line_indicator_row(
            "/home/user/project",
            &UdkIndicator {
                enabled: true,
                locked: false,
                keys: vec![17],
            },
            15,
            &ColorPalette::default(),
            0,
            0,
        );

        assert_eq!(&row.cells[..7], &[".", ".", ".", " ", "t", " ", " "]);
        assert_eq!(row.cells[7..].concat(), "UDK [F6]");
    }

    #[test]
    fn status_line_indicator_reserves_cells_for_wide_graphemes() {
        let row = status_line_indicator_row(
            "\u{754c}A",
            &UdkIndicator {
                enabled: false,
                locked: false,
                keys: vec![],
            },
            10,
            &ColorPalette::default(),
            0,
            0,
        );
        assert_eq!(&row.cells[..3], &["\u{754c}", "", "A"]);
    }

    #[test]
    fn changing_cell_pixels_invalidates_placements_even_with_the_same_grid() {
        let mut term = crate::test_support::TestTerm::new(8, 3, 0, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let before = snapshot_terminal(&mut term.inner);
        assert_eq!(before.visuals.images.len(), 1);
        let size = (term.inner.cell_width(), term.inner.cell_height());
        term.inner.set_cell_dimensions(size.0, size.1);
        assert!(!before.visuals.resized());
        term.inner.set_cell_dimensions(size.0 + 1, size.1);
        let after = snapshot_terminal(&mut term.inner);
        assert_eq!(before.viewport_cols, after.viewport_cols);
        assert!(before.visuals.resized());
        assert!(!after.visuals.resized());
    }

    #[test]
    fn an_alternate_screen_scroll_invalidates_live_geometry_before_publication() {
        let mut term = TestTerm::new(8, 3, 0, 16, 8);
        term.process(b"\x1b[?1049h\x1bPq#1;2;100;0;0@\x1b\\");
        let (_, mut output) = terminal_snapshot_buffer(&mut term.inner);
        let published = output.read().clone();
        assert!(term.inner.matches_render_snapshot(&published));
        term.process(b"\x1b[3;1H\n");
        assert_eq!(term.pane.viewport.rows, published.viewport_rows);
        assert_eq!(term.viewport_offset(), published.viewport_offset);
        assert!(!term.inner.matches_render_snapshot(&published));
    }

    fn terminal() -> Terminal {
        Terminal::new(
            5,
            3,
            10,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        )
    }

    #[test]
    fn first_snapshot_contains_every_visible_row() {
        let mut terminal = terminal();

        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snap.reset_generation, 1);
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(
            snap.rows
                .iter()
                .map(|row| row.screen_row)
                .collect::<Vec<_>>(),
            vec![0]
        );
    }

    #[test]
    fn painted_blank_rows_survive_height_resize() {
        let mut term = TestTerm::new(5, 4, 10, 16, 8);
        term.process(b"\x1b[3;1H\x1b[41m   \x1b[0m\x1b[H");
        let check = |term: &mut Terminal| {
            let snap = snapshot_terminal(term);
            assert_eq!(snap.rows.last().unwrap().screen_row, 2);
            let row = &snap.rows[2];
            assert_eq!(&row.bg_source[..3], &[crate::ColorSource::Indexed(1); 3]);
            assert_ne!(row.bg[0], row.bg[3]);
        };
        check(&mut term.inner);
        term.resize(5, 5);
        check(&mut term.inner);
    }

    #[test]
    fn narrowing_after_background_erase_keeps_text_cursor_and_paint() {
        for alternate in [false, true] {
            let mut term = TestTerm::new(8, 4, 100, 16, 8);
            if alternate {
                term.process(b"\x1b[?1049h");
            }
            term.process(b"\x1b[44m\x1b[2J\x1b[Hhello");
            term.resize(7, 4);

            let snap = snapshot_terminal(&mut term.inner);
            assert_eq!(snap.cursor, Some((0, 5)), "alternate: {alternate}");
            assert_eq!(snap.rows.len(), 4);
            assert_eq!(snapshot_row_text(&snap.rows[0]), "hello  ");
            for (row, rendered) in snap.rows.iter().enumerate() {
                assert_eq!(rendered.screen_row, row as u32);
                assert_eq!(rendered.bg_source, [crate::ColorSource::Indexed(4); 7]);
                assert_eq!(rendered.bg, [term.pane.colors.palette.ansi[4]; 7]);
                if row != 0 {
                    assert_eq!(snapshot_row_text(rendered), "       ");
                }
            }
            assert_eq!(term.pane.active.grid.rows.len(), 4);
            assert!(term.pane.active.grid.rows.iter().all(|row| !row.wrapped));
        }
    }

    #[test]
    fn narrowing_reflows_printed_spaces_but_not_erase_padding() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"hello\x1b[41m  \x1b[44m\x1b[K");
        term.resize(6, 4);

        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(snap.cursor, Some((1, 1)));
        assert_eq!(snap.rows.len(), 2);
        assert_eq!(snapshot_row_text(&snap.rows[0]), "hello ");
        assert_eq!(snap.rows[0].bg_source[5], crate::ColorSource::Indexed(1));
        assert_eq!(snap.rows[1].bg_source[0], crate::ColorSource::Indexed(1));
        assert_eq!(snap.rows[1].bg_source[1], crate::ColorSource::Indexed(4));

        term.resize(7, 4);
        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(snap.cursor, Some((0, 6)));
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(snapshot_row_text(&snap.rows[0]), "hello  ");
        assert_eq!(
            snap.rows[0].bg_source[5..],
            [crate::ColorSource::Indexed(1); 2]
        );
    }

    #[test]
    fn pending_wrap_draws_cursor_in_the_last_column() {
        let mut term = TestTerm::new(5, 3, 10, 16, 8);
        term.process(b"12345");
        assert_eq!(snapshot_terminal(&mut term.inner).cursor, Some((0, 4)));
        term.process(b"X");
        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(snap.cursor, Some((1, 1)));
        assert_eq!(snap.rows[1].cells[0], "X");
    }

    #[test]
    fn hidden_cursor_keeps_the_live_caret_but_not_in_scrollback() {
        let mut term = TestTerm::new(5, 3, 10, 16, 8);
        term.process(b"a\r\nb\r\nc\r\n12345\x1b[?25l");
        let hidden = snapshot_terminal(&mut term.inner);
        assert_eq!(hidden.cursor, None);
        assert_eq!(hidden.input_caret, Some((2, 4)));

        term.inner.set_viewport_offset(1);
        let scrolled = snapshot_terminal(&mut term.inner);
        assert_eq!(scrolled.viewport_offset, 1);
        assert_eq!(scrolled.cursor, None);
        assert_eq!(scrolled.input_caret, None);

        term.inner.set_viewport_offset(0);
        term.process(b"\x1b[?25h");
        let shown = snapshot_terminal(&mut term.inner);
        assert_eq!(shown.cursor, hidden.input_caret);
        assert_eq!(shown.input_caret, hidden.input_caret);
    }

    #[test]
    fn hidden_status_cursor_keeps_the_status_input_caret() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[2$~\x1b[1$}abc\x1b[?25l");
        let hidden = snapshot_terminal(&mut term.inner);
        assert_eq!(hidden.status_line_row, Some(3));
        assert_eq!(hidden.cursor, None);
        assert_eq!(hidden.input_caret, Some((3, 3)));

        term.process(b"\x1b[?25h");
        let shown = snapshot_terminal(&mut term.inner);
        assert_eq!(shown.cursor, hidden.input_caret);
        assert_eq!(shown.input_caret, hidden.input_caret);
    }

    #[test]
    fn sequential_highlights_match_point_queries_across_wraps_and_gaps() {
        let mut term = crate::test_support::TestTerm::new(5, 4, 10, 16, 8);
        term.process(b"ababab-ab\r\nabab");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("ab"));
        term.inner.refresh_search_for_test(None);
        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(
            snap.search.unwrap().results,
            crate::SearchResults::Matches {
                active_idx: 0,
                count: 6,
                truncated: false,
            }
        );
        for row in &snap.rows {
            for (col, &matched) in row.matched.iter().enumerate() {
                assert_eq!(
                    matched,
                    is_document_cell_match(
                        &term.view.search,
                        u64::from(row.screen_row),
                        col as u32
                    )
                );
            }
        }
    }

    #[test]
    fn searching_a_wide_glyph_highlights_its_continuation() {
        let mut term = TestTerm::new(5, 3, 10, 16, 8);
        term.process("\x1b[?1049h\u{754c}X".as_bytes());
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("\u{754c}"));
        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(&snap.rows[0].matched[..3], &[true, true, false]);
        assert_eq!(snap.rows[0].active_match, snap.rows[0].matched);
        term.update_search(SearchAction::Close);
        let closed = snapshot_terminal(&mut term.inner);
        assert_eq!(closed.rows[0].selected, snap.rows[0].matched);
        assert!(closed.rows[0].matched.is_empty());
        assert!(closed.rows[0].active_match.is_empty());
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("\u{754c}")
        );
    }

    #[test]
    fn search_follows_the_active_alternate_screen_page() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[?1049h\x1b[1 P\x1b[48t\x1b[1;1Halpha\x1b[2 P\x1b[1;1Hbeta");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("beta"));
        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(&snap.rows[0].matched[..5], &[true, true, true, true, false]);
        assert_eq!(
            snap.search.unwrap().results,
            crate::SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        term.process(b"\x1b[1 P");
        let snap = snapshot_terminal(&mut term.inner);
        assert_eq!(snap.search.unwrap().results, crate::SearchResults::NoMatch);
    }

    #[test]
    fn an_authenticated_right_prompt_does_not_count_as_shell_input() {
        for (prefilled, empty) in [("", true), ("draft", false)] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            term.process(
                format!(
                    "\x1b]133;A\x07p> \
                     \x1b]133;B;term41=local\x07{prefilled}\x1b[1;71H\x1b]133;R;start;\
                     term41=local\x07clock\x1b]133;R;end;term41=local\x07\x1b[1;4H"
                )
                .as_bytes(),
            );
            assert!(term.trusted_shell_prompt());
            assert_eq!(crate::view::shell_prompt_is_empty(&term.inner), empty);
        }
    }

    #[test]
    fn switching_screens_resets_cached_rows_even_with_identical_geometry() {
        let mut term = crate::test_support::TestTerm::new(5, 2, 10, 16, 8);
        term.process(b"main\r\nend");
        let main = snapshot_terminal(&mut term.inner);
        assert_eq!(main.rows.len(), 2);

        let mut previous_reset = main.reset_generation;
        for (bytes, expected) in [
            (b"\x1b[?1049h\x1b[Halt".as_slice(), "alt  "),
            (b"\x1b[?1049l", "main "),
        ] {
            term.process(bytes);
            let switched = snapshot_terminal(&mut term.inner);
            assert!(switched.reset_generation > previous_reset);
            assert_eq!(snapshot_row_text(&switched.rows[0]), expected);
            previous_reset = switched.reset_generation;

            let unchanged = snapshot_terminal(&mut term.inner);
            assert_eq!(unchanged.reset_generation, switched.reset_generation);
            assert!(Arc::ptr_eq(&switched.rows[0], &unchanged.rows[0]));
        }
    }

    #[test]
    fn gutter_status_requires_a_verified_prompt_and_completion() {
        for (start, finish, expected) in [
            ("133;B", "133;D;0", None),
            ("133;B", "133;D;1;term41=local", None),
            ("133;B;term41=local", "633;D;1;term41=local", None),
            ("133;B;term41=local", "133;D;0;term41=wrong", None),
            ("133;B;term41=local", "133;D;1", None),
            ("133;B;term41=local", "133;D;0;term41=local", Some(0)),
            ("133;B;term41=local", "133;D;7;term41=local", Some(7)),
        ] {
            let mut term = crate::test_support::TestTerm::new(20, 8, 100, 16, 8);
            term.set_shell_prompt_token(Some("local"));
            term.process(
                format!(
                    "\x1b]133;A\x07$ \x1b]{start}\x07echo hello\r\n\x1b]133;C;term41=local\x07"
                )
                .as_bytes(),
            );
            let status = |term: &mut crate::test_support::TestTerm| {
                let snap = snapshot_terminal(&mut term.inner);
                snap.rows
                    .iter()
                    .find(|row| row.prompt_start)
                    .unwrap()
                    .exit_status
            };
            assert_eq!(status(&mut term), None);
            term.process(format!("\x1b]{finish}\x07").as_bytes());
            assert_eq!(status(&mut term), expected, "{start} {finish}");
            term.process(b"\x1b]133;D;99\x07\x1b]133;A\x07$ next");
            term.resize(8, 8);
            assert_eq!(status(&mut term), expected, "{start} {finish} after resize");
        }
    }

    #[test]
    fn snapshots_share_only_unchanged_rows_on_both_screens() {
        for prefix in [b"".as_slice(), b"\x1b[?1049h"] {
            let mut term = crate::test_support::TestTerm::new(5, 3, 10, 16, 8);
            term.process(prefix);
            term.process(b"one\r\ntwo");
            let before = snapshot_terminal(&mut term.inner);
            term.process(b"!");
            let edited = snapshot_terminal(&mut term.inner);
            assert!(Arc::ptr_eq(&before.rows[0], &edited.rows[0]));
            assert!(!Arc::ptr_eq(&before.rows[1], &edited.rows[1]));
            assert_eq!(snapshot_row_text(&before.rows[1]), "two  ");
            assert_eq!(snapshot_row_text(&edited.rows[1]), "two! ");

            term.update_search(crate::view::SearchAction::Open);
            term.update_search(crate::view::SearchAction::Append("one"));
            let searched = snapshot_terminal(&mut term.inner);
            assert_eq!(searched.rows[0].matched, [true, true, true, false, false]);
            assert!(edited.rows[0].matched.is_empty());
        }
    }

    #[test]
    fn unchanged_snapshot_keeps_row_generations() {
        let mut terminal = terminal();
        let first = snapshot_terminal(&mut terminal);

        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snap.reset_generation, first.reset_generation);
        assert_eq!(snap.rows.len(), first.rows.len());
        assert_eq!(
            snap.rows
                .iter()
                .map(|row| row.generation)
                .collect::<Vec<_>>(),
            first
                .rows
                .iter()
                .map(|row| row.generation)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn status_line_sgr_keeps_snapshot_generations() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.process(b"main\x1b[2$~\x1b[1$}status");
        let before = snapshot_terminal(&mut term.inner);
        term.process(b"\x1b[31m");
        let after = snapshot_terminal(&mut term.inner);
        assert!(Arc::ptr_eq(
            before.rows.last().unwrap(),
            after.rows.last().unwrap()
        ));
        assert_eq!(before.generation, after.generation);
        assert_eq!(before.rows.len(), after.rows.len());
        for (before, after) in before.rows.iter().zip(&after.rows) {
            assert_eq!(
                (before.screen_row, before.generation),
                (after.screen_row, after.generation)
            );
        }
        term.process(b"!");
        assert_eq!(
            crate::view::status_line_row(term.active()).unwrap().meta[6].fg_index(),
            crate::ColorSource::Indexed(1)
        );
    }

    #[test]
    fn indicator_reuses_its_row_until_its_text_or_colors_change() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[1$~\x1b]7;file:///before\x07");
        let before = snapshot_terminal(&mut term.inner);
        term.process(b"main screen text");
        let unchanged = snapshot_terminal(&mut term.inner);
        assert!(Arc::ptr_eq(
            before.rows.last().unwrap(),
            unchanged.rows.last().unwrap()
        ));
        assert!(Arc::ptr_eq(&before.palette, &unchanged.palette));
        assert!(Arc::ptr_eq(&before.dec_color, &unchanged.dec_color));
        assert!(Arc::ptr_eq(
            &before.runtime_colors,
            &unchanged.runtime_colors
        ));

        term.process(b"\x1b]7;file:///after\x07\x1b]11;#123456\x07");
        let after = snapshot_terminal(&mut term.inner);
        assert!(!Arc::ptr_eq(
            unchanged.rows.last().unwrap(),
            after.rows.last().unwrap()
        ));
        assert!(snapshot_row_text(after.rows.last().unwrap()).contains("after"));
        assert_ne!(before.palette.bg, after.palette.bg);
        assert_eq!(after.palette.bg, Srgb::new(0x12, 0x34, 0x56));
    }

    #[test]
    fn pinned_prompt_is_shared_during_output_on_other_rows() {
        let mut term = crate::test_support::TestTerm::new(16, 3, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ command\r\none\r\ntwo\r\nthree\r\nfour");
        let before = snapshot_terminal(&mut term.inner);
        let prompt = before
            .visuals
            .sticky_prompt
            .as_ref()
            .expect("pinned prompt");
        term.process(b"!");
        let after = snapshot_terminal(&mut term.inner);
        assert!(Arc::ptr_eq(
            prompt,
            after.visuals.sticky_prompt.as_ref().unwrap()
        ));
    }

    #[test]
    fn full_invalidation_defers_row_work_until_the_next_snapshot() {
        let mut term = crate::test_support::TestTerm::new(8, 3, 10, 16, 8);
        term.process(b"one\r\ntwo\r\nthree");
        let first = snapshot_terminal(&mut term.inner);
        for _ in 0..32 {
            term.inner.invalidate_snapshot_rows();
            assert!(!term.inner.matches_render_snapshot(&first));
        }
        term.process(b"!");
        assert!(term.inner.view.snapshot.row_generations.is_empty());
        let updated = snapshot_terminal(&mut term.inner);
        assert_eq!(updated.reset_generation, first.reset_generation);
        assert_eq!(snapshot_row_text(&updated.rows[2]), "three!  ");
        for (old, new) in first.rows.iter().zip(&updated.rows) {
            assert_ne!(old.generation, new.generation);
        }
        term.process(b"\x1b[31mX\x1b[0m");
        let edited = snapshot_terminal(&mut term.inner);
        assert!(Arc::ptr_eq(&updated.rows[0], &edited.rows[0]));
        assert!(Arc::ptr_eq(&updated.rows[1], &edited.rows[1]));
        assert_eq!(edited.rows[2].fg_source[6], crate::ColorSource::Indexed(1));
    }

    #[test]
    fn text_write_bumps_only_dirty_cursor_row_generation() {
        let mut terminal = terminal();
        let first = snapshot_terminal(&mut terminal);

        TerminalProcessor::new().process_bytes(&mut terminal, b"A");
        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snap.reset_generation, first.reset_generation);
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(snap.rows[0].screen_row, 0);
        assert_eq!(snap.rows[0].cells[0].as_str(), "A");
        assert_ne!(snap.rows[0].generation, first.rows[0].generation);
        for row in 1..snap.rows.len() {
            assert_eq!(snap.rows[row].generation, first.rows[row].generation);
        }
    }

    #[test]
    fn expired_rendered_selections_do_not_copy_row_separators() {
        use crate::selection::SelectionMode;
        use crate::selection::extend_document_selection;
        use crate::selection::selection_text;
        use crate::selection::start_document_selection;

        let mut term = TestTerm::new(5, 2, 2, 16, 8);
        term.process(b"alpha\r\nbeta");
        let selection = start_document_selection(&term.pane.active, 0, 0, SelectionMode::Char)
            .and_then(|selection| extend_document_selection(&selection, &term.pane.active, 1, 3))
            .unwrap();
        assert_eq!(
            selection_text(Some(&selection), &term.pane.active).as_deref(),
            Some("alpha\nbeta")
        );
        term.set_selection(Some(selection));
        term.process(b"\r\n1\r\n2\r\n3");
        assert!(term.view.selection.is_none());
        term.process(b"\r\n4\x1b]133;A\x07");
        assert_eq!(
            selection_text(term.view.selection.as_ref(), &term.pane.active),
            None
        );
    }

    #[test]
    fn widening_preserves_a_wrapped_last_content_row() {
        let mut term = crate::test_support::TestTerm::new(5, 2, 2, 16, 8);
        term.process(b"alpha!");
        term.process(b"\x1b[2K\x1b[H");
        assert!(term.pane.active.grid.rows[0].wrapped);
        term.resize(10, 2);

        let snapshot = snapshot_terminal(&mut term.inner);
        assert_eq!(snapshot.rows[0].cells[0].as_str(), "a");
        assert_eq!(snapshot.rows[0].cells[4].as_str(), "a");
        term.process(b"Z");
        assert_eq!(
            snapshot_terminal(&mut term.inner).rows[0].cells[0].as_str(),
            "Z"
        );
    }

    #[test]
    fn applying_unchanged_cursor_defaults_preserves_application_style() {
        let mut term = TestTerm::new_80x24();
        let config = config41::Config::default();
        term.apply_settings(crate::settings::RuntimeSettings::from(&config));
        term.process(b"\x1b[6 q");
        let beam = crate::CursorStyle {
            shape: config41::CursorShape::Beam,
            blink: false,
        };
        assert_eq!(snapshot_terminal(&mut term.inner).cursor_style, beam);
        term.apply_settings(crate::settings::RuntimeSettings::from(&config));
        assert_eq!(snapshot_terminal(&mut term.inner).cursor_style, beam);
        term.process(b"\x1b[0 q");
        assert_eq!(
            snapshot_terminal(&mut term.inner).cursor_style,
            config.cursor_style
        );
    }

    #[test]
    fn dec_page_navigation_preserves_tall_pages_and_publishes_the_active_page() {
        for alternate in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.allow_host_resize();
            if alternate {
                term.process(b"\x1b[?1049h");
            }
            term.process(b"\x1b[1 P\x1b[48t\x1b[1;1HA\x1b[2 P\x1b[1;1HB");
            for (command, text) in [
                (b"\x1b[2 P", "B"),
                (b"\x1b[1 R", "A"),
                (b"\x1b[1 Q", "B"),
                (b"\x1b[1 P", "A"),
            ] {
                term.process(command);
                assert_eq!(term.pane.viewport.rows, 24);
                assert_eq!(crate::screen::page_rows(&term.pane.active), Some(48));
                assert_eq!(term.row_text(0).trim_end(), text);
                let snap = snapshot_terminal(&mut term.inner);
                assert_eq!(snapshot_row_text(&snap.rows[0]).trim_end(), text);
                assert_eq!(snap.cursor, Some((0, 1)));
                let selected = crate::selection::start_rendered_selection(
                    &term.pane.active,
                    &term.pane.viewport,
                    term.viewport_offset(),
                    0,
                    0,
                    crate::selection::SelectionMode::Exact,
                )
                .unwrap();
                assert_eq!(
                    crate::selection::selection_text(Some(&selected), &term.pane.active).as_deref(),
                    Some(text)
                );
            }
        }
    }

    #[test]
    fn primary_page_search_only_selects_matches_on_the_displayed_page() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1 P\x1b[1;1Hneedle first\x1b[2 P\x1b[1;1Hneedle second");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("needle"));
        assert_eq!(term.view.search.matches().len(), 1);
        let second = term.view.search.matches()[0].row;
        assert!(snapshot_terminal(&mut term.inner).rows[0].matched[0]);
        assert!(crate::selection::is_cell_match(
            &term.view.search,
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            0,
        ));
        assert!(crate::selection::is_cell_active_match(
            &term.view.search,
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            5,
        ));
        term.process(b"\x1b[1 P");
        let snapshot = snapshot_terminal(&mut term.inner);
        assert!(snapshot.rows[0].matched[0]);
        assert_eq!(term.view.search.matches().len(), 1);
        assert_ne!(term.view.search.matches()[0].row, second);
    }

    #[test]
    fn wrapping_through_a_tall_dec_page_is_independent_of_pty_read_boundaries() {
        let input: Vec<_> = (b'A'..=b'E')
            .flat_map(|byte| std::iter::repeat_n(byte, 80))
            .collect();
        for chunk_size in [1, 80, input.len()] {
            let mut term = TestTerm::new_80x24();
            term.allow_host_resize();
            term.process(b"\x1b[1 P\x1b[48t\x1b[24;1H");
            for chunk in input.chunks(chunk_size) {
                term.process(chunk);
            }
            let snap = snapshot_terminal(&mut term.inner);
            for (row, byte) in snap.rows[19..24].iter().zip(b'A'..=b'E') {
                assert_eq!(
                    snapshot_row_text(row),
                    char::from(byte).to_string().repeat(80)
                );
            }
        }
    }

    #[test]
    fn widening_a_wrapped_line_preserves_the_following_headings_width() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        term.process(b"abcdef\r\n\x1b#6HD");
        term.resize(8, 3);
        let snap = snapshot_terminal(&mut term.inner);
        let heading = snap
            .rows
            .iter()
            .find(|row| row.cells.concat().starts_with("HD"))
            .unwrap();
        assert_eq!(heading.line_attr, crate::LineAttr::DoubleWidth);
        assert!(
            snap.rows
                .iter()
                .any(|row| row.cells.concat().starts_with("abcdef"))
        );
    }

    #[test]
    fn widening_keeps_the_output_boundary_in_wrapped_command_padding() {
        let mut term = TestTerm::new(4, 5, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abc\x1b[2C\x1b]133;C\x07\nX\x1b]133;D;0\x07");
        term.process(b"\r\n\x1b]133;A\x07$ ");
        assert_eq!(term.pane.active.archive.blocks().len(), 1);

        for width in [4, 10] {
            term.resize(width, 5);
            let document = crate::prompt::command_block_document(
                &term.pane.active,
                &term.pane.metadata.command_metas,
            );
            assert_eq!(
                document.blocks[0]
                    .command
                    .as_ref()
                    .map(|command| command.text.as_str()),
                Some("abc"),
                "width {width}",
            );
        }
    }

    #[test]
    fn widening_keeps_painted_spaces_at_the_end_of_a_wrapped_line() {
        use font41::attrs::CellAttrs;

        let mut term = TestTerm::new(6, 3, 10, 16, 8);
        term.process(b"abcdefg\x1b[4;41m   \x1b[0m");
        term.resize(12, 3);
        let snap = snapshot_terminal(&mut term.inner);
        let row = snap.rows.iter().find(|row| row.cells[0] == "a").unwrap();
        for col in 7..10 {
            assert_eq!(row.cells[col], " ");
            assert!(row.attrs[col].contains(CellAttrs::SINGLE_UNDERLINE));
            assert_eq!(row.bg[col], term.pane.colors.palette.ansi[1]);
        }
        assert!(row.attrs[10..].iter().all(|attrs| attrs.is_empty()));
    }

    #[test]
    fn widening_keeps_the_background_of_an_erased_blank_row() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"123456789\r\n\x1b[44m\x1b[2K\x1b[0m\r\nend");
        term.resize(12, 4);
        let snap = snapshot_terminal(&mut term.inner);
        let end = snap
            .rows
            .iter()
            .position(|row| snapshot_row_text(row).trim_end() == "end")
            .unwrap();
        assert_eq!(
            snapshot_row_text(&snap.rows[end - 2]).trim_end(),
            "123456789"
        );
        let row = &snap.rows[end - 1];
        assert!(snapshot_row_text(row).trim_end().is_empty());
        assert_eq!(row.bg[..8], [term.pane.colors.palette.ansi[4]; 8]);
    }

    #[test]
    fn relative_cursor_motion_cannot_cross_the_margin_it_moves_toward() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[4;9r");
        for (motion, row) in [
            (b"\x1b[6;1H\x1b[20A".as_slice(), 3),
            (b"\x1b[6;1H\x1b[20B", 8),
            (b"\x1b[2;1H\x1b[20A", 0),
            (b"\x1b[2;1H\x1b[20B", 8),
            (b"\x1b[20;1H\x1b[20A", 3),
            (b"\x1b[20;1H\x1b[20B", 23),
            (b"\x1b[2;1H", 1),
            (b"\x1b[20;1H", 19),
        ] {
            term.process(motion);
            assert_eq!(term.cursor_row(), row);
        }
    }

    #[test]
    fn wrapping_above_a_footer_is_independent_of_pty_read_boundaries() {
        for (limit, expected_history) in [(1, vec!["BBBB"]), (4, vec!["AAAA", "BBBB"])] {
            for chunk_size in 1..=16 {
                let mut term = TestTerm::new(4, 3, limit, 16, 8);
                term.process(b"\x1b[3;1HFOOT\x1b[1;2r");
                for chunk in b"AAAABBBBCCCCDDDD".chunks(chunk_size) {
                    term.process(chunk);
                }
                let snap = snapshot_terminal(&mut term.inner);
                assert_eq!(
                    snap.rows
                        .iter()
                        .map(|row| snapshot_row_text(row))
                        .collect::<Vec<_>>(),
                    ["CCCC", "DDDD", "FOOT"],
                    "scrollback limit {limit}, chunk size {chunk_size}"
                );
                let grid = &term.inner.pane.active.grid;
                let history = grid.rows.len() - 3;
                assert_eq!(
                    grid.rows
                        .iter()
                        .take(history)
                        .map(|row| row.cells.concat())
                        .collect::<Vec<_>>(),
                    expected_history,
                    "scrollback limit {limit}, chunk size {chunk_size}"
                );
            }
        }
    }

    #[test]
    fn split_wide_grapheme_updates_scrolled_rows_in_snapshot() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut terminal,
            b"\x1b[?1049h\x1b[?2027h\x1b[2;3r\x1b[2;1HB\x1b[3;1H1234",
        );
        let first = snapshot_terminal(&mut terminal);
        assert_eq!(snapshot_row_text(&first.rows[1]), "B    ");

        for byte in "Ｍ".bytes() {
            processor.process_bytes(&mut terminal, &[byte]);
        }
        let snap = snapshot_terminal(&mut terminal);
        let scrolled = snap.rows.iter().find(|row| row.screen_row == 1).unwrap();
        assert_eq!(snapshot_row_text(scrolled), "1234 ");
    }

    #[test]
    fn sixel_scroll_refreshes_the_snapshot_and_search_above_the_cursor() {
        for margins in [b"".as_slice(), b"\x1b[?69h\x1b[2;5s"] {
            let mut term = TestTerm::new(8, 5, 100, 16, 8);
            term.process(b"HEADER\r\n old\r\n hit\r\n end\r\nFOOTER\x1b[2;4r");
            term.process(margins);
            term.process(b"\x1b[4;2H");
            term.update_search(SearchAction::Open);
            term.update_search(SearchAction::Append("hit"));
            term.refresh_search_for_test(None);
            let before = snapshot_terminal(&mut term.inner);
            assert!(before.rows[2].matched[1]);
            assert!(!before.rows[1].matched[1]);

            term.process(b"\x1bP7q@\x1b\\");

            assert_eq!(term.row_text(1), " hit    ");
            assert_eq!(term.row_text(2), " end    ");
            term.refresh_search_for_test(None);
            let after = snapshot_terminal(&mut term.inner);
            assert_eq!(after.rows.len(), 5);
            for row in &after.rows {
                let live = term.row_text(row.screen_row);
                assert_eq!(snapshot_row_text(row), live);
                let expected_match = live.find("hit").map(|col| col..col + 3);
                for (col, &matched) in row.matched.iter().enumerate() {
                    let expected = expected_match
                        .as_ref()
                        .is_some_and(|span| span.contains(&col));
                    assert_eq!(
                        matched, expected,
                        "snapshot row {}, column {col}",
                        row.screen_row
                    );
                    assert_eq!(
                        crate::selection::is_cell_match(
                            &term.view.search,
                            term.active(),
                            term.viewport(),
                            term.viewport_offset(),
                            row.screen_row,
                            col as u32,
                        ),
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn clear_to_end_of_wrapped_row_preserves_following_rows() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"abcdefghijk");
        let first = snapshot_terminal(&mut terminal);
        assert_eq!(snapshot_row_text(&first.rows[0]), "abcde");
        assert_eq!(snapshot_row_text(&first.rows[1]), "fghij");
        assert_eq!(snapshot_row_text(&first.rows[2]), "k    ");

        processor.process_bytes(&mut terminal, b"\x1b[1;3H\x1b[K");
        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snapshot_row_text(&snap.rows[0]), "ab   ");
        assert_eq!(snapshot_row_text(&snap.rows[1]), "fghij");
        assert_eq!(snapshot_row_text(&snap.rows[2]), "k    ");
    }

    #[test]
    fn cursor_snapshot_keeps_live_row_aligned_after_retained_scrollback() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"one\r\ntwo\r\nthree\r\nfour");
        processor.process_bytes(&mut terminal, b"\x1b[H\x1b[J$ ");
        let snap = snapshot_terminal(&mut terminal);
        let prompt_row = snap
            .rows
            .iter()
            .find(|row| snapshot_row_text(row).starts_with("$ "))
            .expect("prompt row")
            .screen_row;

        assert_eq!(prompt_row, 0);
        assert_eq!(snap.cursor, Some((0, 2)));
        assert_eq!(snap.rows.len(), 3);
        assert_eq!(terminal.scroll_viewport_up(1), 1);
        let scrolled = snapshot_terminal(&mut terminal);
        assert_eq!(snapshot_row_text(&scrolled.rows[0]).trim_end(), "one");
    }

    #[test]
    fn cursor_snapshot_uses_rendered_active_row_after_archived_command_block() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"old\x1b]133;A\x07$ ");
        let snap = snapshot_terminal(&mut terminal);
        let prompt_row = snap
            .rows
            .iter()
            .find(|row| snapshot_row_text(row).starts_with("$ "))
            .expect("prompt row")
            .screen_row;

        assert_eq!(snap.cursor, Some((prompt_row, 2)));
        assert!(prompt_row > terminal.pane.active.cursor.row);
    }

    #[test]
    fn active_block_growth_resets_rows_when_rendered_top_shifts() {
        let mut terminal = Terminal::new(
            20,
            3,
            10,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"old one");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07old two");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07sudo foo");
        let first = snapshot_terminal(&mut terminal);

        assert_eq!(first.rows.len(), 3);
        assert_eq!(snapshot_row_text(&first.rows[2]).trim_end(), "sudo foo");

        processor.process_bytes(&mut terminal, b"\r\n[sudo] password: ");
        let snap = snapshot_terminal(&mut terminal);

        assert!(snap.reset_generation > first.reset_generation);
        assert_eq!(
            snapshot_row_text(&snap.rows[2]).trim_end(),
            "[sudo] password:"
        );
    }

    #[test]
    fn snapshot_rows_are_normalized_to_viewport_width() {
        let mut terminal = terminal();
        terminal.pane.active.grid.rows[0].truncate(4);

        let snap = snapshot_terminal(&mut terminal);
        let row = &snap.rows[0];

        assert_eq!(snap.viewport_cols, 5);
        assert_eq!(row.cells.len(), 5);
        assert_eq!(row.attrs.len(), 5);
        assert_eq!(row.fg.len(), 5);
        assert_eq!(row.bg.len(), 5);
        assert_eq!(row.underline_color.len(), 5);
        assert_eq!(row.has_link.len(), 5);
    }

    #[test]
    fn alt_screen_taller_resize_snapshots_missing_rows_as_blank() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, b"\x1b[?1049hA");

        terminal.resize(5, 5);

        assert!(terminal.on_alt_screen());
        assert!(terminal.pane.active.grid.rows.len() < terminal.pane.viewport.rows as usize);
        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snap.viewport_rows, 5);
        assert_eq!(snap.rows.len(), 5);
        assert_eq!(snapshot_row_text(&snap.rows[0]), "A    ");
        assert_eq!(snapshot_row_text(&snap.rows[4]), "     ");

        for (erase, first_erased_row) in [(b"\x1b[0J", 1), (b"\x1b[2J", 0)] {
            let mut terminal = super::tests::terminal();
            processor.process_bytes(&mut terminal, b"\x1b[?1049hA");
            terminal.resize(5, 5);
            processor.process_bytes(&mut terminal, b"\x1b[2;1H\x1b[41m");
            processor.process_bytes(&mut terminal, erase);
            processor.process_bytes(&mut terminal, b"\x1b[0m");
            let snap = snapshot_terminal(&mut terminal);
            for (index, row) in snap.rows.iter().enumerate() {
                let expected = if index < first_erased_row {
                    crate::ColorSource::Default
                } else {
                    crate::ColorSource::Indexed(1)
                };
                assert!(row.bg_source.iter().all(|color| *color == expected));
            }
        }
    }

    #[test]
    fn combining_at_the_start_of_a_row_only_changes_a_soft_wrapped_predecessor() {
        for (position, expected) in [
            (b"abcde\x1b[2;1H".as_slice(), "d\u{301}"),
            (b"abcd\r\n".as_slice(), "d"),
        ] {
            let mut terminal = terminal();
            let mut processor = TerminalProcessor::new();
            terminal.resize(4, 3);
            processor.process_bytes(&mut terminal, b"\x1b[?1049h");
            processor.process_bytes(&mut terminal, position);
            let before = snapshot_terminal(&mut terminal);
            processor.process_bytes(&mut terminal, "\u{301}".as_bytes());
            let after = snapshot_terminal(&mut terminal);
            assert_eq!(after.rows[0].cells[3].as_str(), expected);
            assert_eq!(
                before.rows[0].generation != after.rows[0].generation,
                expected != "d",
            );
        }
    }

    #[test]
    fn combining_at_the_start_of_a_dec_page_cannot_extend_the_previous_page() {
        let mut term = crate::test_support::TestTerm::new(4, 3, 0, 16, 8);
        term.process(b"\x1b[1 P\x1b[1;2r\x1b[3;1HabcdE");
        let last = term.visible_row(2);
        assert!(last.wrapped);
        assert_eq!(last.cells[3], "d");
        term.process(b"\x1b[2 P\x1b[1;1H");
        term.process("\u{301}".as_bytes());
        term.process(b"\x1b[1 P");
        assert_eq!(term.visible_row(2).cells[3], "d");
    }

    #[test]
    fn scrolling_across_the_last_separator_keeps_active_rows_aligned() {
        let mut term = crate::test_support::TestTerm::new(5, 3, 20, 16, 8);
        term.process(b"one\x1b]133;A\x07two\x1b]133;A\x07a\r\nb\r\nc");
        let live = snapshot_terminal(&mut term.inner);
        assert_eq!(snapshot_row_text(&live.rows[0]), "a    ");
        term.set_viewport_offset(1);
        let mixed = snapshot_terminal(&mut term.inner);
        assert!(mixed.rows[0].block_separator);
        assert_eq!(mixed.rows[1].selection_row, live.rows[0].selection_row);
        assert_eq!(mixed.rows[1].cells, live.rows[0].cells);
    }

    #[test]
    fn bottom_aligned_active_block_selection_uses_active_row() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"old");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07new");
        terminal.view.selection = start_selection(
            &terminal.pane.active,
            &terminal.pane.viewport,
            terminal.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        terminal.view.selection = extend_selection(
            &terminal.view.selection.clone().unwrap(),
            &terminal.pane.active,
            &terminal.pane.viewport,
            terminal.viewport_offset(),
            2,
            0,
        );

        let snap = snapshot_terminal(&mut terminal);
        let active = snap.rows.last().unwrap();

        assert_eq!(snapshot_row_text(active), "new  ");
        assert_eq!(active.screen_row, 2);
        assert_eq!(&active.selected[..3], &[true, true, true]);
    }

    #[test]
    fn bottom_aligned_active_block_input_bumps_rendered_row_generation() {
        let mut terminal = terminal();
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"old");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07new");
        let first = snapshot_terminal(&mut terminal);
        let first_active = first.rows.last().unwrap();

        assert_eq!(snapshot_row_text(first_active), "new  ");
        assert_eq!(first_active.screen_row, 2);

        processor.process_bytes(&mut terminal, b"!");
        let snap = snapshot_terminal(&mut terminal);
        let active = snap.rows.last().unwrap();

        assert_eq!(snap.reset_generation, first.reset_generation);
        assert_eq!(snapshot_row_text(active), "new! ");
        assert_eq!(active.screen_row, 2);
        assert_ne!(active.generation, first_active.generation);
    }

    #[test]
    fn active_block_selection_uses_active_row_after_multiple_blocks() {
        let mut terminal = Terminal::new(
            5,
            5,
            10,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"one");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07two");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07three");
        terminal.view.selection = start_selection(
            &terminal.pane.active,
            &terminal.pane.viewport,
            terminal.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        terminal.view.selection = extend_selection(
            &terminal.view.selection.clone().unwrap(),
            &terminal.pane.active,
            &terminal.pane.viewport,
            terminal.viewport_offset(),
            4,
            0,
        );

        let snap = snapshot_terminal(&mut terminal);
        let active = snap.rows.last().unwrap();

        assert_eq!(snapshot_row_text(active), "three");
        assert_eq!(active.screen_row, 4);
        assert_eq!(&active.selected[..5], &[true, true, true, true, true]);
    }

    #[test]
    fn rendered_block_selection_highlights_completed_blocks() {
        let mut terminal = Terminal::new(
            5,
            5,
            10,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        let mut processor = TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"one");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07two");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07three");
        terminal.view.selection = start_rendered_selection(
            &terminal.pane.active,
            &terminal.pane.viewport,
            terminal.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        terminal.view.selection = extend_rendered_selection(
            &terminal.view.selection.clone().unwrap(),
            &terminal.pane.active,
            &terminal.pane.viewport,
            terminal.viewport_offset(),
            2,
            2,
        );

        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snapshot_row_text(&snap.rows[0]), "one  ");
        assert_eq!(&snap.rows[0].selected[..3], &[true, true, true]);
        assert_eq!(snapshot_row_text(&snap.rows[2]), "two  ");
        assert_eq!(&snap.rows[2].selected[..3], &[true, true, true]);
    }

    #[test]
    fn indicator_status_snapshots_status_row() {
        let mut terminal = Terminal::new(
            20,
            3,
            10,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        crate::settings::set_default_status_display(
            &mut terminal.pane.active,
            &mut terminal.pane.stash,
            &mut terminal.pane.viewport,
            &terminal.pane.colors.palette,
            &mut terminal.pane.default_status_display,
            StatusDisplayKind::Indicator,
            std::slice::from_mut(&mut terminal.view),
        );
        let snap = snapshot_terminal(&mut terminal);

        assert_eq!(snap.total_rows, terminal.pane.viewport.rows + 1);
        let row = snap.rows.last().unwrap();
        assert_eq!(row.screen_row, terminal.pane.viewport.rows);
        let cols = row.cells.len();
        assert_eq!(
            row.fg,
            vec![terminal.pane.colors.palette.status_line_fg(); cols]
        );
        assert_eq!(
            row.bg,
            vec![terminal.pane.colors.palette.status_line_bg(); cols]
        );
        assert_eq!(row.fg_source, vec![crate::ColorSource::Default; cols]);
        assert_eq!(row.bg_source, vec![crate::ColorSource::Default; cols]);
    }

    #[test]
    fn indicator_status_keeps_primary_prompt_across_alternate_screen_scrolling() {
        let mut terminal = Terminal::new(
            20,
            3,
            10,
            StatusLineMode::Indicator,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut terminal,
            b"\x1b]133;A\x07$ \x1b]133;B\x07vim\x1b]133;C\x07",
        );
        let prompt_row = terminal.pane.metadata.current_prompt_row;
        processor.process_bytes(&mut terminal, b"\x1b[?1049hfirst\r\nsecond\r\nthird\r\n");

        let snap = snapshot_terminal(&mut terminal);
        let status_row = snap.rows.last().expect("status row");

        assert!(terminal.on_alt_screen());
        assert_eq!(snap.status_line_row, Some(terminal.pane.viewport.rows));
        assert_eq!(snapshot_row_text(status_row).trim_end(), "vim");

        processor.process_bytes(&mut terminal, b"\x1b[?1049l");
        let snap = snapshot_terminal(&mut terminal);
        assert!(!terminal.on_alt_screen());
        assert_eq!(terminal.pane.metadata.current_prompt_row, prompt_row);
        assert_eq!(
            snapshot_row_text(snap.rows.last().unwrap()).trim_end(),
            "vim"
        );
    }

    #[test]
    fn clearing_scrollback_keeps_the_running_command_in_the_indicator() {
        let mut terminal = Terminal::new(
            20,
            4,
            10,
            StatusLineMode::Indicator,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut terminal,
            b"first\r\nsecond\r\nthird\r\nfourth\r\n\x1b]133;A\x07$ \x1b]133;B\x07cargo\x1b]133;C\x07",
        );
        let prompt_row = terminal.pane.metadata.current_prompt_row;

        processor.process_bytes(&mut terminal, b"\x1b[3J");

        assert_eq!(terminal.pane.metadata.current_prompt_row, prompt_row);
        let snap = snapshot_terminal(&mut terminal);
        assert_eq!(
            snapshot_row_text(snap.rows.last().unwrap()).trim_end(),
            "cargo"
        );
    }

    #[test]
    fn indicator_status_row_is_shared_during_command_output() {
        let mut terminal = Terminal::new(
            20,
            4,
            10,
            StatusLineMode::Indicator,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
        );
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut terminal,
            b"\x1b]133;A\x07$ \x1b]133;B\x07cargo\x1b]133;C\x07",
        );
        let first = snapshot_terminal(&mut terminal);
        let first_status = first.rows.last().expect("status row");

        processor.process_bytes(&mut terminal, b"out");
        let snap = snapshot_terminal(&mut terminal);
        let status_row = snap.rows.last().expect("status row");

        assert_eq!(snap.status_line_row, Some(terminal.pane.viewport.rows));
        assert_eq!(snapshot_row_text(status_row).trim_end(), "cargo");
        assert!(Arc::ptr_eq(status_row, first_status));
    }

    fn snapshot_row_text(row: &RowSnapshot) -> String {
        row.cells.concat()
    }

    #[test]
    fn snapshot_samples_kitty_animation_frames_without_terminal_access() {
        use std::time::Duration;

        let mut term = crate::test_support::TestTerm::new(10, 4, 20, 16, 8);
        // Transmit 1x1 red root frame (id=7), append 1x1 green frame with 40ms
        // gaps, start running animation, and place it.
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=f,f=32,s=1,v=1,i=7,z=40;AP8A/w==\x1b\\");
        term.process(b"\x1b_Ga=a,i=7,r=1,z=40,s=3\x1b\\");

        let start = Instant::now();
        let snap = snapshot_at(&mut term.inner, start);
        // Drop the terminal to prove sampling uses only the published snapshot.
        drop(term);

        let initial = snap.visuals.sample_images(|| 16.0, start);
        assert_eq!(initial.len(), 1);
        let next_in = initial[0]
            .next_frame_in
            .expect("running animation schedules next frame");

        // Advance past the current frame's remaining gap so the test does not
        // depend on scheduling latency between `term.process` and
        // `snapshot_at`.
        let later = snap
            .visuals
            .sample_images(|| 16.0, start + next_in + Duration::from_millis(1));
        assert_eq!(later.len(), 1);
        assert_ne!(
            later[0].image.frames[0].pixels,
            initial[0].image.frames[0].pixels
        );
        assert_ne!(later[0].id, initial[0].id);
        assert_ne!(
            later[0].kitty_pixel_revision,
            initial[0].kitty_pixel_revision
        );
    }

    #[test]
    fn snapshot_samples_scrolled_pixel_image_tail_at_compressed_pitch() {
        let mut term = crate::test_support::TestTerm::new(10, 2, 20, 16, 8);
        // Place a 1x16px Kitty image on row 0, then scroll it one row above the
        // viewport so at nominal 16px pitch it ends exactly at y = 0
        // (invisible), while at compressed 12px pitch its bottom 4px tail
        // enters the viewport.
        let pixels = vec![255_u8; 16 * 4];
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &pixels);
        term.process(format!("\x1b_Ga=T,f=32,s=1,v=16,C=1;{encoded}\x1b\\").as_bytes());
        term.process(b"\r\n\r\n");

        let now = Instant::now();
        let snap = snapshot_at(&mut term.inner, now);
        drop(term);

        assert!(snap.visuals.images.is_empty());
        assert!(snap.visuals.sample_images(|| 16.0, now).is_empty());
        let compressed = snap.visuals.sample_images(|| 12.0, now);
        assert_eq!(compressed.len(), 1);
    }

    #[test]
    fn snapshot_retains_cell_fitted_kitty_image_visible_only_at_intermediate_pitch() {
        let mut term = crate::test_support::TestTerm::new(10, 3, 20, 16, 8);
        // 8x29 source, 1x3 cell fit, 13px Y offset on the last visible row (row
        // 2). With Find open, capture pitch is 12px (where the centered fit is
        // below the bottom of the 3-row viewport), while an intermediate render
        // pitch of 15px places the top at y = 14.5px inside row 2.
        let pixels = vec![255_u8; 8 * 29 * 4];
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &pixels);
        term.process(
            format!("\x1b[3;1H\x1b_Ga=T,f=32,s=8,v=29,c=1,r=3,Y=13,C=1;{encoded}\x1b\\").as_bytes(),
        );
        term.inner.update_search(crate::view::SearchAction::Open);

        let now = Instant::now();
        let snap = snapshot_at(&mut term.inner, now);
        drop(term);

        assert!(snap.visuals.images.is_empty());
        assert!(snap.visuals.sample_images(|| 12.0, now).is_empty());
        let intermediate = snap.visuals.sample_images(|| 15.0, now);
        assert_eq!(intermediate.len(), 1);
    }

    #[test]
    fn snapshot_resamples_fixed_pixel_image_with_vertical_offset_at_compressed_pitch() {
        let mut term = crate::test_support::TestTerm::new(10, 3, 20, 16, 8);
        // Fixed-pixel 1x1 Kitty image on the last visible row (row 2) with
        // Y=13: visible at nominal pitch 16 (13 < 16), below viewport at pitch
        // 12 (13 >= 12).
        term.process(b"\x1b[3;1H\x1b_Ga=T,f=32,s=1,v=1,Y=13,C=1;/wAA/w==\x1b\\");

        let now = Instant::now();
        let snap = snapshot_at(&mut term.inner, now);
        drop(term);

        assert_eq!(snap.visuals.images.len(), 1);
        assert_eq!(snap.visuals.sample_images(|| 16.0, now).len(), 1);
        assert!(snap.visuals.sample_images(|| 12.0, now).is_empty());
    }

    #[test]
    fn snapshot_drops_far_offscreen_scrollback_images_from_sampler() {
        let mut term = crate::test_support::TestTerm::new(10, 3, 100, 16, 8);
        let pixels = vec![255_u8; 16 * 4];
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &pixels);
        term.process(format!("\x1b_Ga=T,f=32,s=1,v=16,C=1;{encoded}\x1b\\").as_bytes());
        assert_eq!(snapshot_terminal(&mut term.inner).visuals.images.len(), 1);

        // Scroll well past the viewport so the image cannot reach row 0 even at
        // compressed pitches.
        term.process(b"\r\n".repeat(20).as_slice());

        let now = Instant::now();
        let snap = snapshot_at(&mut term.inner, now);
        assert!(snap.visuals.images.is_empty());
        assert!(snap.visuals.image_sampler.is_none());
    }

    #[test]
    fn snapshot_retains_image_tail_for_undersized_pane_with_find_open() {
        let mut term = crate::test_support::TestTerm::new(10, 1, 20, 16, 8);
        // 1x4px Kitty image scrolled 1 row above a 1-row viewport. With Find
        // open, capture uses pitch 8px, while an undersized 6px pane renders at
        // pitch 3px (where the 4px image still has a 1px visible tail).
        let pixels = vec![255_u8; 4 * 4];
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &pixels);
        term.process(format!("\x1b_Ga=T,f=32,s=1,v=4,C=1;{encoded}\x1b\\").as_bytes());
        term.process(b"\r\n");
        term.inner.update_search(crate::view::SearchAction::Open);

        let now = Instant::now();
        let snap = snapshot_at(&mut term.inner, now);
        drop(term);

        assert!(snap.visuals.images.is_empty());
        assert_eq!(snap.visuals.sample_images(|| 3.0, now).len(), 1);
    }

    #[test]
    fn snapshot_hyperlink_url_resolves_ordinary_double_width_sized_and_sticky_links() {
        let mut term = crate::test_support::TestTerm::new(20, 4, 50, 16, 8);
        // Row 0: prompt with OSC 8 link (becomes sticky while viewing command
        // output).
        term.process(
            b"\x1b]133;A\x07\x1b]8;;https://prompt.example\x07hi\x1b]8;;\x07\x1b]133;B\x07\x1b]133;C\x07\r\n",
        );
        // Row 1: double-width row with OSC 8 link on logical cells 1..3
        // (display cols 2..6).
        term.process(b"\x1b#6a\x1b]8;;https://dw.example\x07bc\x1b]8;;\x07d\r\n");
        // Rows 2..3: 2x2 OSC 66 sized text inside an OSC 8 link.
        term.process(b"\x1b]8;;https://big.example\x07\x1b]66;s=2;X\x07\x1b]8;;\x07");
        term.process(b"\r\n\r\nplain\r\nmore\r\nstill\r\nbottom");

        let live = snapshot_terminal(&mut term.inner);
        assert_eq!(live.hyperlink_url(0, 0), None);
        assert_eq!(live.hyperlink_url(99, 0), None);

        // Scroll up to view the double-width and 2x2 sized rows while the
        // prompt is captured as the sticky prompt.
        assert_eq!(term.scroll_viewport_up(3), 3);
        let scrolled = snapshot_terminal(&mut term.inner);
        let sticky = scrolled
            .visuals
            .sticky_prompt
            .as_ref()
            .expect("prompt should be pinned");
        assert_eq!(sticky.hyperlink_url(0), Some("https://prompt.example"));
        assert_eq!(sticky.hyperlink_url(1), Some("https://prompt.example"));
        assert_eq!(sticky.hyperlink_url(2), None);

        let dw_row = scrolled
            .rows
            .iter()
            .find(|row| row.line_attr == crate::LineAttr::DoubleWidth)
            .expect("double-width row should be visible");
        assert_eq!(dw_row.hyperlink_url(1), None);
        assert_eq!(dw_row.hyperlink_url(2), Some("https://dw.example"));
        assert_eq!(dw_row.hyperlink_url(5), Some("https://dw.example"));
        assert_eq!(dw_row.hyperlink_url(6), None);
        assert_eq!(
            scrolled.hyperlink_url(dw_row.screen_row, 2),
            Some("https://dw.example")
        );

        let sized_rows: Vec<&Arc<RowSnapshot>> = scrolled
            .rows
            .iter()
            .filter(|row| row.hyperlink_url(0) == Some("https://big.example"))
            .collect();
        assert_eq!(
            sized_rows.len(),
            2,
            "both top and continuation rows of 2x2 OSC 66 text should resolve the link"
        );
        assert_eq!(sized_rows[0].hyperlink_url(1), Some("https://big.example"));
        assert_eq!(sized_rows[1].hyperlink_url(1), Some("https://big.example"));
        assert_eq!(sized_rows[1].hyperlink_url(2), None);

        // Sparse snapshots (such as initial synchronized frames carrying only
        // a status row) must match by `screen_row`, not vector index.
        let mut sparse = scrolled.clone();
        let mut status_row = (**dw_row).clone();
        status_row.screen_row = sparse.viewport_rows;
        sparse.status_line_row = Some(sparse.viewport_rows);
        sparse.rows = vec![Arc::new(status_row)];
        assert_eq!(sparse.hyperlink_url(0, 2), None);
        assert_eq!(sparse.hyperlink_url(sparse.viewport_rows, 2), None);
    }
}
