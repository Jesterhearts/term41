use std::ops::Range;
use std::sync::Arc;

use config41::ColorPalette;
use config41::CursorShape;
use font41::attrs::CellAttrs;
use palette::Srgb;
use palette::Srgba;
use smol_str::SmolStr;
use terminal41::BackgroundColor;
use terminal41::ColorSource;
use terminal41::DecColorLookupTable;
use terminal41::DecColorState;
use terminal41::RowSnapshot;
use terminal41::RuntimeColorOverrides;
use terminal41::TermSnapshot;

use crate::layout::ClipRect;
use crate::layout::FrameLayout;
use crate::layout::status_border_thickness;
use crate::layout::text_columns;
#[cfg(test)]
use crate::layout::text_cursor;
use crate::text::blend;
use crate::text::resolve_cell_colors;

mod chrome;
mod image_coverage;
mod rows;
mod tab_bar;

pub use chrome::CachedGlyph;
pub use chrome::ChromePaintSink;
pub use chrome::ChromeRectMode;
pub use chrome::GlyphLookup;
pub use chrome::paint_card_spans;
pub use chrome::paint_chrome_label;
pub use chrome::paint_command_editor;
pub use chrome::paint_overlay;
pub use chrome::paint_overlay_label;
pub use chrome::paint_overlay_label_unchecked;
pub use chrome::paint_status_line_chrome;
pub use chrome::paint_tab_bar_layer;
pub use chrome::paint_tab_tooltip;
pub use image_coverage::ImageCoverage;
pub use image_coverage::ImageCoverageBand;
pub use rows::RowEmitContext;
pub use rows::RowGlyphSink;
pub use rows::emit_block_separator;
pub use rows::emit_gutter_marker;
pub use rows::emit_row_backgrounds;
pub use rows::emit_row_decorations;
pub use rows::emit_row_glyphs;
pub use tab_bar::ChromeRect;
pub use tab_bar::TAB_SPARK_INTERVAL;
pub use tab_bar::TabBarButtonVisual;
pub use tab_bar::TabBarLayout;
pub use tab_bar::TabBarPlan;
pub use tab_bar::TabBarRegion;
pub use tab_bar::TabStatusIndicator;
pub use tab_bar::TabTooltip;
pub use tab_bar::TabVisual;
pub use tab_bar::WindowButtonVisual;
pub use tab_bar::activity_animates;
pub use tab_bar::build_tab_bar_layout;
pub use tab_bar::build_tab_bar_plan;
pub use tab_bar::centered_ink_origin_x;
pub use tab_bar::dragged_tab_rects;
pub use tab_bar::fitted_ink_origin_y;
pub use tab_bar::label_glyph_span;
pub use tab_bar::shape_chrome_label;
pub use tab_bar::tab_bar_rects;
pub use tab_bar::tab_drop_slot_index;
pub use tab_bar::tab_spark_animates;
pub use tab_bar::tab_title_offset;
pub use tab_bar::tab_tooltip_y;

pub struct PaintedCell {
    pub fg: Srgba<u8>,
    pub base_fg: Srgb<u8>,
    pub fill_bg: Option<BackgroundColor>,
    pub fill_is_block_cursor: bool,
    pub fill_yields_to_image: bool,
}

/// Snapshot color inputs that can change the rendering of an unchanged row.
pub struct RowColorInputs {
    palette: Arc<ColorPalette>,
    runtime: Arc<RuntimeColorOverrides>,
    dec: Arc<DecColorState>,
    reverse: bool,
}

impl RowColorInputs {
    pub fn new(snap: &TermSnapshot) -> Self {
        Self {
            palette: snap.palette.clone(),
            runtime: snap.runtime_colors.clone(),
            dec: snap.dec_color.clone(),
            reverse: snap.screen_reverse,
        }
    }

    pub fn matches(
        &self,
        snap: &TermSnapshot,
    ) -> bool {
        let dec = &snap.dec_color;
        self.reverse == snap.screen_reverse
            && self.palette == snap.palette
            && self.runtime == snap.runtime_colors
            && (Arc::ptr_eq(&self.dec, dec)
                || (self.dec.lookup_table == dec.lookup_table
                    && self.dec.text == dec.text
                    && self.dec.alternate_text == dec.alternate_text
                    && self.dec.alternate_blink_text == dec.alternate_blink_text
                    && self.dec.alternate_underline_text == dec.alternate_underline_text
                    && self.dec.bold_blink_affects_background == dec.bold_blink_affects_background
                    && self.dec.table == dec.table))
    }
}

pub fn blink_animation_enabled(
    snap: &TermSnapshot,
    attrs: CellAttrs,
) -> bool {
    if !attrs.intersects(CellAttrs::BLINK | CellAttrs::RAPID_BLINK) {
        return false;
    }
    match snap.dec_color.lookup_table {
        DecColorLookupTable::AlternateWithAttrs => snap.dec_color.alternate_blink_text,
        DecColorLookupTable::Alternate => false,
        _ => true,
    }
}

pub fn underline_style_for_render(
    snap: &TermSnapshot,
    underline: CellAttrs,
) -> CellAttrs {
    match snap.dec_color.lookup_table {
        DecColorLookupTable::AlternateWithAttrs if snap.dec_color.alternate_underline_text => {
            underline & CellAttrs::UNDERLINE_MASK
        }
        DecColorLookupTable::AlternateWithAttrs | DecColorLookupTable::Alternate => {
            CellAttrs::empty()
        }
        _ => underline & CellAttrs::UNDERLINE_MASK,
    }
}

pub(crate) fn bold_glyph_enabled(snap: &TermSnapshot) -> bool {
    snap.dec_color.lookup_table != DecColorLookupTable::Alternate
}

