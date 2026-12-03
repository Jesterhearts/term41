use std::time::Duration;

use config41::ColorPalette;
use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;
use smol_str::SmolStrBuilder;
use terminal41::ActivityState;
use terminal41::ColorSource;
use terminal41::DecColorLookupTable;
use terminal41::LineAttr;
use terminal41::RowSnapshot;
use terminal41::TabActivity;
use terminal41::TermSnapshot;
use unicode_segmentation::UnicodeSegmentation;

use crate::TabBarHover;
use crate::TabInfo;
use crate::tab_ui::BUTTON_CELLS;
use crate::tab_ui::BUTTONS_REGION_CELLS;
use crate::tab_ui::MIN_TITLEBAR_DRAG_CELLS;
use crate::text::blend;
use crate::text::resolve_cell_colors;

const MAX_TAB_WIDTH: f32 = 30.0;

pub struct TabBarPlan {
    pub base_bg: Srgb<u8>,
    pub tabs: Vec<TabVisual>,
    pub new_tab_button: TabBarButtonVisual,
    pub buttons: [WindowButtonVisual; 3],
    pub tooltip: Option<TabTooltip>,
}

pub struct TabTooltip {
    pub x: f32,
    pub width: f32,
    pub lines: Vec<String>,
}

#[derive(Clone, Copy)]
pub struct TabBarRegion {
    pub x: f32,
    pub width: f32,
    pub button: Option<TabBarHover>,
}

pub struct TabBarLayout {
    pub tabs: Vec<TabBarRegion>,
    pub new_tab_button: TabBarRegion,
    pub buttons: [TabBarRegion; 3],
}

impl TabBarLayout {
    pub fn hover_at(
        &self,
        x: f32,
    ) -> Option<TabBarHover> {
        std::iter::once(&self.new_tab_button)
            .chain(&self.buttons)
            .chain(&self.tabs)
            .find(|region| x >= region.x && x < region.x + region.width)
            .and_then(|region| region.button)
    }
}

pub struct TabVisual {
    pub x: f32,
    pub width: f32,
    pub bg: Option<Srgb<u8>>,
    pub separator: Option<Srgb<u8>>,
    pub label: String,
    pub label_x: f32,
    activity: Option<ActivityVisual>,
}

struct ActivityVisual {
    state: ActivityState,
    progress: Option<u8>,
    color: Srgb<u8>,
    track: Srgb<u8>,
}

pub struct ActivityRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub color: Srgb<u8>,
}

pub const TAB_SPINNER_INTERVAL: Duration = Duration::from_millis(100);
pub const TAB_SEPARATOR_WIDTH: f32 = 3.0;

pub fn activity_spins(activity: Option<&TabActivity>) -> bool {
    activity.is_some_and(|activity| activity.state == ActivityState::Working)
}

pub fn tab_activity_rects(
    tab: &TabVisual,
    cell_w: f32,
    cell_h: f32,
    elapsed: Duration,
) -> Vec<ActivityRect> {
    let Some(activity) = &tab.activity else {
        return Vec::new();
    };
    let icon_slot = tab.width.min(cell_w);
    if icon_slot < 6.0 || cell_h < 8.0 {
        return Vec::new();
    }
    // The previous tab's separator extends into this tab.
    let left = (tab.x + TAB_SEPARATOR_WIDTH).ceil() + 1.0;
    let right = (tab.x + icon_slot).floor();
    let icon_width = right - left;
    if icon_width < 1.0 {
        return Vec::new();
    }
    let bar_height = activity
        .progress
        .map_or(0.0, |_| (cell_h / 10.0).round().clamp(1.0, 3.0));
    let icon_height = cell_h - bar_height;
    let mut rects = if activity.state == ActivityState::Working {
        tab_spinner_rects(left, right, icon_height, activity, elapsed)
    } else {
        let icon_size = icon_width.min(icon_height * 0.6);
        let dot = (icon_size / 5.0).round().max(1.0);
        let unit = (icon_size - dot) / 4.0;
        let x = left + (icon_width - icon_size) / 2.0;
        let y = (icon_height - icon_size) / 2.0;
        let pixels: &[(i16, i16)] = match activity.state {
            ActivityState::Paused => &[(1, 1), (1, 2), (1, 3), (3, 1), (3, 2), (3, 3)],
            ActivityState::Blocked => &[(1, 0), (2, 0), (3, 0), (3, 1), (2, 2), (2, 4)],
            ActivityState::Done => &[(0, 2), (1, 3), (2, 2), (3, 1), (4, 0)],
            ActivityState::Error => &[(2, 0), (2, 1), (2, 2), (2, 4)],
            ActivityState::Working => unreachable!(),
        };
        pixels
            .iter()
            .map(|&(col, row)| ActivityRect {
                x: (x + f32::from(col) * unit).round(),
                y: (y + f32::from(row) * unit).round(),
                width: dot,
                height: dot,
                color: activity.color,
            })
            .collect()
    };
    if let Some(progress) = activity.progress {
        let x = (tab.x + TAB_SEPARATOR_WIDTH).round();
        let width = (tab.x + tab.width - 2.0).round() - x;
        rects.push(ActivityRect {
            x,
            y: icon_height,
            width,
            height: bar_height,
            color: activity.track,
        });
        if progress > 0 {
            let width = (width * f32::from(progress) / 100.0).round().max(1.0);
            rects.push(ActivityRect {
                x,
                y: icon_height,
                width,
                height: bar_height,
                color: activity.color,
            });
        }
    }
    rects
}

