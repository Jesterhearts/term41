use std::ops::Range;
use std::ops::RangeBounds;

use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;

use crate::TextSize;
use crate::TextSlice;
use crate::color::ColorSource;
use crate::color::PenState;
use crate::screen::hyperlink::HyperlinkId;
use crate::screen::placement::screen_images::PlaceholderRowCache;

/// Inline SmolStr for the default blank cell. Cheap to clone.
pub(crate) const fn blank_cell() -> SmolStr {
    SmolStr::new_inline(" ")
}

pub(crate) const fn continuation_cell() -> SmolStr {
    SmolStr::new_inline("")
}

/// DEC line rendering attribute. Set by ESC#3 (DECDHL top), ESC#4 (DECDHL
/// bottom), ESC#5 (DECSWL, normal single-width), and ESC#6 (DECDWL,
/// double-width). Applies to the whole row; per-cell attrs are separate.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LineAttr {
    /// Normal single-width, single-height row.
    #[default]
    Normal,
    /// Double-width row.
    DoubleWidth,
    /// Top half of a double-height row pair.
    DoubleHeightTop,
    /// Bottom half of a double-height row pair.
    DoubleHeightBottom,
}

impl LineAttr {
    /// Number of writable cells for a grid of this width.
    pub fn display_cols(
        self,
        grid_cols: u32,
    ) -> u32 {
        (grid_cols / u32::from(self.text_layout().0.columns_per_cell())).max(1)
    }