pub fn chrome_label_raster_request<'a>(
    fonts: &font41::FontSystem,
    glyph: &'a font41::ShapedGlyph,
    attrs: CellAttrs,
    color: [u8; 3],
) -> font41::GlyphRasterRequest<'a> {
    font41::GlyphRasterRequest {
        synthetic_bold: attrs.contains(CellAttrs::BOLD)
            && fonts.needs_synthetic_bold(glyph.font_id),
        ..font41::GlyphRasterRequest::unscaled(glyph, color)
    }
}

#[derive(Clone, Copy)]
pub struct ChromeLabelSpec {
    pub x: f32,
    pub y: f32,
    pub centered_width: Option<f32>,
    pub fitted_height: Option<f32>,
    pub attrs: CellAttrs,
}

pub struct ChromeGlyphInk {
    pub origin: (f32, f32),
    pub size: (u32, u32),
    pub sampling: crate::text::GlyphSampling,
}

impl ChromeGlyphInk {
    pub fn new(
        glyph: &font41::ShapedGlyph,
        bearing: (i32, i32),
        size: (u32, u32),
        cell: (f32, f32),
    ) -> Self {
        Self {
            origin: (
                glyph.col as f32 * cell.0 + bearing.0 as f32 + glyph.x_offset,
                cell.1 - bearing.1 as f32 - glyph.y_offset,
            ),
            size,
            sampling: crate::text::glyph_sampling(glyph.font_id, glyph.glyph_id),
        }
    }
}

pub struct ChromeLabelLayout {
    origin: (f32, f32),
    clip: Option<(f32, f32)>,
}

impl ChromeLabelLayout {
    pub fn place(
        &self,
        ink: &ChromeGlyphInk,
    ) -> Option<crate::text::GlyphPlacement> {
        place_chrome_label_glyph(self.origin, ink.origin, ink.size, ink.sampling, self.clip)
    }
}

pub fn layout_chrome_label<'a>(
    spec: ChromeLabelSpec,
    glyphs: impl Iterator<Item = &'a ChromeGlyphInk>,
) -> Option<ChromeLabelLayout> {
    let mut ink = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    for glyph in glyphs {
        let (x, y) = glyph.origin;
        ink[0] = ink[0].min(x);
        ink[1] = ink[1].min(y);
        ink[2] = ink[2].max(x + glyph.size.0 as f32);
        ink[3] = ink[3].max(y + glyph.size.1 as f32);
    }
    ink[0].is_finite().then(|| ChromeLabelLayout {
        origin: chrome_label_origin(
            (spec.x, spec.y),
            spec.centered_width,
            spec.fitted_height,
            ink,
        ),
        clip: spec.centered_width.map(|width| (spec.x, spec.x + width)),
    })
}

pub fn chrome_label_origin(
    (x, y): (f32, f32),
    centered_width: Option<f32>,
    fitted_height: Option<f32>,
    ink: [f32; 4],
) -> (f32, f32) {
    let [left, top, right, bottom] = ink;
    (
        centered_width.map_or(x, |width| centered_ink_origin_x(x, width, left, right)),
        fitted_height.map_or(y, |height| fitted_ink_origin_y(y, height, top, bottom)),
    )
}

pub fn place_chrome_label_glyph(
    (x, y): (f32, f32),
    (gx, gy): (f32, f32),
    (width, height): (u32, u32),
    sampling: crate::text::GlyphSampling,
    control: Option<(f32, f32)>,
) -> Option<crate::text::GlyphPlacement> {
    let gx = (x + gx).floor();
    let gy = (y + gy).floor();
    let x = label_glyph_span(gx, width as f32, control)?;
    Some(crate::text::GlyphPlacement {
        sample_x: x.start - gx..x.end - gx,
        x,
        y: gy..gy + height as f32,
        sample_y: 0.0..height as f32,
        sample_bounds: [0.0, 0.0, width as f32, height as f32],
        sampling,
    })
}

pub fn tab_tooltip_layout(
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    surface_h: f32,
    cell_h: f32,
) -> (f32, f32, f32, f32) {
    let height = ((tooltip.lines.len() as f32 + 0.5) * cell_h).round();
    let y = tab_tooltip_y(tab_bar_h, height, surface_h, cell_h);
    (tooltip.x, y, tooltip.width, height)
}

pub fn status_line_border_rects(
    top: f32,
    bottom: f32,
    width: f32,
    cell_height: f32,
) -> [(f32, f32, f32, f32); 4] {
    let thickness = status_border_thickness(cell_height).min((bottom - top).max(0.0));
    [
        (0.0, top, width, thickness),
        (0.0, bottom - thickness, width, thickness),
        (0.0, top, thickness.min(width), bottom - top),
        (
            (width - thickness).max(0.0),
            top,
            thickness.min(width),
            bottom - top,
        ),
    ]
}

pub fn status_line_chrome_color(snap: &TermSnapshot) -> Srgb<u8> {
    if snap.screen_reverse {
        snap.palette.status_line_bg()
    } else {
        snap.palette.status_line_fg()
    }
}

pub fn status_line_marker_glyph(fonts: &mut font41::FontSystem) -> Option<font41::ShapedGlyph> {
    shape_chrome_label(fonts, "\u{27eb}", CellAttrs::empty())
        .into_iter()
        .next()
}