fn tab_spinner_rects(
    left: f32,
    right: f32,
    height: f32,
    activity: &ActivityVisual,
    elapsed: Duration,
) -> Vec<ActivityRect> {
    const LAST_DOT: u32 = 4;
    const DOTS: f32 = (LAST_DOT + 1) as f32;
    const GAPS: f32 = LAST_DOT as f32;

    if height < DOTS + GAPS {
        return Vec::new();
    }
    let stack_space = (height - 1.0).max(DOTS + GAPS);
    let max_dot = ((stack_space - GAPS) / DOTS).floor().min(right - left);
    let dot = (stack_space / (DOTS + GAPS)).round().clamp(1.0, max_dot);
    let gap = ((stack_space - DOTS * dot) / GAPS).floor().min(dot);
    let stack_height = DOTS * dot + GAPS * gap;
    let x = ((left + right - dot) / 2.0).round();
    let y = ((height - stack_height) / 2.0).floor();
    let step = elapsed.as_millis() / TAB_SPINNER_INTERVAL.as_millis();
    let phase = (step % u128::from(2 * LAST_DOT)) as u32;
    let highlight = phase.min(2 * LAST_DOT - phase);
    (0..=LAST_DOT)
        .map(|row| ActivityRect {
            x,
            y: y + row as f32 * (dot + gap),
            width: dot,
            height: dot,
            color: match row.abs_diff(highlight) {
                0 => activity.color,
                1 => blend(activity.track, activity.color, 0.6),
                _ => activity.track,
            },
        })
        .collect()
}

pub struct TabBarButtonVisual {
    pub x: f32,
    pub width: f32,
    pub bg: Option<Srgb<u8>>,
    pub label: SmolStr,
}

pub struct WindowButtonVisual {
    pub x: f32,
    pub width: f32,
    pub bg: Option<Srgb<u8>>,
    pub label: &'static str,
}