    /// DEC rows have independent text, even when they show opposite halves
    /// of the same double-height line.
    pub fn text_layout(self) -> (TextSize, u8) {
        match self {
            Self::Normal => (TextSize::integral(1, 1), 0),
            Self::DoubleWidth => (TextSize::integral(2, 1), 0),
            Self::DoubleHeightTop => (TextSize::integral(2, 2), 0),
            Self::DoubleHeightBottom => (TextSize::integral(2, 2), 1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum CellSpace {
    Ordinary,
    /// An explicitly printed space stays in copied text and reflow.
    Printed,
    Erased,
    /// Padding can carry paint, but it does not reflow as text.
    ResizePadding,
}

impl CellSpace {
    pub(crate) fn from_printed_space(printed: bool) -> Self {
        if printed {
            Self::Printed
        } else {
            Self::Ordinary
        }
    }
}

/// Trust established by the shell hook at command start. Only a verified
/// completion can supply the status displayed in the gutter.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AuthenticatedPrompt {
    pub id: u64,
    pub exit_status: Option<i32>,
}

/// A terminal row with separate storage for text and cell metadata.
/// Each cell holds a grapheme cluster or the text anchored by an explicit
/// OSC 66 block. Combining marks are stored alongside their base character.
#[derive(Debug, Default, Clone)]
pub struct Row {
    /// Mixed or newly constructed rows use zero. After a palette change
    /// only a full remap can certify all cells against the current palette.
    pub(crate) palette_generation: u64,
    /// Grapheme cluster stored in each cell.
    pub(crate) cells: Vec<SmolStr>,
    pub(crate) meta: Vec<CellMeta>,
    /// True if this row continues into the next row (soft wrap).
    pub wrapped: bool,
    /// End of the logical text when wrapping before a block that did not fit.
    pub(crate) wrap_end: Option<usize>,
    pub(crate) marks: RowMarks,
    /// DEC double-width / double-height attribute for this row. Set by ESC#3
    /// (DECDHL top half), ESC#4 (DECDHL bottom half), ESC#5 (DECSWL, reset
    /// to normal), and ESC#6 (DECDWL, double-width single-height). Cleared
    /// to `Normal` on a full-row wipe (`clear()`).
    pub line_attr: LineAttr,
    /// Whether this row may contain wide-cell continuation markers. ASCII-only
    /// rows keep this false so overwrites can skip per-cell grapheme cleanup.
    pub(crate) has_wide_cells: bool,
    /// The anchor in a one-column row still needs its second cell on growth.
    pub(crate) clipped_wide: bool,
    /// Only rows that may contain a Kitty placeholder allocate a cache.
    pub(crate) placeholder_cache: Option<Box<PlaceholderRowCache>>,
    /// Sorted, non-overlapping block slices. Only the anchor row stores
    /// the block's text in `cells`, so text extraction emits it once.
    pub(crate) sized_text: Vec<TextSlice>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RowMarks {
    /// OSC 133 `A` was emitted on this row - shell prompt starts here.
    /// Only set on the head of a logical line (the non-continuation row), so
    /// reflow naturally keeps the mark with its prompt.
    pub prompt_start: bool,
    /// OSC 1337 SetMark is independent of command boundaries.
    pub(crate) bookmark: bool,
    /// Authentication at command start belongs to this prompt even after
    /// archival.
    pub(crate) authenticated_prompt: Option<AuthenticatedPrompt>,
    /// Column where OSC 133 `B` was emitted on this row - command text starts
    /// here. Kept on the row so completed command blocks can still select the
    /// command without including the prompt after active metadata rotates.
    pub command_start_col: Option<u32>,
    /// OSC 133 `C` was emitted on this row - command output starts here.
    /// Reflow keeps this point with its rendered column when rows split or
    /// merge.
    pub output_start: bool,
    /// Column where OSC 133 `C` was emitted on this row.
    pub output_start_col: Option<u32>,
    /// Exit status of the command whose prompt begins on this row, set when
    /// an OSC 133 `D` arrives and can be resolved back to the matching
    /// prompt. `None` when the command is still running, had no
    /// shell-integration `D`, or when `D` arrived after the prompt row
    /// scrolled out of history.
    pub exit_status: Option<i32>,
}

impl RowMarks {
    pub(super) fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    pub(super) fn split_at(
        &mut self,
        overflow: &mut Self,
        split: u32,
    ) {
        if let Some(col) = self.command_start_col.filter(|&col| col >= split) {
            self.command_start_col = None;
            overflow.command_start_col = Some(col - split);
        }
        let output = self.output_start_col.unwrap_or(0);
        if self.output_start && output >= split {
            self.output_start = false;
            self.output_start_col = None;
            overflow.output_start = true;
            overflow.output_start_col = Some(output - split);
        }
    }

    pub(super) fn move_line_anchors(
        &mut self,
        destination: &mut Self,
    ) {
        destination.bookmark |= std::mem::take(&mut self.bookmark);
        if std::mem::take(&mut self.prompt_start) {
            destination.prompt_start = true;
            destination.authenticated_prompt = self.authenticated_prompt.take();
            destination.exit_status = self.exit_status.take();
        }
    }

    pub(super) fn move_range(
        &mut self,
        destination: &mut Self,
        source: Range<usize>,
        dest_start: usize,
        consumed: bool,
    ) {
        if source.start == 0 && (!source.is_empty() || consumed) {
            self.move_line_anchors(destination);
        }
        let map = |col: u32| {
            let col = col as usize;
            // A marker in discarded padding stays at the end of the copied row.
            (col >= source.start && (col < source.end || consumed))
                .then(|| (dest_start + col.min(source.end) - source.start) as u32)
        };
        if let Some(col) = self.command_start_col.and_then(map) {
            self.command_start_col = None;
            destination.command_start_col = Some(col);
        }
        if self.output_start
            && let Some(col) = map(self.output_start_col.unwrap_or(0))
        {
            self.output_start = false;
            self.output_start_col = None;
            destination.output_start = true;
            destination.output_start_col = Some(col);
        }
    }

    pub(super) fn shift_left(
        &mut self,
        amount: usize,
    ) {
        if amount != 0 {
            self.command_start_col = self
                .command_start_col
                .and_then(|col| col.checked_sub(amount as u32));
            if self.output_start {
                self.output_start_col = self
                    .output_start_col
                    .unwrap_or(0)
                    .checked_sub(amount as u32);
                self.output_start = self.output_start_col.is_some();
            }
        }
    }

    fn clear_shell_marks(&mut self) {
        *self = Self {
            bookmark: self.bookmark,
            ..Self::default()
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMeta {
    pub attrs: CellAttrs,
    pub fg: Srgb<u8>,
    pub bg: Srgb<u8>,
    pub underline_color: Option<Srgb<u8>>,
    pub link: Option<HyperlinkId>,
    // Three 10-bit color sources leave two bits for printed and erased spaces.
    sources_and_space: u32,
}

const COLOR_SOURCE_MASK: u32 = 0x3ff;
const BG_SOURCE_SHIFT: u32 = 10;
const UNDERLINE_SOURCE_SHIFT: u32 = 20;
const CELL_SPACE_SHIFT: u32 = 30;

fn encode_color_source(source: ColorSource) -> u32 {
    match source {
        ColorSource::Indexed(index) => u32::from(index),
        ColorSource::Dec(index) => 0x100 | u32::from(index),
        ColorSource::Default => 0x200,
        ColorSource::Direct => 0x300,
    }
}

fn decode_color_source(bits: u32) -> ColorSource {
    match (bits & COLOR_SOURCE_MASK) >> 8 {
        0 => ColorSource::Indexed(bits as u8),
        1 => ColorSource::Dec(bits as u8),
        2 => ColorSource::Default,
        _ => ColorSource::Direct,
    }
}

impl CellMeta {
    pub(crate) fn from_pen(
        pen: PenState,
        link: Option<HyperlinkId>,
    ) -> Self {
        Self {
            attrs: pen.attrs,
            fg: pen.fg,
            bg: pen.bg,
            underline_color: pen.underline_color,
            link,
            sources_and_space: encode_color_source(pen.fg_index)
                | (encode_color_source(pen.bg_index) << BG_SOURCE_SHIFT)
                | (encode_color_source(pen.underline_index) << UNDERLINE_SOURCE_SHIFT),
        }
    }

    pub fn fg_index(&self) -> ColorSource {
        decode_color_source(self.sources_and_space)
    }

    pub fn bg_index(&self) -> ColorSource {
        decode_color_source(self.sources_and_space >> BG_SOURCE_SHIFT)
    }

    pub fn underline_index(&self) -> ColorSource {
        decode_color_source(self.sources_and_space >> UNDERLINE_SOURCE_SHIFT)
    }

    pub(crate) fn space(&self) -> CellSpace {
        match self.sources_and_space >> CELL_SPACE_SHIFT {
            0 => CellSpace::Ordinary,
            1 => CellSpace::Printed,
            2 => CellSpace::Erased,
            _ => CellSpace::ResizePadding,
        }
    }

    #[inline]
    pub(crate) fn set_space(
        &mut self,
        space: CellSpace,
    ) {
        self.sources_and_space =
            (self.sources_and_space & (u32::MAX >> 2)) | ((space as u32) << CELL_SPACE_SHIFT);
    }

    pub(crate) fn with_space(
        mut self,
        space: CellSpace,
    ) -> Self {
        self.set_space(space);
        self
    }

    pub(crate) fn blank(
        fg: Srgb<u8>,
        fg_index: ColorSource,
        bg: Srgb<u8>,
        bg_index: ColorSource,
        space: CellSpace,
    ) -> Self {
        Self::from_pen(
            PenState {
                fg,
                fg_index,
                bg,
                bg_index,
                attrs: CellAttrs::empty(),
                underline_color: None,
                underline_index: ColorSource::Direct,
            },
            None,
        )
        .with_space(space)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RowSpaces<'a> {
    Live(&'a [CellMeta]),
    Captured(&'a [CellSpace]),
}

impl RowSpaces<'_> {
    fn at(
        self,
        col: usize,
    ) -> CellSpace {
        match self {
            Self::Live(meta) => meta[col].space(),
            Self::Captured(spaces) => spaces[col],
        }
    }
}

/// The text and layout of either a live or a presented row.
#[derive(Clone, Copy)]
pub(crate) struct RowText<'a> {
    pub(crate) cells: &'a [SmolStr],
    pub(crate) spaces: RowSpaces<'a>,
    pub(crate) line_attr: LineAttr,
    pub(crate) sized_text: &'a [TextSlice],
    pub(crate) wrapped: bool,
    pub(crate) wrap_end: Option<usize>,
}

impl RowText<'_> {
    pub(crate) fn text_hit(
        &self,
        physical_col: u32,
    ) -> (u8, u32) {
        let col = physical_col / u32::from(self.line_attr.text_layout().0.columns_per_cell());
        self.logical_text_hit(col)
    }

    pub(crate) fn logical_text_hit(
        &self,
        col: u32,
    ) -> (u8, u32) {
        TextSlice::at(self.sized_text, col as usize).map_or_else(
            || (0, self.grapheme_start(col as usize) as u32),
            |slice| (slice.row_offset, slice.col as u32),
        )
    }

    pub(crate) fn grapheme_start(
        &self,
        col: usize,
    ) -> usize {
        if col > 0 && is_wide_anchor_at(self.cells, col - 1) {
            col - 1
        } else {
            col
        }
    }

    fn printed_text_end(
        &self,
        columns: std::ops::Range<usize>,
    ) -> usize {
        let text_end = columns
            .clone()
            .rev()
            .find(|&col| self.spaces.at(col) == CellSpace::Printed || self.cells[col] != " ")
            .map_or(columns.start, |col| col + 1);
        self.sized_text
            .iter()
            .filter(|slice| slice.row_offset == 0 && slice.intersects(&columns))
            .map(|slice| slice.columns().end.min(columns.end))
            .fold(text_end, usize::max)
    }

    pub(crate) fn wrapped_text_limit(&self) -> usize {
        if self.wrapped {
            self.wrap_end
                .unwrap_or(self.cells.len())
                .min(self.cells.len())
        } else {
            self.cells.len()
        }
    }

    fn text_slice(
        &self,
        mut columns: std::ops::Range<usize>,
        trim: bool,
    ) -> &[SmolStr] {
        let len = self.cells.len() as u32;
        let cols = self.line_attr.display_cols(len).min(len) as usize;
        columns.end = columns.end.min(cols);
        if columns.start >= columns.end {
            return &[];
        }
        let end = if trim {
            self.printed_text_end(columns.clone())
        } else {
            columns.end
        };
        &self.cells[columns.start..end]
    }

    pub(crate) fn text_byte_len(
        &self,
        columns: std::ops::Range<usize>,
        trim: bool,
    ) -> usize {
        self.text_slice(columns, trim)
            .iter()
            .fold(0usize, |acc, cell| {
                acc.saturating_add(font41::drcs_cell_text(cell).len())
            })
    }

    pub(crate) fn append_text(
        &self,
        output: &mut String,
        columns: std::ops::Range<usize>,
        trim: bool,
    ) {
        for cell in self.text_slice(columns, trim) {
            output.push_str(font41::drcs_cell_text(cell));
        }
    }
}

fn is_wide_anchor_at(
    cells: &[SmolStr],
    col: usize,
) -> bool {
    let Some(anchor) = cells.get(col) else {
        return false;
    };
    let Some(right) = cells.get(col + 1) else {
        return false;
    };
    let anchor = anchor.as_str();
    !anchor.is_empty() && anchor != " " && right.is_empty()
}

impl Row {
    pub(crate) fn may_have_kitty_placeholder(&self) -> bool {
        self.placeholder_cache.is_some()
    }

    pub(crate) fn note_kitty_placeholder(&mut self) {
        self.placeholder_cache.get_or_insert_with(Box::default);
    }

    /// Invalidate before editing the text, foreground, or underline color.
    #[inline]
    pub(crate) fn invalidate_kitty_placeholders(&mut self) {
        if let Some(cache) = &mut self.placeholder_cache {
            cache.invalidate();
        }
    }

    pub fn sized_text(&self) -> &[TextSlice] {
        &self.sized_text
    }

    pub fn sized_text_at(
        &self,
        col: usize,
    ) -> Option<&TextSlice> {
        TextSlice::at(&self.sized_text, col)
    }

    pub(crate) fn insert_text_slice(
        &mut self,
        slice: TextSlice,
    ) {
        let index = self
            .sized_text
            .partition_point(|other| other.col < slice.col);
        self.sized_text.insert(index, slice);
    }

    pub(crate) fn block_boundary(
        &self,
        col: usize,
    ) -> usize {
        if let Some(slice) = self.sized_text_at(col) {
            return slice.col;
        }
        self.grapheme_span_at(col).map_or(col, |span| span.start)
    }

    /// Map a physical grid column to the text's logical column and the
    /// number of rows back to its anchor.
    pub(crate) fn text_hit(
        &self,
        physical_col: u32,
    ) -> (u8, u32) {
        self.text().text_hit(physical_col)
    }

    pub(crate) fn grapheme_start(
        &self,
        col: usize,
    ) -> usize {
        self.text().grapheme_start(col)
    }

    /// Cell clusters and parallel attributes always have the same length.
    pub fn cells(&self) -> &[SmolStr] {
        &self.cells
    }

    /// Cell metadata in the same column order as `cells()`.
    pub fn cell_metadata(&self) -> &[CellMeta] {
        &self.meta
    }
}

impl Row {
    /// Create a blank row of `cols` cells using the provided default colors.
    pub fn new(
        cols: u32,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) -> Self {
        Self::new_styled(cols, fg, ColorSource::Default, bg, ColorSource::Default)
    }

    pub(crate) fn new_styled(
        cols: u32,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) -> Self {
        let n = cols as usize;
        Self {
            palette_generation: 0,
            cells: vec![blank_cell(); n],
            meta: vec![CellMeta::blank(fg, fg_source, bg, bg_source, CellSpace::Erased); n],
            wrapped: false,
            marks: RowMarks::default(),
            line_attr: LineAttr::Normal,
            sized_text: Vec::new(),
            wrap_end: None,
            has_wide_cells: false,
            clipped_wide: false,
            placeholder_cache: None,
        }
    }

    pub(crate) fn len(&self) -> u32 {
        self.cells.len() as u32
    }

    pub(crate) fn content_len(&self) -> u32 {
        if self.wrapped {
            self.wrap_end.map_or(self.len(), |end| end as u32)
        } else {
            let text_end = self
                .cells
                .iter()
                .rposition(|c| c != " ")
                .map_or(0, |p| p + 1);
            self.sized_text
                .iter()
                .map(|slice| slice.columns().end)
                .fold(text_end, usize::max) as u32
        }
    }

    pub(crate) fn has_visible_paint(&self) -> bool {
        let decoration = CellAttrs::REVERSE
            | CellAttrs::UNDERLINE_MASK
            | CellAttrs::STRIKETHROUGH
            | CellAttrs::OVERLINE;
        self.meta.iter().any(|cell| {
            cell.space() != CellSpace::ResizePadding
                && (cell.bg_index() != ColorSource::Default || cell.attrs.intersects(decoration))
        })
    }

    pub(crate) fn reflow_len(&self) -> usize {
        let content = self.printed_len();
        if self.wrapped {
            return content;
        }
        self.unwrapped_reflow_len(content)
    }

    pub(super) fn extend_wrap_end(
        &mut self,
        end: usize,
    ) {
        if let Some(wrap_end) = &mut self.wrap_end {
            *wrap_end = (*wrap_end).max(end);
        }
    }

    pub(crate) fn unwrapped_reflow_len(
        &self,
        content: usize,
    ) -> usize {
        let printed = self.extend_through_printed_spaces(content);
        (printed..self.cells.len())
            .rev()
            .find(|&col| {
                self.meta[col].space() == CellSpace::Ordinary
                    && (self.meta[col].fg_index() != ColorSource::Default
                        || self.meta[col].bg_index() != ColorSource::Default
                        || !self.meta[col].attrs.is_empty()
                        || self.meta[col].underline_color.is_some()
                        || self.meta[col].link.is_some())
            })
            .map_or(printed, |col| col + 1)
    }

    pub(crate) fn printed_len(&self) -> usize {
        let content = self.content_len() as usize;
        if self.wrapped {
            return content;
        }
        self.extend_through_printed_spaces(content)
    }

    pub(super) fn printed_len_in(
        &self,
        range: std::ops::Range<usize>,
    ) -> usize {
        self.cells[range.clone()]
            .iter()
            .zip(&self.meta[range])
            .rposition(|(cell, meta)| cell != " " || meta.space() == CellSpace::Printed)
            .map_or(0, |col| col + 1)
    }

    pub(super) fn extend_through_printed_spaces(
        &self,
        content: usize,
    ) -> usize {
        self.meta[content..]
            .iter()
            .rposition(|meta| meta.space() == CellSpace::Printed)
            .map_or(content, |col| content + col + 1)
    }

    /// Exclusive end of text within an accessible cell range. Interior blanks
    /// keep their positions; only trailing unprinted padding is dropped.
    pub(crate) fn printed_text_end(
        &self,
        columns: std::ops::Range<usize>,
    ) -> usize {
        self.text().printed_text_end(columns)
    }

    pub(crate) fn wrapped_text_limit(&self) -> usize {
        self.text().wrapped_text_limit()
    }

    pub(crate) fn append_text(
        &self,
        output: &mut String,
        columns: std::ops::Range<usize>,
        trim: bool,
    ) {
        self.text().append_text(output, columns, trim);
    }

    pub(crate) fn text(&self) -> RowText<'_> {
        RowText {
            cells: &self.cells,
            spaces: RowSpaces::Live(&self.meta),
            line_attr: self.line_attr,
            sized_text: &self.sized_text,
            wrapped: self.wrapped,
            wrap_end: self.wrap_end,
        }
    }

    pub(crate) fn shift_cells(
        &mut self,
        affected: std::ops::Range<usize>,
        source: std::ops::Range<usize>,
        dest: usize,
        fg: (Srgb<u8>, ColorSource),
        bg: (Srgb<u8>, ColorSource),
    ) {
        for cut in [affected.start, affected.end, source.start, source.end] {
            self.erase_wide_at_cut(cut, fg.0, fg.1, bg.0, bg.1);
        }
        let moved_end = dest + source.len();
        self.copy_within(source, dest);
        for range in [affected.start..dest, moved_end..affected.end] {
            self.clear_expanded_range(range, fg.0, fg.1, bg.0, bg.1);
        }
        if let Some(end) = &mut self.wrap_end
            && let Some(col) = (dest.max(*end)..moved_end)
                .rev()
                .find(|&col| self.cells[col] != " " || self.meta[col].space() == CellSpace::Printed)
        {
            *end = col + 1;
        }
    }

    #[cfg(test)]
    pub(crate) fn resize(
        &mut self,
        new_len: u32,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) {
        self.resize_styled(new_len, fg, ColorSource::Default, bg, ColorSource::Default);
    }

    pub(crate) fn resize_styled(
        &mut self,
        new_len: u32,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        if new_len == 1 && self.len() > 1 {
            self.clipped_wide = self.is_wide_anchor_at(0);
        }
        let new_len = new_len as usize;
        self.invalidate_kitty_placeholders();
        self.cells.resize(new_len, blank_cell());
        self.meta.resize(
            new_len,
            CellMeta::blank(fg, fg_source, bg, bg_source, CellSpace::ResizePadding),
        );
        if new_len > 1 && std::mem::take(&mut self.clipped_wide) {
            self.copy_within(0..1, 1);
            self.cells[1] = continuation_cell();
            self.has_wide_cells = true;
            if self.wrapped && self.wrap_end.is_none_or(|end| end == 1) {
                self.wrap_end = Some(2);
            }
            for marker in [
                &mut self.marks.command_start_col,
                &mut self.marks.output_start_col,
            ] {
                if *marker == Some(1) {
                    *marker = Some(2);
                }
            }
        }
    }

    pub(crate) fn truncate(
        &mut self,
        new_len: u32,
    ) {
        if new_len == 1 && self.len() > 1 {
            self.clipped_wide = self.is_wide_anchor_at(0);
        }
        let new_len = new_len as usize;
        self.invalidate_kitty_placeholders();
        self.cells.truncate(new_len);
        self.meta.truncate(new_len);
    }

    pub(crate) fn clear(
        &mut self,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) {
        self.clear_styled(fg, ColorSource::Default, bg, ColorSource::Default);
    }

    pub(crate) fn clear_styled(
        &mut self,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        self.clear_cells_styled(fg, fg_source, bg, bg_source);
        self.marks.bookmark = false;
        self.clear_shell_marks();
    }

    pub(crate) fn clear_cells_styled(
        &mut self,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        self.sized_text.clear();
        self.wrap_end = None;
        self.clear_expanded_range(0..self.cells.len(), fg, fg_source, bg, bg_source);
        self.has_wide_cells = false;
        self.placeholder_cache = None;
    }

    /// A missing verified finish leaves a hooked command's outcome unknown.
    pub(crate) fn command_exit_status(&self) -> Option<i32> {
        self.marks
            .authenticated_prompt
            .map_or(self.marks.exit_status, |prompt| prompt.exit_status)
    }

    pub(crate) fn clear_shell_marks(&mut self) {
        self.marks.clear_shell_marks();
    }

    /// Keep the cell arrays intact. The caller must replace every cell and
    /// style before returning this row to the grid.
    pub(crate) fn reset_for_overwrite(&mut self) {
        self.placeholder_cache = None;
        self.has_wide_cells = false;
        self.clipped_wide = false;
        self.sized_text.clear();
        self.marks.bookmark = false;
        self.clear_shell_marks();
        self.reset_line_layout();
    }

    /// Reuse the row's allocations for a blank row at the current width.
    pub(crate) fn reset_for_reuse(
        &mut self,
        cols: u32,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        let n = cols as usize;
        if self.cells.len() != n {
            self.resize_styled(cols, fg, fg_source, bg, bg_source);
        }
        self.reset_for_overwrite();
        self.clear_expanded_range(0..n, fg, fg_source, bg, bg_source);
    }

    pub(crate) fn reset_line_layout(&mut self) {
        self.wrapped = false;
        self.wrap_end = None;
        self.line_attr = LineAttr::Normal;
    }

    #[cfg(test)]
    pub(crate) fn clear_range(
        &mut self,
        range: std::ops::Range<usize>,
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) {
        self.clear_range_styled(range, fg, ColorSource::Default, bg, ColorSource::Default);
    }

    pub(crate) fn clear_range_styled(
        &mut self,
        range: std::ops::Range<usize>,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        let range = self.expand_grapheme_erase_range(range);
        if range.is_empty() {
            return;
        }
        self.clear_expanded_range(range, fg, fg_source, bg, bg_source);
    }

    pub(crate) fn erase_wide_at_cut(
        &mut self,
        col: usize,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        if let Some(span) = self.grapheme_span_at(col)
            && span.start < col
        {
            self.clear_expanded_range(span, fg, fg_source, bg, bg_source);
        }
    }

    pub(crate) fn clear_expanded_range(
        &mut self,
        range: std::ops::Range<usize>,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        self.invalidate_kitty_placeholders();
        if range.contains(&0) {
            self.clipped_wide = false;
        }
        self.cells[range.clone()].fill(blank_cell());
        self.meta[range].fill(CellMeta::blank(
            fg,
            fg_source,
            bg,
            bg_source,
            CellSpace::Erased,
        ));
    }

    /// Selective clear: erase only cells whose `PROTECTED` bit is *not* set.
    /// Used by DECSED (`CSI ? J`) and DECSEL (`CSI ? K`).
    pub(crate) fn clear_range_selective_styled(
        &mut self,
        range: std::ops::Range<usize>,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        let range = self.expand_grapheme_erase_range(range);
        self.invalidate_kitty_placeholders();
        for i in range {
            if !self.meta[i].attrs.contains(CellAttrs::PROTECTED) {
                if i == 0 {
                    self.clipped_wide = false;
                }
                self.cells[i] = blank_cell();
                self.meta[i] = CellMeta::blank(fg, fg_source, bg, bg_source, CellSpace::Erased);
            }
        }
    }

    /// Selective full-row clear: like [`clear`] but skips protected cells
    /// and preserves semantic marks (since partial content may survive).
    pub(crate) fn clear_selective_styled(
        &mut self,
        fg: Srgb<u8>,
        fg_source: ColorSource,
        bg: Srgb<u8>,
        bg_source: ColorSource,
    ) {
        self.clear_range_selective_styled(0..self.cells.len(), fg, fg_source, bg, bg_source);
    }

    pub(super) fn expand_grapheme_erase_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> std::ops::Range<usize> {
        let mut start = range.start.min(self.cells.len());
        let mut end = range.end.min(self.cells.len());
        if start >= end {
            return start..start;
        }

        loop {
            let expanded_start = self
                .grapheme_span_at(start)
                .map_or(start, |span| span.start.min(start));
            let expanded_end = self
                .grapheme_span_at(end - 1)
                .map_or(end, |span| span.end.max(end));
            if expanded_start == start && expanded_end == end {
                break;
            }
            start = expanded_start;
            end = expanded_end.min(self.cells.len());
        }

        start..end
    }

    pub(super) fn grapheme_span_at(
        &self,
        col: usize,
    ) -> Option<std::ops::Range<usize>> {
        if col >= self.cells.len() {
            return None;
        }

        if self.is_wide_anchor_at(col) {
            return Some(col..(col + 2).min(self.cells.len()));
        }

        if col > 0 && self.cells[col].is_empty() && self.is_wide_anchor_at(col - 1) {
            return Some((col - 1)..(col + 1).min(self.cells.len()));
        }

        None
    }

    fn is_wide_anchor_at(
        &self,
        col: usize,
    ) -> bool {
        is_wide_anchor_at(&self.cells, col)
    }

    pub(crate) fn copy_within<R>(
        &mut self,
        src: R,
        dest: usize,
    ) where
        R: RangeBounds<usize>,
    {
        self.invalidate_kitty_placeholders();
        // SmolStr isn't Copy, so copy_within isn't available - use a manual
        // forward/backward clone loop to handle overlapping ranges.
        let (start, end) = range_bounds(src, self.cells.len());
        let count = end - start;
        if dest <= start {
            for i in 0..count {
                self.cells[dest + i] = self.cells[start + i].clone();
            }
        } else {
            for i in (0..count).rev() {
                self.cells[dest + i] = self.cells[start + i].clone();
            }
        }
        self.meta.copy_within(start..end, dest);
    }

    /// Copy an exact stored range, including any complete block slices.
    /// Lower slices can extend past the end of their row's own text.
    pub(super) fn copy_cells_from(
        &mut self,
        other: &Self,
        src: std::ops::Range<usize>,
        dest_offset: usize,
    ) {
        if dest_offset == 0 && !src.is_empty() {
            // Multiline reflow can copy only the anchor into a one-column
            // row. Keep enough information to restore its continuation.
            self.clipped_wide = self.cells.len() == 1
                && ((src.start == 0 && other.clipped_wide)
                    || (other.is_wide_anchor_at(src.start)
                        && other.sized_text_at(src.start).is_none()));
        }
        self.copy_cell_storage(other, src.clone(), dest_offset);
        let first = other
            .sized_text
            .partition_point(|slice| slice.col < src.start);
        for slice in other.sized_text[first..]
            .iter()
            .take_while(|slice| slice.columns().end <= src.end)
        {
            let mut slice = slice.clone();
            slice.col = dest_offset + (slice.col - src.start);
            self.insert_text_slice(slice);
        }
    }

    /// Snapshot a column slice [left, right_excl) into a new Row for DECCRA.
    /// The returned Row is as wide as the slice; semantic flags are not copied.
    pub(crate) fn snap_range(
        &self,
        left: usize,
        right_excl: usize,
    ) -> Self {
        let right_excl = right_excl.min(self.cells.len());

        Self {
            palette_generation: self.palette_generation,
            cells: self.cells[left..right_excl].to_vec(),
            meta: self.meta[left..right_excl].to_vec(),
            wrapped: false,
            marks: RowMarks::default(),
            line_attr: LineAttr::Normal,
            sized_text: Vec::new(),
            wrap_end: None,
            has_wide_cells: cells_contain_wide(&self.cells[left..right_excl]),
            clipped_wide: left == 0 && right_excl == 1 && self.clipped_wide,
            placeholder_cache: self.placeholder_cache.clone(),
        }
    }

    /// Write a snapshot row (from `snap_range`) into this row starting at
    /// `dst_start`. Columns outside [dst_start, dst_start+snap.len()) are
    /// left untouched.
    pub(crate) fn paste_range(
        &mut self,
        snap: &Self,
        dst_start: usize,
        copy_len: usize,
    ) {
        if copy_len == 0 {
            return;
        }
        if dst_start == 0 {
            self.clipped_wide = self.len() == 1 && snap.clipped_wide;
        }
        self.copy_cell_storage(snap, 0..copy_len, dst_start);
    }

    fn copy_cell_storage(
        &mut self,
        other: &Self,
        src: Range<usize>,
        dest_offset: usize,
    ) {
        let dest = dest_offset..dest_offset + src.len();
        self.cells[dest.clone()].clone_from_slice(&other.cells[src.clone()]);
        self.meta[dest].copy_from_slice(&other.meta[src.clone()]);
        if self.palette_generation != other.palette_generation {
            self.palette_generation = 0;
        }
        self.has_wide_cells |= cells_contain_wide(&other.cells[src]);
        if other.may_have_kitty_placeholder() {
            self.note_kitty_placeholder();
        }
        self.invalidate_kitty_placeholders();
    }

    /// Apply SGR attribute parameters to every cell in [left, right_excl).
    /// Used by DECCARA. VT420 recognizes only bold, underline, blink, and
    /// reverse-image toggles here; the rest are ignored.
    pub(crate) fn apply_attrs_in_range(
        &mut self,
        left: usize,
        right_excl: usize,
        sgr_params: &[u16],
    ) {
        let right_excl = right_excl.min(self.cells.len());
        if left >= right_excl {
            return;
        }
        for c in left..right_excl {
            self.apply_attrs_at(c, sgr_params);
        }
    }

    pub(crate) fn apply_attrs_at(
        &mut self,
        col: usize,
        sgr_params: &[u16],
    ) {
        let previous = self.meta[col].attrs;
        for &p in sgr_params {
            match p {
                0 => {
                    self.meta[col]
                        .attrs
                        .remove(CellAttrs::BOLD | CellAttrs::BLINK | CellAttrs::REVERSE);
                }
                1 => self.meta[col].attrs.insert(CellAttrs::BOLD),
                4 => self.meta[col].attrs.insert(CellAttrs::SINGLE_UNDERLINE),
                5 => self.meta[col].attrs.insert(CellAttrs::BLINK),
                7 => self.meta[col].attrs.insert(CellAttrs::REVERSE),
                22 => self.meta[col].attrs.remove(CellAttrs::BOLD),
                24 => self.meta[col].attrs.remove(CellAttrs::SINGLE_UNDERLINE),
                25 => self.meta[col].attrs.remove(CellAttrs::BLINK),
                27 => self.meta[col].attrs.remove(CellAttrs::REVERSE),
                _ => {}
            }
        }
        if self.meta[col].attrs != previous
            && matches!(
                self.meta[col].space(),
                CellSpace::Erased | CellSpace::ResizePadding
            )
        {
            self.meta[col].set_space(CellSpace::Ordinary);
        }
    }

    /// Toggle (XOR) SGR attributes in [left, right_excl). Used by DECRARA.
    /// Underline is toggled between None and Single (it is an enum, not a
    /// bitflag, so it must be handled separately).
    pub(crate) fn toggle_attrs_in_range(
        &mut self,
        left: usize,
        right_excl: usize,
        sgr_params: &[u16],
    ) {
        let right_excl = right_excl.min(self.cells.len());
        if left >= right_excl {
            return;
        }
        for c in left..right_excl {
            self.toggle_attrs_at(c, sgr_params);
        }
    }

    pub(crate) fn toggle_attrs_at(
        &mut self,
        col: usize,
        sgr_params: &[u16],
    ) {
        let mut flags = CellAttrs::empty();
        let mut toggle_ul = false;
        if sgr_params.is_empty() || sgr_params.contains(&0) {
            flags |= CellAttrs::BOLD | CellAttrs::REVERSE | CellAttrs::BLINK;
            toggle_ul = true;
        }
        for &p in sgr_params {
            match p {
                1 => flags |= CellAttrs::BOLD,
                4 => toggle_ul = true,
                5 => flags |= CellAttrs::BLINK,
                7 => flags |= CellAttrs::REVERSE,
                _ => {}
            }
        }
        if flags.is_empty() && !toggle_ul {
            return;
        }
        if matches!(
            self.meta[col].space(),
            CellSpace::Erased | CellSpace::ResizePadding
        ) {
            self.meta[col].set_space(CellSpace::Ordinary);
        }
        self.meta[col].attrs ^= flags;
        if toggle_ul {
            let sel = self.meta[col].attrs & CellAttrs::UNDERLINE_MASK;
            self.meta[col].attrs &= !CellAttrs::UNDERLINE_MASK;
            self.meta[col].attrs |= if sel.is_empty() {
                CellAttrs::SINGLE_UNDERLINE
            } else {
                CellAttrs::empty()
            };
        }
    }
}

pub(crate) fn cells_contain_wide(cells: &[SmolStr]) -> bool {
    cells.iter().any(|cell| cell.is_empty())
}

fn range_bounds<R: RangeBounds<usize>>(
    range: R,
    len: usize,
) -> (usize, usize) {
    use std::ops::Bound;
    let start = match range.start_bound() {
        Bound::Included(&n) => n,
        Bound::Excluded(&n) => n + 1,
        Bound::Unbounded => 0,
    };
    let end = match range.end_bound() {
        Bound::Included(&n) => n + 1,
        Bound::Excluded(&n) => n,
        Bound::Unbounded => len,
    };
    (start, end)
}

#[cfg(test)]
mod tests {
    use config41::default_bg;
    use config41::default_fg;

    use super::*;

    fn row_text(row: &Row) -> String {
        let mut s = String::new();
        for cell in &row.cells {
            s.push_str(cell);
        }
        s
    }

    fn set_cell(
        row: &mut Row,
        idx: usize,
        ch: char,
    ) {
        let mut buf = [0u8; 4];
        row.cells[idx] = SmolStr::new_inline(ch.encode_utf8(&mut buf));
    }

    #[test]
    fn compact_cell_metadata_keeps_color_sources_when_changing_space() {
        assert!(std::mem::size_of::<CellMeta>() <= 20);
        let pen = PenState {
            fg_index: ColorSource::Dec(255),
            bg_index: ColorSource::Indexed(255),
            underline_index: ColorSource::Direct,
            ..PenState::new(default_fg(), default_bg())
        };
        let mut cell = CellMeta::from_pen(pen, None);
        for space in [
            CellSpace::Ordinary,
            CellSpace::Printed,
            CellSpace::Erased,
            CellSpace::ResizePadding,
        ] {
            cell.set_space(space);
            assert_eq!(cell.space(), space);
            assert_eq!(cell.fg_index(), pen.fg_index);
            assert_eq!(cell.bg_index(), pen.bg_index);
            assert_eq!(cell.underline_index(), pen.underline_index);
        }
    }

    #[test]
    fn row_new_filled_with_spaces() {
        let row = Row::new(4, default_fg(), default_bg());
        assert_eq!(row.len(), 4);
        assert_eq!(row.cells, vec![blank_cell(); 4]);
        assert_eq!(
            row.meta.iter().map(|cell| cell.fg).collect::<Vec<_>>(),
            vec![default_fg(); 4]
        );
        assert_eq!(
            row.meta.iter().map(|cell| cell.bg).collect::<Vec<_>>(),
            vec![default_bg(); 4]
        );
        assert!(!row.wrapped);
    }

    #[test]
    fn row_resize_grow() {
        let mut row = Row::new(3, default_fg(), default_bg());
        set_cell(&mut row, 0, 'a');
        set_cell(&mut row, 1, 'b');
        set_cell(&mut row, 2, 'c');
        row.resize(5, default_fg(), default_bg());
        assert_eq!(row_text(&row), "abc  ");
        assert_eq!(row.len(), 5);
    }

    #[test]
    fn row_resize_shrink() {
        let mut row = Row::new(5, default_fg(), default_bg());
        set_cell(&mut row, 0, 'a');
        set_cell(&mut row, 1, 'b');
        set_cell(&mut row, 2, 'c');
        row.resize(2, default_fg(), default_bg());
        assert_eq!(row_text(&row), "ab");
    }

    #[test]
    fn row_clear() {
        let mut row = Row::new(3, default_fg(), default_bg());
        set_cell(&mut row, 0, 'x');
        set_cell(&mut row, 1, 'y');
        row.meta[0].fg = Srgb::new(255, 0, 0);
        row.clear(default_fg(), default_bg());
        assert_eq!(row.cells, vec![blank_cell(); 3]);
        assert_eq!(
            row.meta.iter().map(|cell| cell.fg).collect::<Vec<_>>(),
            vec![default_fg(); 3]
        );
    }

    #[test]
    fn row_clear_range() {
        let mut row = Row::new(5, default_fg(), default_bg());
        for (i, ch) in "abcde".chars().enumerate() {
            set_cell(&mut row, i, ch);
        }
        row.clear_range(1..4, default_fg(), default_bg());
        assert_eq!(row_text(&row), "a   e");
    }

    #[test]
    fn row_clear_range_expands_over_wide_cell_continuation() {
        let mut row = Row::new(4, default_fg(), default_bg());
        row.cells[0] = SmolStr::new("👩\u{200D}💻");
        row.cells[1] = SmolStr::default();
        set_cell(&mut row, 2, 'x');

        row.clear_range(1..2, default_fg(), default_bg());

        assert_eq!(row.cells[0].as_str(), " ");
        assert_eq!(row.cells[1].as_str(), " ");
        assert_eq!(row.cells[2].as_str(), "x");
    }

    #[test]
    fn row_copy_within() {
        let mut row = Row::new(6, default_fg(), default_bg());
        for (i, ch) in "abcdef".chars().enumerate() {
            set_cell(&mut row, i, ch);
        }
        row.copy_within(0..3, 3);
        assert_eq!(row_text(&row), "abcabc");
    }

    #[test]
    fn row_copy_from() {
        let mut dst = Row::new(6, default_fg(), default_bg());
        let mut src = Row::new(3, default_fg(), default_bg());
        for (i, ch) in "xyz".chars().enumerate() {
            set_cell(&mut src, i, ch);
        }
        dst.copy_cells_from(&src, 0..3, 2);
        assert_eq!(row_text(&dst), "  xyz ");
    }

    #[test]
    fn row_copy_from_with_offset() {
        let mut dst = Row::new(5, default_fg(), default_bg());
        let mut src = Row::new(4, default_fg(), default_bg());
        for (i, ch) in "abcd".chars().enumerate() {
            set_cell(&mut src, i, ch);
        }
        dst.copy_cells_from(&src, 2..4, 0);
        assert_eq!(row_text(&dst), "cd   ");
    }
}