/// Fit the marker's ink inside the gutter, clear of the status line border.
pub fn status_line_marker_rect(
    layout: &FrameLayout,
    row_top: f32,
    ink_width: u32,
    ink_height: u32,
) -> Option<ClipRect> {
    let inset = status_border_thickness(layout.cell_h) + 1.0;
    let available_width = layout.gutter_px - inset - 1.0;
    let available_height = layout.cell_h - 2.0 * inset;
    if available_width <= 0.0 || available_height <= 0.0 || ink_width == 0 || ink_height == 0 {
        return None;
    }
    let scale = (available_width / ink_width as f32)
        .min(available_height / ink_height as f32)
        .min(1.0);
    let width = ink_width as f32 * scale;
    let height = ink_height as f32 * scale;
    let left = inset + (available_width - width) * 0.5;
    let top = row_top + (layout.cell_h - height) * 0.5;
    Some(ClipRect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    })
}

pub fn local_status_line_row(
    text: &str,
    cols: u32,
    screen_row: u32,
    generation: u64,
    palette: &ColorPalette,
) -> RowSnapshot {
    let cols = cols as usize;
    let mut cells = crate::text::chrome_cells(text, cols);
    cells.resize(cols, SmolStr::new_inline(" "));
    status_row(cells, screen_row, generation, palette)
}

fn status_row(
    cells: Vec<SmolStr>,
    screen_row: u32,
    generation: u64,
    palette: &ColorPalette,
) -> RowSnapshot {
    RowSnapshot {
        screen_row,
        generation,
        ..direct_color_row(cells, palette.status_line_fg(), palette.status_line_bg())
    }
}

/// Build a synthetic row with explicit colors, even when they match the
/// terminal defaults.
pub fn direct_color_row(
    cells: Vec<SmolStr>,
    fg: Srgb<u8>,
    bg: Srgb<u8>,
) -> RowSnapshot {
    RowSnapshot::synthetic(cells, fg, bg, ColorSource::Direct)
}

pub fn row_paintable_cols(row: &RowSnapshot) -> usize {
    [
        row.cells.len(),
        row.attrs.len(),
        row.fg.len(),
        row.bg.len(),
        row.fg_source.len(),
        row.bg_source.len(),
        row.underline_color.len(),
        row.has_link.len(),
    ]
    .into_iter()
    .min()
    .unwrap_or(0)
}

pub fn visible_row_cols(
    snap: &TermSnapshot,
    row: &RowSnapshot,
) -> u32 {
    let display_cols = row.line_attr.display_cols(snap.viewport_cols);
    display_cols.min(row_paintable_cols(row) as u32)
}

/// Return the enabled blink attributes present in the row's visible columns.
pub fn row_blink_attrs(
    snap: &TermSnapshot,
    row: &RowSnapshot,
) -> CellAttrs {
    if !blink_animation_enabled(snap, CellAttrs::BLINK | CellAttrs::RAPID_BLINK) {
        return CellAttrs::empty();
    }
    raw_blink_attrs(&row.attrs[..visible_row_cols(snap, row) as usize])
}

/// Collect both blink modes independently of the current DEC color policy.
pub fn raw_blink_attrs(attrs: &[CellAttrs]) -> CellAttrs {
    let blink_mask = CellAttrs::BLINK | CellAttrs::RAPID_BLINK;
    let mut blink_attrs = CellAttrs::empty();
    for &cell in attrs {
        blink_attrs |= cell & blink_mask;
        if blink_attrs == blink_mask {
            break;
        }
    }
    blink_attrs
}

/// Compute shared edges from the same column index so translucent cells
/// never blend twice at a pixel center. Only the last cell fills the margin.
fn background_edges(
    col: u32,
    (gutter, pitch, surface): (f32, f32, f32),
) -> (f32, f32, f32) {
    let x = |index: u32| gutter + index as f32 * pitch;
    let left = x(col);
    let edge = x(col + 1);
    let right = if x(col + 2).round() > surface {
        surface.max(left)
    } else {
        edge
    };
    (left, edge.min(right), right)
}

pub struct CellBackgroundSpan {
    pub left: f32,
    pub right: f32,
    pub color: BackgroundColor,
    pub is_block_cursor: bool,
    pub yields_to_image: bool,
}

impl CellBackgroundSpan {
    /// Keep the normal backing outside deep image quads, even when part of
    /// the same cell composites over an image.
    pub fn paint_rects(
        &self,
        (top, bottom): (f32, f32),
        window_alpha: u8,
        has_wallpaper: bool,
        coverage: &[ImageCoverageBand],
        mut paint: impl FnMut(ClipRect, Srgba<u8>),
    ) {
        let rect = ClipRect {
            left: self.left,
            top,
            right: self.right,
            bottom,
        };
        let uncovered = background_paint(self.color, window_alpha, has_wallpaper);
        let covered =
            (!self.yields_to_image).then(|| background_paint(self.color, window_alpha, true));
        if coverage.is_empty() || covered == Some(uncovered) {
            paint(rect, uncovered);
            return;
        }
        image_coverage::partition_rect(rect, coverage, |part, has_image| {
            if let Some(fill) = if has_image { covered } else { Some(uncovered) } {
                paint(part, fill);
            }
        });
    }
}

/// The right margin inherits the cell background but lies outside the cursor.
pub fn cell_background_spans(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    col: u32,
    painted: &PaintedCell,
    has_background_image: bool,
    columns: (f32, f32, f32),
) -> impl Iterator<Item = CellBackgroundSpan> + use<> {
    let (left, cursor_right, right) = background_edges(col, columns);
    let (cell_right, margin) = if painted.fill_is_block_cursor && cursor_right < right {
        let underlying = resolve_painted_cell(snap, snap_row, row, col, None, has_background_image);
        (
            cursor_right,
            underlying.fill_bg.map(|color| CellBackgroundSpan {
                left: cursor_right,
                right,
                color,
                is_block_cursor: false,
                yields_to_image: underlying.fill_yields_to_image,
            }),
        )
    } else {
        (right, None)
    };
    let cell = painted.fill_bg.map(|color| CellBackgroundSpan {
        left,
        right: cell_right,
        color,
        is_block_cursor: painted.fill_is_block_cursor,
        yields_to_image: painted.fill_yields_to_image,
    });
    [cell, margin].into_iter().flatten()
}