pub struct PaintedCell {
    pub fg: Srgb<u8>,
    pub base_fg: Srgb<u8>,
    pub fill_bg: Option<Srgb<u8>>,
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

pub fn status_line_label_row(
    text: &str,
    palette: &ColorPalette,
) -> RowSnapshot {
    let len = text.graphemes(true).count();
    RowSnapshot {
        screen_row: 0,
        generation: 0,
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        fg: vec![palette.status_line_fg; len],
        bg: vec![palette.status_line_bg; len],
        fg_source: vec![ColorSource::Direct; len],
        bg_source: vec![ColorSource::Direct; len],
        attrs: vec![CellAttrs::default(); len],
        selected: vec![false; len],
        matched: vec![false; len],
        active_match: vec![false; len],
        cells: text
            .graphemes(true)
            .map(|g| {
                let mut builder = SmolStrBuilder::new();
                builder.push_str(g);
                builder.finish()
            })
            .collect(),
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        has_link: vec![false; len],
        underline_color: vec![None; len],
        prompt_start: false,
    }
}

pub fn local_status_line_row(
    text: &str,
    cols: u32,
    screen_row: u32,
    generation: u64,
    palette: &ColorPalette,
) -> RowSnapshot {
    let cols = cols as usize;
    let mut row = RowSnapshot {
        screen_row,
        generation,
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        fg: vec![palette.status_line_fg; cols],
        bg: vec![palette.status_line_bg; cols],
        fg_source: vec![ColorSource::Direct; cols],
        bg_source: vec![ColorSource::Direct; cols],
        attrs: vec![CellAttrs::default(); cols],
        selected: vec![false; cols],
        matched: vec![false; cols],
        active_match: vec![false; cols],
        cells: vec![smol_str::SmolStr::new_inline(" "); cols],
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        has_link: vec![false; cols],
        underline_color: vec![None; cols],
        prompt_start: false,
    };
    for (idx, grapheme) in text.graphemes(true).take(cols).enumerate() {
        let mut builder = SmolStrBuilder::new();
        builder.push_str(grapheme);
        row.cells[idx] = builder.finish();
    }
    row
}

#[cfg(test)]
pub(crate) struct UdkIndicator {
    pub enabled: bool,
    pub locked: bool,
    pub keys: Vec<String>,
}

#[cfg(test)]
pub(crate) fn status_line_indicator_row(
    text: &str,
    udks: UdkIndicator,
    cols: u32,
    palette: &ColorPalette,
) -> RowSnapshot {
    let mut row = blank_status_line_row(cols as usize, palette);
    let right = format_udk_indicator(udks);
    let left_graphemes: Vec<_> = text.graphemes(true).collect();
    let right_graphemes: Vec<_> = right.graphemes(true).collect();
    let left_budget = if right_graphemes.is_empty() {
        cols as usize
    } else {
        (cols as usize).saturating_sub(right_graphemes.len() + 2)
    };
    let clipped_left = clip_status_line_tail(&left_graphemes, left_budget);

    for (idx, grapheme) in clipped_left.into_iter().enumerate() {
        set_status_cell(&mut row, idx, grapheme, palette.status_line_fg);
    }

    if !right_graphemes.is_empty() {
        let start = (cols as usize).saturating_sub(right_graphemes.len());
        let warning_fg = Srgb::new(224, 116, 116);
        let dim_fg = blend(palette.status_line_fg, palette.status_line_bg, 0.45);
        let mut in_badge = false;
        for (offset, grapheme) in right_graphemes.into_iter().enumerate() {
            if grapheme == "[" {
                in_badge = true;
            }
            let fg = if in_badge { warning_fg } else { dim_fg };
            set_status_cell(&mut row, start + offset, grapheme, fg);
            if grapheme == "]" {
                in_badge = false;
            }
        }
    }

    row
}

#[cfg(test)]
fn blank_status_line_row(
    cols: usize,
    palette: &ColorPalette,
) -> RowSnapshot {
    RowSnapshot {
        screen_row: 0,
        generation: 0,
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        fg: vec![palette.status_line_fg; cols],
        bg: vec![palette.status_line_bg; cols],
        fg_source: vec![ColorSource::Direct; cols],
        bg_source: vec![ColorSource::Direct; cols],
        attrs: vec![CellAttrs::default(); cols],
        selected: vec![false; cols],
        matched: vec![false; cols],
        active_match: vec![false; cols],
        cells: vec![smol_str::SmolStr::new_inline(" "); cols],
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        has_link: vec![false; cols],
        underline_color: vec![None; cols],
        prompt_start: false,
    }
}

#[cfg(test)]
fn set_status_cell(
    row: &mut RowSnapshot,
    idx: usize,
    grapheme: &str,
    fg: Srgb<u8>,
) {
    if idx >= row.cells.len() {
        return;
    }
    let mut builder = SmolStrBuilder::new();
    builder.push_str(grapheme);
    row.cells[idx] = builder.finish();
    row.fg[idx] = fg;
    row.fg_source[idx] = ColorSource::Direct;
}

#[cfg(test)]
fn format_udk_indicator(udks: UdkIndicator) -> String {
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
    for key in udks.keys {
        out.push(' ');
        out.push('[');
        out.push_str(&key);
        out.push(']');
    }
    out
}

#[cfg(test)]
fn clip_status_line_tail<'a>(
    segments: &[&'a str],
    cols: usize,
) -> Vec<&'a str> {
    if segments.len() <= cols {
        return segments.to_vec();
    }
    if cols == 0 {
        return Vec::new();
    }
    if cols == 1 {
        return vec!["…"];
    }
    let keep = cols - 2;
    let mut clipped = Vec::with_capacity(cols);
    clipped.push("… ");
    clipped.extend_from_slice(&segments[segments.len() - keep..]);
    clipped
}