pub fn terminal_base_background(snap: &TermSnapshot) -> Srgb<u8> {
    if snap.screen_reverse {
        snap.palette.fg
    } else {
        snap.palette.bg
    }
}

pub fn scale_alpha(
    a: u8,
    b: u8,
) -> u8 {
    ((u16::from(a) * u16::from(b) + 127) / 255) as u8
}

/// Opaque surfaces without a wallpaper have black behind the terminal.
pub fn over_black(
    color: Srgb<u8>,
    alpha: u8,
) -> Srgb<u8> {
    Srgb::new(
        scale_alpha(color.red, alpha),
        scale_alpha(color.green, alpha),
        scale_alpha(color.blue, alpha),
    )
}

/// Window alpha replaces the surface underneath a cell. Only opaque windows
/// composite translucent colors against a wallpaper or the black backing.
pub fn background_paint(
    color: BackgroundColor,
    window: u8,
    wallpaper: bool,
) -> Srgba<u8> {
    let mut paint = color.resolve(window);
    if window == 255 && !wallpaper && paint.alpha < 255 {
        paint.color = over_black(paint.color, paint.alpha);
        paint.alpha = 255;
    }
    paint
}

pub fn bell_color(
    snap: &TermSnapshot,
    fade: u8,
) -> Srgba<u8> {
    let mut bell = snap
        .runtime_colors
        .visual_bell()
        .unwrap_or(Srgba::new(255, 255, 255, 255));
    bell.alpha = scale_alpha(bell.alpha, fade);
    bell
}

/// Color used to draw dividers between split panes, blended from the theme's
/// default foreground and background so it stays visible on light and dark
/// palettes.
pub fn divider_color(palette: &ColorPalette) -> Srgb<u8> {
    blend(palette.bg, palette.fg, 0.28)
}

/// Convert `inactive_dim` in `[0.0, 0.85]` to an overlay alpha in `0..=217`.
pub fn inactive_pane_dim_alpha(inactive_dim: f32) -> u8 {
    if !inactive_dim.is_finite() || inactive_dim <= 0.0 {
        return 0;
    }
    (inactive_dim.clamp(0.0, config41::MAX_INACTIVE_PANE_DIM) * 255.0).round() as u8
}

fn rgba(
    rgb: Srgb<u8>,
    setting: Option<Srgba<u8>>,
) -> Srgba<u8> {
    Srgba::new(
        rgb.red,
        rgb.green,
        rgb.blue,
        setting.map_or(255, |c| c.alpha),
    )
}

fn background(
    snap: &TermSnapshot,
    color: Srgba<u8>,
) -> BackgroundColor {
    snap.runtime_colors
        .transparent_match(color.color)
        .unwrap_or({
            if color.alpha == 255 {
                BackgroundColor::Window(color.color)
            } else {
                BackgroundColor::Explicit(color)
            }
        })
}

pub fn terminal_base_paint(snap: &TermSnapshot) -> BackgroundColor {
    let colors = &snap.runtime_colors;
    background(
        snap,
        rgba(
            terminal_base_background(snap),
            if snap.screen_reverse {
                colors.dec(snap.dec_color.text.fg)
            } else {
                colors.dec(snap.dec_color.text.bg)
            },
        ),
    )
}

pub fn block_separator_foreground(
    snap: &TermSnapshot,
    has_wallpaper: bool,
) -> Srgb<u8> {
    if snap.screen_reverse && !has_wallpaper {
        snap.palette.bg
    } else {
        snap.palette.fg
    }
}

pub fn resolve_painted_cell(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    col: u32,
    block_cursor: Option<(u32, u32)>,
    has_background_image: bool,
) -> PaintedCell {
    let cursor_columns = block_cursor_columns(snap_row, row, block_cursor);
    resolve_painted_row_cell(
        snap,
        snap_row,
        col,
        cursor_columns.as_ref(),
        has_background_image,
    )
}

/// Resolve the block cursor's painted columns before iterating over a row.
pub fn block_cursor_columns(
    snap_row: &RowSnapshot,
    row: u32,
    block_cursor: Option<(u32, u32)>,
) -> Option<Range<u32>> {
    let (cursor_row, cursor_col) = block_cursor?;
    (cursor_row == row).then(|| text_columns(snap_row, cursor_col))
}

fn block_cursor_text_color(
    snap: &TermSnapshot,
    base_bg: Srgba<u8>,
) -> Srgba<u8> {
    snap.palette
        .cursor_text
        .map_or(base_bg, |v| rgba(v, snap.runtime_colors.cursor_text()))
}

/// Resolve the block cursor's text color on `col` when `col` paints a block
/// cursor fill (not overridden by selection or an active search match).
/// Keeps the cursor text color even on concealed cells so visible glyphs
/// overhanging from adjacent cells remain legible over the cursor.
pub(crate) fn block_cursor_cell_fg(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    col: u32,
    cursor_columns: &Range<u32>,
) -> Option<Srgba<u8>> {
    if !cursor_columns.contains(&col) {
        return None;
    }
    let index = col as usize;
    if snap_row.active_match.get(index).copied().unwrap_or(false)
        || snap_row.selected.get(index).copied().unwrap_or(false)
    {
        return None;
    }
    if let Some(cursor_text) = snap.palette.cursor_text {
        return Some(rgba(cursor_text, snap.runtime_colors.cursor_text()));
    }
    let (_, base_bg, _) = resolve_dec_color_cell(
        snap,
        &snap_row.fg[index],
        &snap_row.bg[index],
        snap_row.fg_source[index],
        snap_row.bg_source[index],
        snap_row.attrs[index],
    );
    Some(base_bg)
}

pub fn resolve_painted_row_cell(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    col: u32,
    cursor_columns: Option<&Range<u32>>,
    has_background_image: bool,
) -> PaintedCell {
    let selected = snap_row
        .selected
        .get(col as usize)
        .copied()
        .unwrap_or(false);
    let matched = snap_row.matched.get(col as usize).copied().unwrap_or(false);
    let active_match = snap_row
        .active_match
        .get(col as usize)
        .copied()
        .unwrap_or(false);
    let cell_attrs = snap_row.attrs[col as usize];
    let block_cursor_here = cursor_columns.is_some_and(|columns| columns.contains(&col));
    let (base_fg, base_bg, background_source) = resolve_dec_color_cell(
        snap,
        &snap_row.fg[col as usize],
        &snap_row.bg[col as usize],
        snap_row.fg_source[col as usize],
        snap_row.bg_source[col as usize],
        cell_attrs,
    );
    let p = &snap.palette;
    let c = &snap.runtime_colors;
    let mut fill_yields_to_image = false;
    let (mut fg, fill_bg) = if active_match {
        (
            base_fg,
            Some(BackgroundColor::Window(blend(
                base_fg.color,
                base_bg.color,
                0.5,
            ))),
        )
    } else if selected {
        let fg = p
            .selection_fg
            .map_or(base_bg, |v| rgba(v, c.selection_fg()));
        let bg = p
            .selection_bg
            .map_or(base_fg, |v| rgba(v, c.selection_bg()));
        (fg, Some(background(snap, bg)))
    } else if block_cursor_here {
        let fg = block_cursor_text_color(snap, base_bg);
        let bg = p.cursor.map(|v| rgba(v, c.cursor())).or_else(|| {
            if cell_attrs.contains(CellAttrs::HIDDEN) {
                default_cursor_color(snap, snap_row, col as usize)
            } else {
                Some(base_fg)
            }
        });
        (fg, bg.map(BackgroundColor::Explicit))
    } else if matched {
        (base_bg, Some(background(snap, base_fg)))
    } else {
        fill_yields_to_image = base_bg.alpha == 255
            && background_source == ColorSource::Default
            && base_bg.color == p.bg
            && c.transparent_match(base_bg.color).is_none();
        let fill = !(has_background_image && fill_yields_to_image);
        (base_fg, fill.then(|| background(snap, base_bg)))
    };
    if cell_attrs.contains(CellAttrs::HIDDEN) {
        fg.alpha = 0;
    }
    PaintedCell {
        fg,
        base_fg: base_fg.color,
        fill_bg,
        fill_is_block_cursor: block_cursor_here && !active_match && !selected,
        fill_yields_to_image,
    }
}

/// Convert an edge to the first pixel whose center is on or after it.
pub fn pixel_edge(position: f32) -> i32 {
    (position - 0.5).ceil() as i32
}

/// Center the marker in the gutter and its row before rasterization.
pub fn gutter_marker_rect(
    gutter_width: f32,
    row_height: f32,
    row_top: f32,
) -> (f32, f32, f32, f32) {
    let width = (gutter_width * 0.6).max(3.0);
    let height = row_height * 0.9;
    let left = (gutter_width - width) * 0.5;
    let top = row_top + (row_height - height) * 0.5;
    (left, top, width, height)
}

/// Gutter marker color for a successful, failed, or unfinished command.
pub fn gutter_marker_rgb(exit_status: Option<i32>) -> [u8; 3] {
    match exit_status {
        Some(0) => [80, 200, 120],
        Some(_) => [220, 80, 80],
        None => [140, 140, 140],
    }
}

pub fn gutter_fill_bg_for_col0(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    block_cursor: Option<(u32, u32)>,
    has_background_image: bool,
) -> Option<BackgroundColor> {
    let block_cursor = if block_cursor == Some((row, 0)) {
        None
    } else {
        block_cursor
    };
    let painted = resolve_painted_cell(snap, snap_row, row, 0, block_cursor, has_background_image);
    painted.fill_bg
}