pub fn build_tab_bar_plan(
    tabs: &[TabInfo<'_>],
    palette: &ColorPalette,
    new_tab_text: SmolStr,
    hovered_button: Option<TabBarHover>,
    maximized: bool,
    surface_w: f32,
    cell_w: f32,
) -> TabBarPlan {
    let active_bg = palette.bg;
    let inactive_bg = blend(palette.bg, palette.fg, 0.5);
    let layout = build_tab_bar_layout(tabs.len(), surface_w, cell_w);
    let margin = cell_w;
    let mut tooltip = None;

    let tabs = tabs
        .iter()
        .zip(layout.tabs.iter().copied())
        .enumerate()
        .map(|(idx, (tab, region))| {
            let max_label_chars = ((region.width - margin * 2.0) / cell_w).max(0.0) as usize;
            let label = truncate_label(tab.label, max_label_chars);
            if hovered_button == Some(TabBarHover::Tab(idx)) && region.width > 0.0 {
                let title_truncated = tab.label.graphemes(true).count() > max_label_chars;
                if title_truncated || tab.activity.is_some() {
                    tooltip = Some(build_tab_tooltip(
                        tab.label,
                        tab.activity,
                        region.x,
                        surface_w,
                        cell_w,
                    ));
                }
            }
            let bg = if tab.active { active_bg } else { inactive_bg };
            TabVisual {
                x: region.x,
                width: region.width,
                bg: tab.active.then_some(active_bg),
                separator: (!tabs.is_empty()).then(|| blend(active_bg, inactive_bg, 0.5)),
                label_x: region.x + margin,
                label,
                activity: tab.activity.map(|activity| {
                    let color = match activity.state {
                        ActivityState::Working => palette.fg,
                        ActivityState::Paused | ActivityState::Blocked => palette.ansi[11],
                        ActivityState::Done => palette.ansi[10],
                        ActivityState::Error => palette.ansi[9],
                    };
                    ActivityVisual {
                        state: activity.state,
                        progress: activity.progress,
                        color,
                        track: blend(bg, color, 0.35),
                    }
                }),
            }
        })
        .collect();

    let new_tab_button = TabBarButtonVisual {
        x: layout.new_tab_button.x,
        width: layout.new_tab_button.width,
        bg: Some(match hovered_button {
            Some(TabBarHover::NewTab) => blend(inactive_bg, palette.fg, 0.3),
            _ => blend(inactive_bg, palette.fg, 0.15),
        }),
        label: new_tab_text,
    };

    let button_labels = [
        "\u{1F5D5}",
        if maximized { "\u{1F5D7}" } else { "\u{1F5D6}" },
        "\u{1F5D9}",
    ];
    let buttons = core::array::from_fn(|i| WindowButtonVisual {
        x: layout.buttons[i].x,
        width: layout.buttons[i].width,
        bg: hovered_button
            .and_then(|hover| match hover {
                TabBarHover::Tab(_) | TabBarHover::NewTab => None,
                TabBarHover::Minimize => Some(0),
                TabBarHover::Maximize => Some(1),
                TabBarHover::Close => Some(2),
            })
            .filter(|&idx| idx == i)
            .map(|_| {
                if i == 2 {
                    Srgb::new(200, 50, 50)
                } else {
                    blend(inactive_bg, palette.fg, 0.3)
                }
            }),
        label: button_labels[i],
    });

    TabBarPlan {
        base_bg: inactive_bg,
        tabs,
        new_tab_button,
        buttons,
        tooltip,
    }
}

fn build_tab_tooltip(
    label: &str,
    activity: Option<&TabActivity>,
    tab_x: f32,
    surface_w: f32,
    cell_w: f32,
) -> TabTooltip {
    let max_chars = ((surface_w - cell_w) / cell_w).max(1.0) as usize;
    let mut text = vec![label.to_owned()];
    if let Some(activity) = activity {
        let state = match activity.state {
            ActivityState::Working => "Working",
            ActivityState::Paused => "Paused",
            ActivityState::Blocked => "Blocked",
            ActivityState::Done => "Done",
            ActivityState::Error => "Error",
        };
        text.push(
            activity
                .progress
                .map_or_else(|| state.to_owned(), |p| format!("{state} ({p}%)")),
        );
        if let Some(detail) = &activity.detail {
            text.push(truncate_label(detail, max_chars.saturating_mul(3)));
        }
    }
    let mut width_chars = 0;
    let mut lines = Vec::new();
    for text in text {
        let graphemes: Vec<_> = text.graphemes(true).collect();
        width_chars = width_chars.max(graphemes.len().min(max_chars));
        lines.extend(graphemes.chunks(max_chars).map(|line| line.concat()));
    }
    let width = ((width_chars + 1) as f32 * cell_w).min(surface_w);
    TabTooltip {
        x: tab_x.min(surface_w - width).max(0.0),
        width,
        lines,
    }
}

pub fn build_tab_bar_layout(
    tab_count: usize,
    surface_w: f32,
    cell_w: f32,
) -> TabBarLayout {
    let buttons_region_w = cell_w * BUTTONS_REGION_CELLS;
    let new_tab_button_w = cell_w * 4.0;
    let min_drag_region_w = cell_w * MIN_TITLEBAR_DRAG_CELLS;
    let tabs_available_w =
        (surface_w - buttons_region_w - min_drag_region_w - new_tab_button_w).max(0.0);
    let max_tab_w = (cell_w * MAX_TAB_WIDTH).min(tabs_available_w);
    let tab_w = if tab_count == 0 {
        0.0
    } else {
        (tabs_available_w / tab_count as f32).min(max_tab_w)
    };
    let tabs = (0..tab_count)
        .map(|i| TabBarRegion {
            x: i as f32 * tab_w,
            width: tab_w,
            button: Some(TabBarHover::Tab(i)),
        })
        .collect();
    let new_tab_button = TabBarRegion {
        x: tab_count as f32 * tab_w,
        width: new_tab_button_w,
        button: Some(TabBarHover::NewTab),
    };
    let button_w = cell_w * BUTTON_CELLS;
    let buttons_x = surface_w - buttons_region_w;
    let buttons = core::array::from_fn(|i| TabBarRegion {
        x: buttons_x + i as f32 * button_w,
        width: button_w,
        button: match i {
            0 => Some(TabBarHover::Minimize),
            1 => Some(TabBarHover::Maximize),
            2 => Some(TabBarHover::Close),
            _ => None,
        },
    });

    TabBarLayout {
        tabs,
        new_tab_button,
        buttons,
    }
}

pub fn centered_ink_origin_x(
    region_x: f32,
    region_w: f32,
    ink_left: f32,
    ink_right: f32,
) -> f32 {
    region_x + (region_w - (ink_right - ink_left)) * 0.5 - ink_left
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
    let display_cols =
        snap.viewport_cols / u32::from(row.line_attr.text_layout().0.columns_per_cell());
    display_cols.min(row_paintable_cols(row) as u32)
}

/// Fill the right margin when there is not enough room for another column.
pub fn cell_background_width(
    left: f32,
    cell_width: f32,
    surface_width: f32,
) -> f32 {
    let remaining = surface_width - left;
    if remaining < 2.0 * cell_width {
        remaining.max(0.0)
    } else {
        cell_width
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
    let block_cursor_here = block_cursor.is_some_and(|(cursor_row, cursor_col)| {
        cursor_row == row
            && (cursor_col == col
                || snap_row
                    .sized_text_at(col as usize)
                    .is_some_and(|slice| slice.col == cursor_col as usize))
    });
    let (base_fg, base_bg, background_source) = resolve_dec_color_cell(
        snap,
        &snap_row.fg[col as usize],
        &snap_row.bg[col as usize],
        snap_row.fg_source[col as usize],
        snap_row.bg_source[col as usize],
        cell_attrs,
    );
    let fg = if active_match {
        base_fg
    } else if selected {
        snap.palette.selection_fg.unwrap_or(base_bg)
    } else if block_cursor_here {
        snap.palette.cursor_text.unwrap_or(base_bg)
    } else if matched {
        base_bg
    } else {
        base_fg
    };
    let fill_bg = if active_match {
        Some(blend(base_fg, base_bg, 0.5))
    } else if selected {
        Some(snap.palette.selection_bg.unwrap_or(base_fg))
    } else if block_cursor_here {
        Some(snap.palette.cursor.unwrap_or(base_fg))
    } else if matched {
        Some(base_fg)
    } else if has_background_image
        && background_source == ColorSource::Default
        && base_bg == snap.palette.bg
    {
        None
    } else {
        Some(base_bg)
    };

    PaintedCell {
        fg,
        base_fg,
        fill_bg,
    }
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
) -> Option<Srgb<u8>> {
    let block_cursor = if block_cursor == Some((row, 0)) {
        None
    } else {
        block_cursor
    };
    resolve_painted_cell(snap, snap_row, row, 0, block_cursor, has_background_image).fill_bg
}

pub struct TextCursor {
    pub rows: std::ops::Range<i32>,
    pub col: u32,
    pub width: u32,
}

pub fn text_cursor(
    snap: &TermSnapshot,
    row: u32,
    col: u32,
) -> TextCursor {
    let slice = snap
        .rows
        .get(row as usize)
        .filter(|snap_row| snap_row.screen_row == row && !snap_row.sticky_prompt)
        .and_then(|snap_row| snap_row.sized_text_at(col as usize));
    if let Some(slice) = slice {
        let top = row as i32 - i32::from(slice.row_offset);
        TextCursor {
            rows: top..top + i32::from(slice.size.rows()),
            col: slice.col as u32,
            width: slice.width as u32,
        }
    } else {
        TextCursor {
            rows: row as i32..row as i32 + 1,
            col,
            width: 1,
        }
    }
}

fn resolve_dec_color_cell(
    snap: &TermSnapshot,
    raw_fg: &Srgb<u8>,
    raw_bg: &Srgb<u8>,
    raw_fg_source: ColorSource,
    raw_bg_source: ColorSource,
    attrs: CellAttrs,
) -> (Srgb<u8>, Srgb<u8>, ColorSource) {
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

    if color_attrs.contains(CellAttrs::REVERSE) != snap.screen_reverse {
        std::mem::swap(&mut fg_source, &mut bg_source);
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

    (fg, bg, bg_source)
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

fn truncate_label(
    label: &str,
    max_chars: usize,
) -> String {
    let label_chars = label.graphemes(true).count();
    if label_chars <= max_chars {
        return label.to_string();
    }
    if max_chars <= 1 {
        return "\u{2026}".repeat(max_chars);
    }
    let ellipsis = "… ";
    let truncated_len = max_chars.saturating_sub(2);
    label
        .graphemes(true)
        .take(truncated_len)
        .chain(std::iter::once(ellipsis))
        .collect()
}

#[cfg(test)]
mod tests {
    use config41::CursorStyle;
    use smol_str::ToSmolStr;

    use super::*;

    fn test_snapshot(dec_color: terminal41::DecColorState) -> TermSnapshot {
        let base = ColorPalette::default();
        let palette = ColorPalette {
            fg: terminal41::dec_table_color(&dec_color, dec_color.text.fg),
            bg: terminal41::dec_table_color(&dec_color, dec_color.text.bg),
            ..base
        };
        TermSnapshot {
            generation: 0,
            rows: Vec::new(),
            total_rows: 1,
            viewport_rows: 1,
            viewport_cols: 1,
            viewport_offset: 0,
            status_line_row: None,
            drcs_glyphs: Default::default(),
            dec_color,
            palette,
            search_active: false,
            search: None,
            cursor: None,
            cursor_style: CursorStyle::default(),
            screen_reverse: false,
            on_alt_screen: false,
            command_editor_hidden: false,
            synchronized_update_active: false,
            current_title: None,
            activity: None,
            reset_cached_rows: true,
        }
    }

    fn test_row(palette: &ColorPalette) -> RowSnapshot {
        RowSnapshot {
            screen_row: 0,
            generation: 0,
            cells: vec![smol_str::SmolStr::new_inline("x")],
            attrs: vec![CellAttrs::BOLD],
            fg: vec![palette.fg],
            bg: vec![palette.bg],
            fg_source: vec![ColorSource::Default],
            bg_source: vec![ColorSource::Default],
            underline_color: vec![None],
            has_link: vec![false],
            line_attr: LineAttr::Normal,
            sized_text: Vec::new(),
            selected: vec![false],
            matched: vec![false],
            active_match: vec![false],
            prompt_start: false,
            exit_status: None,
            block_separator: false,
            sticky_prompt: false,
        }
    }

    fn row_text(row: &RowSnapshot) -> String {
        row.cells.concat()
    }

    #[test]
    fn status_line_indicator_right_aligns_programmed_udks() {
        let palette = ColorPalette::default();
        let row = status_line_indicator_row(
            "cwd",
            UdkIndicator {
                enabled: true,
                locked: false,
                keys: vec!["F6".to_string(), "F12".to_string()],
            },
            36,
            &palette,
        );

        assert_eq!(row_text(&row), "cwd                   UDK [F6] [F12]");
        let badge_start = row_text(&row).find("[F6]").expect("badge");
        assert_eq!(row.fg[badge_start], Srgb::new(224, 116, 116));
        assert_eq!(row.fg[badge_start + 1], Srgb::new(224, 116, 116));
    }

    #[test]
    fn status_line_indicator_shows_enabled_udks_without_programmed_keys() {
        let palette = ColorPalette::default();
        let row = status_line_indicator_row(
            "",
            UdkIndicator {
                enabled: true,
                locked: false,
                keys: vec![],
            },
            16,
            &palette,
        );

        assert_eq!(row_text(&row), "     UDK enabled");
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
            painted.fill_bg,
            Some(terminal41::dec_table_color(&snap.dec_color, 3))
        );
    }

    #[test]
    fn alternate_lookup_preserves_equal_direct_colors() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 3);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let row = RowSnapshot {
            fg_source: vec![ColorSource::Direct],
            bg_source: vec![ColorSource::Direct],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, true);
        assert_eq!(painted.base_fg, snap.palette.fg);
        assert_eq!(painted.fill_bg, Some(snap.palette.bg));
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
        assert_eq!(painted.fill_bg, Some(snap.palette.bg));
    }

    #[test]
    fn mono_lookup_table_grayscales_colors() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_select_lookup_table(&mut dec, 0);
        let mut snap = test_snapshot(dec);
        snap.palette.fg = Srgb::new(255, 0, 0);
        snap.palette.bg = Srgb::new(0, 0, 255);
        let row = RowSnapshot {
            fg: vec![snap.palette.fg],
            bg: vec![snap.palette.bg],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(painted.base_fg.red, painted.base_fg.green);
        assert_eq!(painted.base_fg.green, painted.base_fg.blue);
        let fill = painted.fill_bg.expect("mono mode still fills the cell");
        assert_eq!(fill.red, fill.green);
        assert_eq!(fill.green, fill.blue);
    }

    #[test]
    fn block_cursor_uses_configured_cursor_text_color() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let mut snap = test_snapshot(dec);
        snap.palette.cursor_text = Some(Srgb::new(1, 2, 3));
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, Some((0, 0)), false);
        assert_eq!(painted.fg, Srgb::new(1, 2, 3));
    }

    #[test]
    fn visible_row_cols_clamps_to_short_row_data() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let mut snap = test_snapshot(dec);
        snap.viewport_cols = 2;
        let row = test_row(&snap.palette);

        assert_eq!(visible_row_cols(&snap, &row), 1);
    }

    #[test]
    fn centered_ink_origin_centers_visible_bounds_in_region() {
        let origin = centered_ink_origin_x(100.0, 40.0, 3.0, 11.0);

        assert_eq!(origin, 113.0);
        assert_eq!(origin + (3.0 + 11.0) * 0.5, 120.0);
    }

    #[test]
    fn only_the_reporting_tab_has_activity_geometry() {
        let activity = TabActivity {
            state: ActivityState::Working,
            progress: Some(50),
            detail: Some("Building".to_owned()),
        };
        let palette = ColorPalette::default();
        let narrow_surface = (BUTTONS_REGION_CELLS + MIN_TITLEBAR_DRAG_CELLS + 4.0) * 10.0 + 12.5;
        for surface_w in [narrow_surface, 450.0] {
            let plan = build_tab_bar_plan(
                &[
                    TabInfo {
                        label: "Idle tab",
                        active: true,
                        activity: None,
                    },
                    TabInfo {
                        label: "Build tab",
                        active: false,
                        activity: Some(&activity),
                    },
                ],
                &palette,
                SmolStr::new_inline("+"),
                Some(TabBarHover::Tab(1)),
                false,
                surface_w,
                10.0,
            );
            let [idle, busy] = plan.tabs.as_slice() else {
                panic!("expected two tabs");
            };
            assert!(tab_activity_rects(idle, 10.0, 20.0, Duration::ZERO).is_empty());
            let first = tab_activity_rects(busy, 10.0, 20.0, Duration::ZERO);
            let next = tab_activity_rects(busy, 10.0, 20.0, TAB_SPINNER_INTERVAL);
            let returning = tab_activity_rects(busy, 10.0, 20.0, TAB_SPINNER_INTERVAL * 5);
            let [top, second, middle, fourth, bottom, track, fill] = first.as_slice() else {
                panic!("expected five spinner dots and a progress bar");
            };
            assert_eq!(top.color, palette.fg);
            assert_eq!(next[1].color, palette.fg);
            assert_eq!(returning[3].color, palette.fg);
            assert_ne!(top.color, next[0].color);
            assert!(top.x > busy.x + TAB_SEPARATOR_WIDTH);
            assert!(top.x + top.width <= busy.x + busy.width);
            assert!(top.y >= 0.0 && bottom.y + bottom.height < track.y);
            for (upper, lower) in [
                (top, second),
                (second, middle),
                (middle, fourth),
                (fourth, bottom),
            ] {
                assert_eq!(upper.x, lower.x);
                assert!(upper.y + upper.height < lower.y);
            }
            assert_eq!(track.x, fill.x);
            assert_eq!(fill.width, (track.width / 2.0).round());
            assert!(track.x + track.width <= busy.x + busy.width);
            assert_eq!(
                plan.tooltip.unwrap().lines,
                ["Build tab", "Working (50%)", "Building"]
            );
        }
    }

    #[test]
    fn new_tab_button_hover_uses_window_button_hover_strength() {
        let palette = ColorPalette::default();
        let normal = build_tab_bar_plan(&[], &palette, '🞦'.to_smolstr(), None, false, 200.0, 10.0);
        let hovered = build_tab_bar_plan(
            &[],
            &palette,
            '🞦'.to_smolstr(),
            Some(TabBarHover::NewTab),
            false,
            200.0,
            10.0,
        );

        assert_ne!(normal.new_tab_button.bg, hovered.new_tab_button.bg);
        assert_eq!(
            hovered.new_tab_button.bg,
            Some(blend(normal.base_bg, palette.fg, 0.3))
        );
    }

    #[test]
    fn full_tab_bar_reserves_a_window_drag_region() {
        let cell_w = 10.0;
        let layout = build_tab_bar_layout(3, 460.0, cell_w);
        let new_tab_end = layout.new_tab_button.x + layout.new_tab_button.width;
        let window_controls_start = layout.buttons[0].x;

        assert_eq!(
            window_controls_start - new_tab_end,
            cell_w * MIN_TITLEBAR_DRAG_CELLS
        );
    }

    #[test]
    fn tab_hover_hit_testing_preserves_buttons_and_drag_region() {
        let layout = build_tab_bar_layout(3, 460.0, 10.0);
        for (x, expected) in [
            (-1.0, None),
            (0.0, Some(TabBarHover::Tab(0))),
            (99.9, Some(TabBarHover::Tab(0))),
            (100.0, Some(TabBarHover::Tab(1))),
            (299.9, Some(TabBarHover::Tab(2))),
            (300.0, Some(TabBarHover::NewTab)),
            (340.0, None),
            (370.0, Some(TabBarHover::Minimize)),
            (400.0, Some(TabBarHover::Maximize)),
            (430.0, Some(TabBarHover::Close)),
            (460.0, None),
        ] {
            assert_eq!(layout.hover_at(x), expected, "x={x}");
        }
    }

    #[test]
    fn tab_tooltip_only_shows_for_the_hovered_truncated_title() {
        let palette = ColorPalette::default();
        let title = "a".repeat(29);
        let tabs = [
            TabInfo {
                label: "Shell",
                active: true,
                activity: None,
            },
            TabInfo {
                label: &title,
                active: false,
                activity: None,
            },
        ];
        for hover in [
            None,
            Some(TabBarHover::Tab(0)),
            Some(TabBarHover::Tab(1)),
            Some(TabBarHover::Tab(2)),
            Some(TabBarHover::NewTab),
            Some(TabBarHover::Close),
        ] {
            let plan = build_tab_bar_plan(&tabs, &palette, "+".into(), hover, false, 1000.0, 10.0);
            assert_eq!(plan.tabs[0].label, "Shell");
            assert_ne!(plan.tabs[1].label, title);
            assert_eq!(plan.tooltip.is_some(), hover == Some(TabBarHover::Tab(1)));
            if let Some(tooltip) = plan.tooltip {
                assert_eq!(tooltip.lines, [title.as_str()]);
                assert_eq!(tooltip.x, plan.tabs[1].x);
            }
        }
    }

    #[test]
    fn tab_tooltip_tracks_available_title_width() {
        let palette = ColorPalette::default();
        for (title, width, clipped) in [
            ("a".repeat(28), 1000.0, false),
            ("a".repeat(29), 1000.0, true),
            ("a".repeat(28), 400.0, true),
            ("e\u{301}".repeat(28), 1000.0, false),
            ("e\u{301}".repeat(29), 1000.0, true),
            (String::new(), 1000.0, false),
        ] {
            let tabs = [TabInfo {
                label: &title,
                active: true,
                activity: None,
            }];
            let plan = build_tab_bar_plan(
                &tabs,
                &palette,
                "+".into(),
                Some(TabBarHover::Tab(0)),
                false,
                width,
                10.0,
            );
            assert_eq!(
                plan.tooltip.is_some(),
                clipped,
                "title={title:?}, width={width}"
            );
        }
    }

    #[test]
    fn tab_tooltip_wraps_full_title_without_splitting_graphemes() {
        let title = "e\u{301}\u{1f469}\u{200d}\u{1f4bb}".repeat(50);
        let tabs = [TabInfo {
            label: &title,
            active: true,
            activity: None,
        }];
        let plan = build_tab_bar_plan(
            &tabs,
            &ColorPalette::default(),
            "+".into(),
            Some(TabBarHover::Tab(0)),
            false,
            400.0,
            10.0,
        );
        let tooltip = plan.tooltip.unwrap();
        assert_eq!(tooltip.lines.concat(), title);
        assert_eq!(tooltip.lines.len(), 3);
        assert_eq!(tooltip.width, 400.0);
        let original: Vec<_> = title.graphemes(true).collect();
        let wrapped: Vec<_> = tooltip
            .lines
            .iter()
            .flat_map(|line| line.graphemes(true))
            .collect();
        assert_eq!(wrapped, original);
        assert!(
            tooltip
                .lines
                .iter()
                .all(|line| line.graphemes(true).count() <= 39)
        );
    }

    #[test]
    fn tab_tooltip_stays_inside_the_right_window_edge() {
        let title = "a".repeat(35);
        let tabs = [
            TabInfo {
                label: "Shell",
                active: true,
                activity: None,
            },
            TabInfo {
                label: &title,
                active: false,
                activity: None,
            },
        ];
        let plan = build_tab_bar_plan(
            &tabs,
            &ColorPalette::default(),
            "+".into(),
            Some(TabBarHover::Tab(1)),
            false,
            500.0,
            10.0,
        );
        let tooltip = plan.tooltip.unwrap();
        assert_eq!(tooltip.lines, [title]);
        assert_eq!(tooltip.x + tooltip.width, 500.0);
        assert!(tooltip.x < plan.tabs[1].x);
    }

    #[test]
    fn narrow_tabs_keep_labels_within_their_text_budget() {
        for max_chars in 0..=3 {
            assert!(truncate_label("title", max_chars).graphemes(true).count() <= max_chars);
        }
        let tabs = [TabInfo {
            label: "title",
            active: true,
            activity: None,
        }];
        for (width, visible) in [(160.0, false), (170.0, true)] {
            let plan = build_tab_bar_plan(
                &tabs,
                &ColorPalette::default(),
                "+".into(),
                Some(TabBarHover::Tab(0)),
                false,
                width,
                10.0,
            );
            assert!(plan.tabs[0].label.is_empty());
            assert_eq!(plan.tooltip.is_some(), visible);
        }
    }
}