/// Resolve the full rendered rectangle and color of the terminal cursor across
/// block, beam, and underline shapes (including wide glyphs, sized text,
/// configured cursor color, SGR cell colors, and reverse video).
pub fn cursor_rect_and_color(
    snap: &TermSnapshot,
    cursor: (u32, u32),
    shape: CursorShape,
    layout: &FrameLayout,
) -> Option<([f32; 4], Srgba<u8>)> {
    let (row, col) = cursor;
    let at_cursor_row = |snap_row: &&std::sync::Arc<RowSnapshot>| {
        snap_row.screen_row == row && !snap_row.sticky_prompt
    };
    let snap_row = snap
        .rows
        .get(row as usize)
        .filter(at_cursor_row)
        .or_else(|| snap.rows.iter().find(at_cursor_row))
        .map(AsRef::as_ref);
    if snap_row.is_some_and(|row| row.block_separator) {
        return None;
    }

    let text = crate::layout::text_cursor(snap, row, col);
    let first_row = text.rows.start.max(0) as u32;
    let last_row = text.rows.end.saturating_sub(1).max(first_row as i32) as u32;
    let (top, _) = crate::layout::snapshot_row_y_edges(first_row, snap, layout);
    let (_, bottom) = crate::layout::snapshot_row_y_edges(last_row, snap, layout);
    if top >= bottom {
        return None;
    }

    let cell_width = snap_row.map_or(layout.cell_w, |row| {
        crate::layout::physical_cell_width(row, layout)
    });
    let x = layout.gutter_px + text.col as f32 * cell_width;
    let span_width = cell_width * text.width as f32;

    if shape != CursorShape::Block
        && let Some(row_snapshot) = snap_row
        && let Some((mut rect, color)) =
            bar_cursor_rect(snap, row_snapshot, text.col, shape, layout, (top, bottom))
    {
        if shape == CursorShape::Underline {
            rect[2] = rect[2].max(span_width);
        }
        return Some((rect, color));
    }

    let rect = match shape {
        CursorShape::Block => [x, top, span_width, bottom - top],
        CursorShape::Beam => [x, top, (cell_width * 0.12).max(2.0), bottom - top],
        CursorShape::Underline => {
            let underline_top = (bottom - (layout.cell_h * 0.12).max(2.0)).max(top);
            [x, underline_top, span_width, bottom - underline_top]
        }
    };
    let color = snap
        .palette
        .cursor
        .map(|color| rgba(color, snap.runtime_colors.cursor()))
        .or_else(|| snap_row.and_then(|row| default_cursor_color(snap, row, text.col as usize)))
        .unwrap_or_else(|| rgba(snap.palette.fg, None));
    Some((rect, color))
}

/// The visible slice of a beam or underline on a single snapshot row.
pub fn bar_cursor_rect(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    column: u32,
    shape: CursorShape,
    layout: &FrameLayout,
    (top, bottom): (f32, f32),
) -> Option<([f32; 4], Srgba<u8>)> {
    if row.block_separator || row.sticky_prompt || top >= bottom {
        return None;
    }
    let cell_width = crate::layout::physical_cell_width(row, layout);
    let x = layout.gutter_px + column as f32 * cell_width;
    let rect = match shape {
        CursorShape::Block => return None,
        CursorShape::Beam => [x, top, (cell_width * 0.12).max(2.0), bottom - top],
        CursorShape::Underline => {
            let underline_top = (bottom - (layout.cell_h * 0.12).max(2.0)).max(top);
            let columns = text_columns(row, column);
            [
                x,
                underline_top,
                cell_width * (columns.end - columns.start) as f32,
                bottom - underline_top,
            ]
        }
    };
    let color = snap
        .palette
        .cursor
        .map(|color| rgba(color, snap.runtime_colors.cursor()))
        .or_else(|| default_cursor_color(snap, row, column as usize))?;
    Some((rect, color))
}

fn default_cursor_color(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    col: usize,
) -> Option<Srgba<u8>> {
    let (fg, ..) = resolve_dec_color_cell(
        snap,
        row.fg.get(col)?,
        row.bg.get(col)?,
        *row.fg_source.get(col)?,
        *row.bg_source.get(col)?,
        *row.attrs.get(col)? - CellAttrs::HIDDEN,
    );
    Some(fg)
}

fn resolve_dec_color_cell(
    snap: &TermSnapshot,
    raw_fg: &Srgb<u8>,
    raw_bg: &Srgb<u8>,
    raw_fg_source: ColorSource,
    raw_bg_source: ColorSource,
    attrs: CellAttrs,
) -> (Srgba<u8>, Srgba<u8>, ColorSource) {
    let mut color_attrs = attrs;
    let mut fg = *raw_fg;
    let mut bg = *raw_bg;
    let (mut fg_source, mut bg_source) = (raw_fg_source, raw_bg_source);
    let default_colored = raw_fg_source == ColorSource::Default
        && raw_bg_source == ColorSource::Default
        && *raw_fg == snap.palette.fg
        && *raw_bg == snap.palette.bg;
    let mut recolored_by_alternate_lookup = false;

    match snap.dec_color.lookup_table {
        DecColorLookupTable::AlternateWithAttrs | DecColorLookupTable::Alternate
            if default_colored =>
        {
            let assignment = terminal41::dec_alternate_assignment_for_style(&snap.dec_color, attrs);
            fg = terminal41::dec_table_color(&snap.dec_color, assignment.fg);
            bg = terminal41::dec_table_color(&snap.dec_color, assignment.bg);
            fg_source = ColorSource::Dec(assignment.fg);
            bg_source = ColorSource::Dec(assignment.bg);
            color_attrs.remove(CellAttrs::REVERSE);
            recolored_by_alternate_lookup = true;
        }
        _ => {}
    }

    let colors = &snap.runtime_colors;
    let setting = |source, default| match source {
        ColorSource::Default => default,
        ColorSource::Direct => None,
        ColorSource::Indexed(i) => colors.indexed(i),
        ColorSource::Dec(i) => colors.dec(i),
    };
    let mut fg_setting = setting(fg_source, colors.dec(snap.dec_color.text.fg));
    let mut bg_setting = setting(bg_source, colors.dec(snap.dec_color.text.bg));
    if color_attrs.contains(CellAttrs::REVERSE) != snap.screen_reverse {
        std::mem::swap(&mut fg_source, &mut bg_source);
        std::mem::swap(&mut fg_setting, &mut bg_setting);
    }
    if color_attrs.contains(CellAttrs::HIDDEN) {
        fg_source = bg_source;
    }
    let (mut fg, mut bg) = resolve_cell_colors(&fg, &bg, color_attrs, snap.screen_reverse);

    if snap.dec_color.lookup_table == DecColorLookupTable::Mono {
        fg = grayscale(fg);
        bg = grayscale(bg);
    } else if attrs.contains(CellAttrs::BOLD) && !recolored_by_alternate_lookup {
        fg = brighten_basic_color(fg, fg_source, &snap.dec_color).unwrap_or(fg);
        if snap.dec_color.bold_blink_affects_background {
            bg = brighten_basic_color(bg, bg_source, &snap.dec_color).unwrap_or(bg);
        }
    }

    (rgba(fg, fg_setting), rgba(bg, bg_setting), bg_source)
}

fn brighten_basic_color(
    color: Srgb<u8>,
    source: ColorSource,
    state: &terminal41::DecColorState,
) -> Option<Srgb<u8>> {
    match source {
        ColorSource::Indexed(index @ 0..=7) | ColorSource::Dec(index @ 0..=7) => {
            return (terminal41::dec_table_color(state, index) == color)
                .then(|| terminal41::dec_table_color(state, index + 8));
        }
        ColorSource::Indexed(_) | ColorSource::Dec(_) | ColorSource::Direct => return None,
        ColorSource::Default => {}
    }
    for idx in 0..8u8 {
        if terminal41::dec_table_color(state, idx) == color {
            return Some(terminal41::dec_table_color(state, idx + 8));
        }
    }
    None
}

fn grayscale(color: Srgb<u8>) -> Srgb<u8> {
    let luma = (0.299 * color.red as f32 + 0.587 * color.green as f32 + 0.114 * color.blue as f32)
        .round()
        .clamp(0.0, 255.0) as u8;
    Srgb::new(luma, luma, luma)
}

#[cfg(test)]
mod tests {
    use terminal41::test_support::empty_snapshot;

    use super::*;
    use crate::row_cache::blank_row;

    fn test_snapshot(dec_color: terminal41::DecColorState) -> TermSnapshot {
        let mut snap = empty_snapshot(1, 1);
        std::sync::Arc::make_mut(&mut snap.palette).fg =
            terminal41::dec_table_color(&dec_color, dec_color.text.fg);
        std::sync::Arc::make_mut(&mut snap.palette).bg =
            terminal41::dec_table_color(&dec_color, dec_color.text.bg);
        snap.dec_color = dec_color.into();
        snap
    }

    fn test_row(palette: &ColorPalette) -> RowSnapshot {
        let mut row = blank_row(0, 1, palette);
        row.cells[0] = SmolStr::new_inline("x");
        row.attrs[0] = CellAttrs::BOLD;
        row
    }

    #[test]
    fn fractional_pitch_keeps_the_penultimate_background_inside_its_cell() {
        for cols in [7, 120, 200, 240] {
            let width = (cols * 8 + 12) as f32;
            let columns = (0.0, width / cols as f32, width);
            for col in 1..cols {
                assert_eq!(
                    background_edges(col - 1, columns).2,
                    background_edges(col, columns).0
                );
            }
            assert_eq!(background_edges(cols - 1, columns).2, width);
        }
    }

    #[test]
    fn selection_and_search_backgrounds_follow_window_opacity() {
        let snap = empty_snapshot(1, 1);
        let mut row = test_row(&snap.palette);
        for (selected, matched) in [(true, false), (false, true)] {
            row.selected = vec![selected];
            row.matched = vec![matched];
            let painted = resolve_painted_cell(&snap, &row, 0, 0, None, true);
            assert_eq!(painted.fill_bg.unwrap().resolve(123).alpha, 123);
        }
    }

    #[test]
    fn alpha_follows_sources_and_matching_rules_across_reverse_video() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b]21;1=#ff0000@0.5;visual_bell=green@0.5\x07\x1b[41mA\x1b[48;2;255;0;0mB\x1b[41;7mC");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.output_buffer();
        let cell = |col| resolve_painted_cell(snap, &snap.rows[0], 0, col, None, false);
        let fill = cell(0).fill_bg.unwrap();
        assert_eq!(
            background_paint(fill, 255, false),
            Srgba::new(128, 0, 0, 255)
        );
        assert_eq!(
            background_paint(fill, 255, true),
            Srgba::new(255, 0, 0, 128)
        );
        assert_eq!(background_paint(fill, 90, true), Srgba::new(255, 0, 0, 128));
        assert_eq!(cell(1).fill_bg.unwrap().resolve(255).alpha, 255);
        assert_eq!(cell(2).fg.alpha, 128);
        assert_eq!(bell_color(snap, 100), Srgba::new(0, 255, 0, 50));
        term.process(b"\x1b]21;transparent_background_color2=red@0\x07");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.output_buffer();
        for col in 0..2 {
            let cell = resolve_painted_cell(snap, &snap.rows[0], 0, col, None, true);
            assert_eq!(cell.fill_bg.unwrap().resolve(90).alpha, 0);
        }
    }

    #[test]
    fn alternate_lookup_table_recolors_default_cell_by_attrs() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 3);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(
            painted.base_fg,
            terminal41::dec_table_color(&snap.dec_color, 2)
        );
        assert_eq!(
            painted.fill_bg.map(BackgroundColor::rgb),
            Some(terminal41::dec_table_color(&snap.dec_color, 3))
        );
    }

    #[test]
    fn alternate_lookup_preserves_equal_direct_colors() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 3);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let mut row = direct_color_row(vec!["x".into()], snap.palette.fg, snap.palette.bg);
        row.attrs[0] = CellAttrs::BOLD;

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, true);
        assert_eq!(painted.base_fg, snap.palette.fg);
        assert_eq!(
            painted.fill_bg,
            Some(BackgroundColor::Window(snap.palette.bg))
        );
    }

    #[test]
    fn bold_high_index_collision_does_not_brighten() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let snap = test_snapshot(dec);
        let basic = terminal41::dec_table_color(&snap.dec_color, 1);
        let row = RowSnapshot {
            fg: vec![basic],
            fg_source: vec![ColorSource::Indexed(196)],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(painted.base_fg, basic);
    }

    #[test]
    fn alternate_background_is_not_treated_as_transparent_default() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 0);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, true);
        assert_eq!(
            painted.fill_bg,
            Some(BackgroundColor::Window(snap.palette.bg))
        );
    }

    #[test]
    fn mono_lookup_table_grayscales_colors() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_select_lookup_table(&mut dec, 0);
        let mut snap = test_snapshot(dec);
        std::sync::Arc::make_mut(&mut snap.palette).fg = Srgb::new(255, 0, 0);
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 255);
        let row = RowSnapshot {
            fg: vec![snap.palette.fg],
            bg: vec![snap.palette.bg],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(painted.base_fg.red, painted.base_fg.green);
        assert_eq!(painted.base_fg.green, painted.base_fg.blue);
        let fill = painted
            .fill_bg
            .expect("mono mode still fills the cell")
            .rgb();
        assert_eq!(fill.red, fill.green);
        assert_eq!(fill.green, fill.blue);
    }

    #[test]
    fn block_cursor_uses_configured_cursor_text_color() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let mut snap = test_snapshot(dec);
        std::sync::Arc::make_mut(&mut snap.palette).cursor_text = Some(Srgb::new(1, 2, 3));
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, Some((0, 0)), false);
        assert_eq!(painted.fg, Srgba::new(1, 2, 3, 255));
    }

    #[test]
    fn default_block_cursor_remains_visible_over_concealed_text() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process(b"\x1b[8mABC\x1b[0m\r");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let snap = output.output_buffer();
        let row = &snap.rows[0];
        assert_eq!(snap.cursor, Some((0, 0)));
        assert_eq!(snap.palette.cursor, None);
        assert_eq!(row.cells[0], "A");

        let painted = resolve_painted_cell(snap, row, 0, 0, snap.cursor, false);
        assert!(painted.fill_is_block_cursor);
        assert_eq!(
            painted.fill_bg.map(BackgroundColor::rgb),
            Some(snap.palette.fg)
        );
        assert_ne!(
            painted.fill_bg.map(BackgroundColor::rgb),
            Some(snap.palette.bg)
        );
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            assert_eq!(
                painted.fill_bg.map(|color| color.resolve(255)),
                bar_cursor_rect(snap, row, 0, shape, &layout, (0.0, 16.0)).map(|(_, color)| color)
            );
        }

        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let glyphs = crate::text::collect_row_glyphs(&mut fonts, snap, row, 3, false, false);
        assert!(glyphs.is_empty());
    }

    #[test]
    fn block_cursor_fills_both_cells_of_a_wide_glyph_from_either_column() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process("\u{ff2d}".as_bytes());
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let snap = output.output_buffer();
        let row = &snap.rows[0];
        assert!(row.cells[1].is_empty());
        for cursor_col in [0, 1] {
            for col in [0, 1] {
                assert!(
                    resolve_painted_cell(snap, row, 0, col, Some((0, cursor_col)), false)
                        .fill_is_block_cursor
                );
            }
            assert!(
                !resolve_painted_cell(snap, row, 0, 2, Some((0, cursor_col)), false)
                    .fill_is_block_cursor
            );
        }
    }

    #[test]
    fn row_block_cursor_covers_sized_text_from_its_last_column() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process(b"A\x1b]66;w=3;B\x07");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let snap = output.output_buffer();
        let row = &snap.rows[0];
        let cursor = Some((0, 3));

        assert_eq!(block_cursor_columns(row, 1, cursor), None);
        let columns = block_cursor_columns(row, 0, cursor);
        assert_eq!(columns, Some(1..4));
        for col in 0..5 {
            let painted = resolve_painted_row_cell(snap, row, col, columns.as_ref(), false);
            assert_eq!(painted.fill_is_block_cursor, (1..4).contains(&col));
        }
    }

    #[test]
    fn underline_cursor_spans_a_wide_glyph_from_either_column() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process("A\u{ff2d}".as_bytes());
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let snap = output.output_buffer();
        let row = &snap.rows[0];
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let shape = CursorShape::Underline;
        for cursor_col in [1, 2] {
            let column = text_cursor(snap, 0, cursor_col)
                .column_on_row(0, shape)
                .unwrap();
            let (rect, _) =
                bar_cursor_rect(snap, row, column, shape, &layout, (0.0, 16.0)).unwrap();
            assert_eq!(rect, [8.0, 14.0, 16.0, 2.0]);
        }
    }

    #[test]
    fn underline_cursor_anchors_to_the_wide_glyph_in_a_sparse_status_row() {
        use terminal41::test_support::TestTerm;

        let mut terminal = TestTerm::new(8, 4, 10, 16, 8);
        terminal.process("\x1b[2$~\x1b[1$}A\u{ff2d}\x1b[3G".as_bytes());
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let mut snap = (**output.output_buffer()).clone();
        let (row, col) = snap.cursor.unwrap();
        assert_eq!(snap.status_line_row, Some(row));
        assert_eq!(col, 2);
        snap.rows.retain(|snap_row| snap_row.screen_row == row);

        let cursor = text_cursor(&snap, row, col);

        assert_eq!(cursor.column_on_row(row, CursorShape::Underline), Some(1));
        assert_eq!(cursor.width, 2);
    }

    #[test]
    fn visible_row_cols_clamps_to_short_row_data() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let mut snap = test_snapshot(dec);
        snap.viewport_cols = 2;
        let row = test_row(&snap.palette);

        assert_eq!(visible_row_cols(&snap, &row), 1);
    }
}
