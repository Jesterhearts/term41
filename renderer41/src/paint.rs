use std::time::Duration;

use config41::ColorPalette;
use config41::CursorShape;
use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;
use terminal41::ActivityState;
use terminal41::ColorSource;
use terminal41::DecColorLookupTable;
use terminal41::LineAttr;
use terminal41::RowSnapshot;
use terminal41::TabActivity;
use terminal41::TermSnapshot;
use unicode_segmentation::UnicodeSegmentation;

use crate::TabBarEntry;
use crate::TabBarHover;
use crate::card::card_gap;
use crate::layout::FrameLayout;
use crate::layout::snapshot_row_y;
use crate::tab_ui::BUTTON_CELLS;
use crate::tab_ui::BUTTONS_REGION_CELLS;
use crate::tab_ui::MIN_TITLEBAR_DRAG_CELLS;
use crate::text::blend;
use crate::text::resolve_cell_colors;

const MAX_TAB_WIDTH: f32 = 30.0;

pub struct TabBarPlan {
    base_bg: Srgb<u8>,
    divider: Srgb<u8>,
    pub tabs: Vec<TabVisual>,
    pub dragged_tab: Option<TabVisual>,
    drop_slot: Option<(TabBarRegion, Srgb<u8>)>,
    pub new_tab_button: TabBarButtonVisual,
    pub buttons: [WindowButtonVisual; 3],
    pub tooltip: Option<TabTooltip>,
}

pub struct TabTooltip {
    pub x: f32,
    pub width: f32,
    pub lines: Vec<String>,
    pub bold_title_lines: usize,
}

impl TabTooltip {
    pub fn line_attrs(
        &self,
        index: usize,
    ) -> CellAttrs {
        if index < self.bold_title_lines {
            CellAttrs::BOLD
        } else {
            CellAttrs::empty()
        }
    }
}

/// Keep the tooltip below the hovered tab. Use any room left over after the
/// card itself fits for the gap, so short windows keep more text visible.
pub fn tab_tooltip_y(
    tab_bar_h: f32,
    panel_h: f32,
    surface_h: f32,
    cell_h: f32,
) -> f32 {
    tab_bar_h + (surface_h - tab_bar_h - panel_h).clamp(0.0, card_gap(cell_h))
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
        self.buttons
            .iter()
            .chain(std::iter::once(&self.new_tab_button))
            .chain(&self.tabs)
            .find(|region| x >= region.x && x < region.x + region.width)
            .and_then(|region| region.button)
    }
}

pub struct TabVisual {
    pub x: f32,
    pub width: f32,
    bg: Srgb<u8>,
    active: bool,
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

pub struct ChromeRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub color: Srgb<u8>,
}

pub const TAB_SPARK_INTERVAL: Duration = Duration::from_millis(25);
const TAB_PROGRESS_INSET: f32 = 3.0;

/// Paint the title bar as opaque, pixel-aligned rectangles so both backends
/// use the same edge coverage, including on translucent windows.
pub fn tab_bar_rects(
    plan: &TabBarPlan,
    width: f32,
    cell_w: f32,
    height: f32,
    elapsed: Duration,
) -> Vec<ChromeRect> {
    if width < 1.0 || height < 1.0 {
        return Vec::new();
    }
    let mut rects = vec![
        ChromeRect {
            x: 0.0,
            y: 0.0,
            width,
            height,
            color: plan.base_bg,
        },
        ChromeRect {
            x: 0.0,
            y: height - 1.0,
            width,
            height: 1.0,
            color: plan.divider,
        },
    ];
    for tab in &plan.tabs {
        push_tab_rects(&mut rects, plan, tab, cell_w, height, elapsed);
    }
    if let Some((slot, accent)) = plan.drop_slot {
        push_chrome_button(
            &mut rects,
            slot.x,
            slot.width,
            height,
            blend(plan.base_bg, accent, 0.12),
            plan.base_bg,
        );
        if slot.width >= 4.0 {
            rects.push(ChromeRect {
                x: slot.x.round() + 2.0,
                y: (height - 4.0).max(0.0),
                width: slot.width.floor() - 4.0,
                height: 2.0,
                color: accent,
            });
        }
    }
    if let Some(bg) = plan.new_tab_button.bg {
        push_chrome_button(
            &mut rects,
            plan.new_tab_button.x,
            plan.new_tab_button.width,
            height,
            bg,
            plan.base_bg,
        );
    }
    for button in &plan.buttons {
        if let Some(bg) = button.bg {
            push_chrome_button(&mut rects, button.x, button.width, height, bg, plan.base_bg);
        }
    }
    rects
}

/// Paint the dragged tab above both the background and labels of the tab bar.
pub fn dragged_tab_rects(
    plan: &TabBarPlan,
    cell_w: f32,
    height: f32,
    elapsed: Duration,
) -> Vec<ChromeRect> {
    let mut rects = Vec::new();
    if let Some(tab) = &plan.dragged_tab {
        push_tab_rects(&mut rects, plan, tab, cell_w, height, elapsed);
    }
    rects
}

fn push_tab_rects(
    rects: &mut Vec<ChromeRect>,
    plan: &TabBarPlan,
    tab: &TabVisual,
    cell_w: f32,
    height: f32,
    elapsed: Duration,
) {
    let top = (height * 0.15).round();
    let left = tab.x.round();
    let right = (tab.x + tab.width).round();
    let gap = (height * 0.04).min((right - left) * 0.15);
    let flare = (right - left - 2.0 * gap).min(2.0 * cell_w) * 0.3;
    let bottom = height - if tab.active { 0.0 } else { 1.0 };
    let side_length = (bottom - top).hypot(flare);
    let top_left = left + gap + flare;
    let top_width = right - gap - flare - top_left;
    let path_length = 2.0 * side_length + top_width;
    let activity_rects = tab_activity_rects(tab, cell_w, height, bottom);
    let spark = tab
        .activity
        .as_ref()
        .filter(|a| a.state == ActivityState::Working)
        .map(|activity| {
            let radius = height.max(6.0);
            let phase = (elapsed.as_secs_f64() / 1.8).fract() as f32;
            TabSpark {
                color: activity.color,
                head: phase * (path_length + 2.0 * radius) - radius,
                radius,
                side_length,
                top_left,
                top_width,
            }
        });
    for y in top as i32..bottom as i32 {
        let y = y as f32;
        // The curved ends ease the flat top and sloping sides into the
        // foot.
        let t = (y + 0.5 - top) / (bottom - top);
        let inset = gap + flare * (0.5 + (1.0 - 2.0 * t).asin() / std::f32::consts::PI);
        let under = if y == height - 1.0 {
            plan.divider
        } else {
            plan.base_bg
        };
        let left = left + inset;
        let right = right - inset;
        push_chrome_span(rects, left, right, y, tab.bg, under);
        if let Some(spark) = &spark {
            push_tab_spark(rects, spark, left, right, y, y - top, t, tab.bg, under);
        }
        for activity in &activity_rects {
            if y < activity.y || y >= activity.y + activity.height {
                continue;
            }
            let x = activity.x.max(left.ceil());
            let width = (activity.x + activity.width).min(right.floor()) - x;
            if width > 0.0 {
                rects.push(ChromeRect {
                    x,
                    y,
                    width,
                    height: 1.0,
                    color: activity.color,
                });
            }
        }
    }
}

fn push_chrome_button(
    rects: &mut Vec<ChromeRect>,
    x: f32,
    width: f32,
    height: f32,
    fill: Srgb<u8>,
    under: Srgb<u8>,
) {
    let margin = (height * 0.18).round().max(1.0);
    let left = x.round() + margin;
    let right = (x + width).round() - margin;
    let bottom = height - margin;
    let radius = ((bottom - margin).min(right - left) * 0.3).max(0.0);
    for y in margin as i32..bottom as i32 {
        let y = y as f32;
        let corner = (radius - (y + 0.5 - margin).min(bottom - y - 0.5)).max(0.0);
        let inset = radius - (radius * radius - corner * corner).sqrt();
        push_chrome_span(rects, left + inset, right - inset, y, fill, under);
    }
}

fn push_chrome_span(
    rects: &mut Vec<ChromeRect>,
    left: f32,
    right: f32,
    y: f32,
    fill: Srgb<u8>,
    under: Srgb<u8>,
) {
    if right <= left {
        return;
    }
    let first = left.floor();
    let last = right.ceil() - 1.0;
    for edge in [first, last] {
        let coverage = right.min(edge + 1.0) - left.max(edge);
        rects.push(ChromeRect {
            x: edge,
            y,
            width: 1.0,
            height: 1.0,
            color: blend(under, fill, coverage),
        });
        if first == last {
            return;
        }
    }
    let width = last - first - 1.0;
    if width > 0.0 {
        rects.push(ChromeRect {
            x: first + 1.0,
            y,
            width,
            height: 1.0,
            color: fill,
        });
    }
}

struct TabSpark {
    color: Srgb<u8>,
    head: f32,
    radius: f32,
    side_length: f32,
    top_left: f32,
    top_width: f32,
}

fn push_tab_spark(
    rects: &mut Vec<ChromeRect>,
    spark: &TabSpark,
    left: f32,
    right: f32,
    y: f32,
    top_distance: f32,
    side_fraction: f32,
    fill: Srgb<u8>,
    under: Srgb<u8>,
) {
    const GLOW_WIDTH: f32 = 3.0;
    if right <= left {
        return;
    }
    let first = left.floor() as i32;
    let last = right.ceil() as i32;
    let left_end = ((left + GLOW_WIDTH).ceil() as i32).min(last);
    let right_start = ((right - GLOW_WIDTH).floor() as i32).max(left_end);
    let (left_end, right_start) = if top_distance < GLOW_WIDTH {
        (last, last)
    } else {
        (left_end, right_start)
    };
    let left_phase = spark.side_length * (1.0 - side_fraction);
    let right_phase = spark.side_length * (1.0 + side_fraction) + spark.top_width;
    let light = |distance: f32, phase: f32| {
        let falloff = (1.0 - (phase - spark.head).abs() / spark.radius).max(0.0);
        (1.0 - distance / GLOW_WIDTH).clamp(0.0, 1.0) * falloff * falloff
    };
    for x in (first..left_end).chain(right_start..last) {
        let x = x as f32;
        let center = x + 0.5;
        let top_phase = spark.side_length + (center - spark.top_left).clamp(0.0, spark.top_width);
        let glow = light(center - left, left_phase)
            .max(light(right - center, right_phase))
            .max(light(top_distance, top_phase));
        if glow > 0.0 {
            let coverage = right.min(x + 1.0) - left.max(x);
            let color = blend(under, blend(fill, spark.color, glow), coverage);
            rects.push(ChromeRect {
                x,
                y,
                width: 1.0,
                height: 1.0,
                color,
            });
        }
    }
}

pub fn activity_animates(activity: Option<&TabActivity>) -> bool {
    activity.is_some_and(|activity| activity.state == ActivityState::Working)
}

fn tab_activity_rects(
    tab: &TabVisual,
    cell_w: f32,
    bar_h: f32,
    bottom: f32,
) -> Vec<ChromeRect> {
    let Some(activity) = &tab.activity else {
        return Vec::new();
    };
    let icon_slot = tab.width.min(cell_w);
    if icon_slot < 6.0 || bar_h < 8.0 {
        return Vec::new();
    }
    let left = (tab.x + 0.75 * icon_slot).ceil();
    let right = (tab.x + (1.5 * icon_slot).min(tab.width) - 1.0).floor();
    let icon_width = right - left;
    let bar_height = activity
        .progress
        .map_or(0.0, |_| (bar_h / 10.0).round().clamp(1.0, 3.0));
    let bar_y = bottom - bar_height;
    let mut rects = if activity.state == ActivityState::Working || icon_width < 1.0 {
        Vec::new()
    } else {
        let icon_size = icon_width.min(bar_y * 0.6);
        let dot = (icon_size / 5.0).round().max(1.0);
        let unit = (icon_size - dot) / 4.0;
        let x = left + (icon_width - icon_size) / 2.0;
        let y = (bar_y - icon_size) / 2.0;
        let pixels: &[(i16, i16)] = match activity.state {
            ActivityState::Paused => &[(1, 1), (1, 2), (1, 3), (3, 1), (3, 2), (3, 3)],
            ActivityState::Blocked => &[(1, 0), (2, 0), (3, 0), (3, 1), (2, 2), (2, 4)],
            ActivityState::Done => &[(0, 2), (1, 3), (2, 2), (3, 1), (4, 0)],
            ActivityState::Error => &[(2, 0), (2, 1), (2, 2), (2, 4)],
            ActivityState::Working => unreachable!(),
        };
        pixels
            .iter()
            .map(|&(col, row)| ChromeRect {
                x: (x + f32::from(col) * unit).round(),
                y: (y + f32::from(row) * unit).round(),
                width: dot,
                height: dot,
                color: activity.color,
            })
            .collect()
    };
    if let Some(progress) = activity.progress {
        let x = (tab.x + TAB_PROGRESS_INSET).round();
        let width = (tab.x + tab.width - TAB_PROGRESS_INSET).round() - x;
        if width <= 0.0 {
            return rects;
        }
        rects.push(ChromeRect {
            x,
            y: bar_y,
            width,
            height: bar_height,
            color: activity.track,
        });
        if progress > 0 {
            let width = (width * f32::from(progress) / 100.0).round().max(1.0);
            rects.push(ChromeRect {
                x,
                y: bar_y,
                width,
                height: bar_height,
                color: activity.color,
            });
        }
    }
    rects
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
    pub fill_is_block_cursor: bool,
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
    let cells = crate::text::chrome_cells(text, usize::MAX);
    let len = cells.len();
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
        cells,
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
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
    RowSnapshot {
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
        cells: {
            let mut cells = crate::text::chrome_cells(text, cols);
            cells.resize(cols, SmolStr::new_inline(" "));
            cells
        },
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
        has_link: vec![false; cols],
        underline_color: vec![None; cols],
        prompt_start: false,
    }
}

pub fn build_tab_bar_plan(
    entries: &[TabBarEntry<'_>],
    palette: &ColorPalette,
    new_tab_text: SmolStr,
    hovered_button: Option<TabBarHover>,
    maximized: bool,
    surface_w: f32,
    cell_w: f32,
) -> TabBarPlan {
    let active_bg = palette.bg;
    let base_bg = blend(palette.bg, palette.fg, 0.06);
    let inactive_bg = blend(palette.bg, palette.fg, 0.13);
    let hover_bg = blend(palette.bg, palette.fg, 0.21);
    let layout = build_tab_bar_layout(entries.len(), surface_w, cell_w);
    let margin = cell_w;
    let mut tooltip = None;
    let mut dragged_tab = None;
    let mut drop_slot = None;

    let tabs = entries
        .iter()
        .zip(layout.tabs.iter().copied())
        .enumerate()
        .filter_map(|(idx, (entry, region))| {
            let TabBarEntry::Tab(tab) = entry else {
                drop_slot = Some((region, palette.ansi[12]));
                return None;
            };
            let has_status_icon = tab
                .activity
                .is_some_and(|a| a.state != ActivityState::Working);
            let label_inset = if has_status_icon {
                1.5 * margin
            } else {
                margin
            };
            let max_label_chars =
                ((region.width - label_inset - margin) / cell_w).max(0.0) as usize;
            let label = truncate_label(tab.label, max_label_chars);
            if hovered_button == Some(TabBarHover::Tab(idx)) && region.width > 0.0 {
                let title_truncated = label != tab.label;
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
            let bg = if tab.active {
                active_bg
            } else if hovered_button == Some(TabBarHover::Tab(idx)) {
                hover_bg
            } else {
                inactive_bg
            };
            let drag_left = tab.drag_left.filter(|_| region.width > 0.0);
            let x = drag_left.map_or(region.x, |left| {
                left.clamp(0.0, (layout.new_tab_button.x - region.width).max(0.0))
            });
            let visual = TabVisual {
                x,
                width: region.width,
                bg,
                active: tab.active,
                label_x: x + label_inset,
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
            };
            if drag_left.is_some() {
                dragged_tab = Some(visual);
                None
            } else {
                Some(visual)
            }
        })
        .collect();

    let new_tab_button = TabBarButtonVisual {
        x: layout.new_tab_button.x,
        width: layout.new_tab_button.width,
        bg: Some(match hovered_button {
            Some(TabBarHover::NewTab) => hover_bg,
            _ => inactive_bg,
        }),
        label: crate::layout::truncate_command_label(
            &new_tab_text,
            (layout.new_tab_button.width / cell_w).floor() as usize,
        )
        .into(),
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
                    hover_bg
                }
            }),
        label: button_labels[i],
    });

    TabBarPlan {
        base_bg,
        divider: blend(palette.bg, palette.fg, 0.24),
        tabs,
        dragged_tab,
        drop_slot,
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
    let edge = (cell_w * 0.35)
        .round()
        .clamp(1.0, 6.0)
        .min(((surface_w - 2.0 * cell_w) * 0.5).max(0.0));
    let available_w = surface_w - 2.0 * edge;
    let max_chars = ((available_w - cell_w) / cell_w).max(1.0) as usize;
    let mut text = vec![truncate_label(label, max_chars.saturating_mul(8))];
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
    let mut bold_title_lines = 0;
    let emphasize_title = activity.is_some_and(|activity| {
        activity.state == ActivityState::Working || activity.progress.is_some()
    });
    for (index, text) in text.into_iter().enumerate() {
        let mut line = String::new();
        let mut line_width = 0;
        for grapheme in text.graphemes(true) {
            let width = crate::text::chrome_grapheme_width(grapheme);
            if line_width + width > max_chars && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_width = 0;
            }
            if width <= max_chars {
                line.push_str(grapheme);
                line_width += width;
            } else {
                line.push('\u{2026}');
                line_width += 1;
            }
            width_chars = width_chars.max(line_width);
        }
        if !line.is_empty() {
            lines.push(line);
        }
        if index == 0 && emphasize_title {
            bold_title_lines = lines.len();
        }
    }
    let width = ((width_chars + 1) as f32 * cell_w).min(available_w);
    TabTooltip {
        x: tab_x.clamp(edge, (surface_w - edge - width).max(edge)),
        width,
        lines,
        bold_title_lines,
    }
}

pub fn build_tab_bar_layout(
    tab_count: usize,
    surface_w: f32,
    cell_w: f32,
) -> TabBarLayout {
    let buttons_region_w = (cell_w * BUTTONS_REGION_CELLS).min(surface_w);
    let min_drag_region_w = cell_w * MIN_TITLEBAR_DRAG_CELLS;
    let tabs_region_w = (surface_w - buttons_region_w - min_drag_region_w).max(0.0);
    let new_tab_button_w = if tabs_region_w >= 4.0 * cell_w {
        4.0 * cell_w
    } else {
        0.0
    };
    let tabs_available_w = tabs_region_w - new_tab_button_w;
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
    let button_w = (cell_w * BUTTON_CELLS).min(surface_w / 3.0);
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

/// The reserved position uses the same slot widths as the bar with the
/// incoming tab in place, so shifting the other tabs does not move the hit
/// area.
pub fn tab_drop_slot_index(
    other_tabs: usize,
    surface_w: f32,
    cell_w: f32,
    x: f32,
) -> usize {
    build_tab_bar_layout(other_tabs + 1, surface_w, cell_w)
        .tabs
        .iter()
        .position(|slot| x < slot.x + slot.width)
        .unwrap_or(other_tabs)
}

pub fn tab_title_offset(cell_height: f32) -> f32 {
    // Most title glyphs carry more ink above the baseline.
    (cell_height * 0.1).round()
}

pub fn centered_ink_origin_x(
    region_x: f32,
    region_w: f32,
    ink_left: f32,
    ink_right: f32,
) -> f32 {
    region_x + (region_w - (ink_right - ink_left)) * 0.5 - ink_left
}

/// Clip a glyph to the horizontal extent of a centered control label.
pub fn label_glyph_span(
    x: f32,
    width: f32,
    control: Option<(f32, f32)>,
) -> Option<std::ops::Range<f32>> {
    let mut span = x..x + width;
    if let Some((left, right)) = control {
        span.start = span.start.max(left);
        span.end = span.end.min(right);
    }
    (span.start < span.end).then_some(span)
}

pub fn shape_chrome_label(
    font_system: &mut font41::FontSystem,
    text: &str,
    attrs: CellAttrs,
) -> Vec<font41::ShapedGlyph> {
    let cells = crate::text::chrome_cells(text, usize::MAX);
    font_system.shape_row(&cells, &vec![attrs; cells.len()])
}

pub fn fitted_ink_origin_y(
    origin_y: f32,
    region_h: f32,
    ink_top: f32,
    ink_bottom: f32,
) -> f32 {
    const EDGE_INSET: f32 = 1.0;

    if region_h <= EDGE_INSET * 2.0 || ink_bottom <= ink_top {
        return origin_y;
    }
    let minimum_offset = EDGE_INSET - ink_top;
    let maximum_offset = (region_h - EDGE_INSET - ink_bottom).max(minimum_offset);
    origin_y + 0.0_f32.clamp(minimum_offset, maximum_offset)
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

pub struct CellBackgroundSpan {
    pub left: f32,
    pub right: f32,
    pub color: Srgb<u8>,
    pub is_block_cursor: bool,
}

/// The right margin inherits the cell background but lies outside the cursor.
pub fn cell_background_spans(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    col: u32,
    painted: &PaintedCell,
    has_background_image: bool,
    (left, cell_width, surface_width): (f32, f32, f32),
) -> impl Iterator<Item = CellBackgroundSpan> + use<> {
    let right = left + cell_background_width(left, cell_width, surface_width);
    let cursor_right = right.min(left + cell_width);
    let (cell_right, margin) = if painted.fill_is_block_cursor && cursor_right < right {
        let underlying = resolve_painted_cell(snap, snap_row, row, col, None, has_background_image);
        (
            cursor_right,
            underlying.fill_bg.map(|color| CellBackgroundSpan {
                left: cursor_right,
                right,
                color,
                is_block_cursor: false,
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
        cursor_row == row && text_columns(snap_row, cursor_col).contains(&col)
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
        snap.palette.cursor.or_else(|| {
            if cell_attrs.contains(CellAttrs::HIDDEN) {
                default_cursor_color(snap, snap_row, col as usize)
            } else {
                Some(base_fg)
            }
        })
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
        fill_is_block_cursor: block_cursor_here && !active_match && !selected,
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

fn text_columns(
    row: &RowSnapshot,
    col: u32,
) -> std::ops::Range<u32> {
    if let Some(slice) = row.sized_text_at(col as usize) {
        return slice.col as u32..(slice.col + slice.width) as u32;
    }
    let anchor = if col > 0
        && row
            .cells
            .get(col as usize)
            .is_some_and(|cell| cell.is_empty())
        && row
            .cells
            .get(col as usize - 1)
            .is_some_and(|cell| !cell.is_empty() && cell != " ")
    {
        col - 1
    } else {
        col
    };
    let wide = row
        .cells
        .get(anchor as usize)
        .is_some_and(|cell| !cell.is_empty() && cell != " ")
        && row
            .cells
            .get(anchor as usize + 1)
            .is_some_and(|cell| cell.is_empty());
    anchor..anchor + 1 + u32::from(wide)
}

pub fn text_cursor(
    snap: &TermSnapshot,
    row: u32,
    col: u32,
) -> TextCursor {
    let snap_row = snap
        .rows
        .get(row as usize)
        .filter(|snap_row| snap_row.screen_row == row && !snap_row.sticky_prompt);
    let slice = snap_row.and_then(|snap_row| snap_row.sized_text_at(col as usize));
    if let Some(slice) = slice {
        let top = row as i32 - i32::from(slice.row_offset);
        TextCursor {
            rows: top..top + i32::from(slice.size.rows()),
            col: slice.col as u32,
            width: slice.width as u32,
        }
    } else {
        let columns = snap_row.map_or(col..col + 1, |row| text_columns(row, col));
        TextCursor {
            rows: row as i32..row as i32 + 1,
            col: columns.start,
            width: columns.end - columns.start,
        }
    }
}

/// The visible slice of a beam or underline on a single snapshot row.
pub fn bar_cursor_rect(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    column: u32,
    shape: CursorShape,
    layout: &FrameLayout,
) -> Option<([f32; 4], Srgb<u8>)> {
    if row.block_separator || row.sticky_prompt {
        return None;
    }
    let cell_width = crate::layout::physical_cell_width(row, layout);
    let x = layout.gutter_px + column as f32 * cell_width;
    let y = snapshot_row_y(row.screen_row, snap, layout);
    let height = layout.cell_h;
    let rect = match shape {
        CursorShape::Block => return None,
        CursorShape::Beam => [x, y, (cell_width * 0.12).max(2.0), height],
        CursorShape::Underline => {
            let thickness = (height * 0.12).max(2.0);
            let columns = row
                .sized_text_at(column as usize)
                .map_or(1, |slice| slice.width);
            [
                x,
                y + height - thickness,
                cell_width * columns as f32,
                thickness,
            ]
        }
    };
    let color = snap
        .palette
        .cursor
        .or_else(|| default_cursor_color(snap, row, column as usize))?;
    Some((rect, color))
}

fn default_cursor_color(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    col: usize,
) -> Option<Srgb<u8>> {
    let (fg, _, _) = resolve_dec_color_cell(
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
    let mut width = 0;
    let mut truncated_end = 0;
    let mut complete = true;
    for (start, grapheme) in label.grapheme_indices(true) {
        width += crate::text::chrome_grapheme_width(grapheme);
        if width > max_chars {
            complete = false;
            break;
        }
        if width <= max_chars.saturating_sub(2) {
            truncated_end = start + grapheme.len();
        }
    }
    if complete {
        return label.to_string();
    }
    if max_chars <= 1 {
        return "\u{2026}".repeat(max_chars);
    }
    format!("{}\u{2026} ", &label[..truncated_end])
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
            status_display: terminal41::StatusDisplayKind::None,
            drcs_glyphs: Default::default(),
            drcs_generation: 0,
            dec_color,
            palette,
            search_active: false,
            search: None,
            cursor: None,
            input_caret: None,
            cursor_style: CursorStyle::default(),
            screen_reverse: false,
            on_alt_screen: false,
            command_editor_hidden: false,
            mouse_tracking: terminal41::MouseTracking::Off,
            synchronized_update_active: false,
            synchronized_scene: None,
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
            selection_row: None,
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
        assert_eq!(painted.fill_bg, Some(snap.palette.fg));
        assert_ne!(painted.fill_bg, Some(snap.palette.bg));
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            assert_eq!(
                painted.fill_bg,
                bar_cursor_rect(snap, row, 0, shape, &layout).map(|(_, color)| color)
            );
        }

        let mut fonts = font41::FontSystem::new(None, 16.0, 1);
        let glyphs =
            crate::text::collect_row_glyphs(&mut fonts, snap, row, 0, 3, snap.cursor, false, false);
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
                    TabBarEntry::Tab(crate::TabInfo {
                        label: "Idle tab",
                        active: true,
                        activity: None,
                        drag_left: None,
                    }),
                    TabBarEntry::Tab(crate::TabInfo {
                        label: "Build tab",
                        active: false,
                        activity: Some(&activity),
                        drag_left: None,
                    }),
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
            assert!(tab_activity_rects(idle, 10.0, 20.0, 20.0).is_empty());
            let rects = tab_activity_rects(busy, 10.0, 20.0, 19.0);
            let [track, fill] = rects.as_slice() else {
                panic!("expected a progress bar without dots");
            };
            assert_eq!(fill.color, palette.fg);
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
        let window_hover = build_tab_bar_plan(
            &[],
            &palette,
            "+".into(),
            Some(TabBarHover::Maximize),
            false,
            200.0,
            10.0,
        );
        assert_eq!(hovered.new_tab_button.bg, window_hover.buttons[1].bg);
    }

    #[test]
    fn new_tab_labels_and_their_ink_fit_the_hit_region() {
        let palette = ColorPalette::default();
        for label in ["Open new tab", "\u{754c}\u{754c}\u{754c}"] {
            let plan = build_tab_bar_plan(&[], &palette, label.into(), None, false, 200.0, 10.0);
            let button = plan.new_tab_button;
            assert!(button.label.ends_with('\u{2026}'));
            assert!(crate::text::chrome_cells(&button.label, usize::MAX).len() <= 4);
            let left = button.x;
            let right = left + button.width;
            assert_eq!(
                label_glyph_span(left - 2.0, button.width + 4.0, Some((left, right))),
                Some(left..right)
            );
        }
    }

    #[test]
    fn narrow_title_bars_keep_every_visible_control_clickable() {
        for cells in [1, 8, 9, 10, 12, 13, 16, 24] {
            let width = cells as f32 * 10.0;
            let layout = build_tab_bar_layout(2, width, 10.0);
            for region in layout
                .buttons
                .iter()
                .chain(std::iter::once(&layout.new_tab_button))
            {
                if region.width > 0.0 {
                    let center = region.x + region.width * 0.5;
                    assert!((0.0..width).contains(&center));
                    assert_eq!(layout.hover_at(center), region.button);
                }
            }
        }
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
    fn dragged_tab_keeps_its_position_when_the_order_changes() {
        let palette = ColorPalette::default();
        let mut tabs = [
            TabBarEntry::Tab(crate::TabInfo {
                label: "Dragged",
                active: true,
                activity: None,
                drag_left: Some(45.0),
            }),
            TabBarEntry::Tab(crate::TabInfo {
                label: "Neighbor",
                active: false,
                activity: None,
                drag_left: None,
            }),
        ];
        let build = |tabs: &[TabBarEntry<'_>]| {
            build_tab_bar_plan(tabs, &palette, "+".into(), None, false, 360.0, 10.0)
        };
        let check_drag = |tabs: &[TabBarEntry<'_>], neighbor_x| {
            let plan = build(tabs);
            assert_eq!(plan.tabs.len(), 1);
            assert_eq!(plan.tabs[0].x, neighbor_x);
            let dragged = plan.dragged_tab.unwrap();
            assert_eq!(dragged.x, 45.0);
            assert_eq!(dragged.label_x, 55.0);
        };

        check_drag(&tabs, 100.0);
        tabs.swap(0, 1);
        check_drag(&tabs, 0.0);

        let TabBarEntry::Tab(tab) = &mut tabs[1] else {
            unreachable!();
        };
        tab.drag_left = Some(300.0);
        let plan = build(&tabs);
        let dragged = plan.dragged_tab.unwrap();
        assert_eq!(dragged.x + dragged.width, plan.new_tab_button.x);

        let TabBarEntry::Tab(tab) = &mut tabs[1] else {
            unreachable!();
        };
        tab.drag_left = None;
        let plan = build(&tabs);
        assert!(plan.dragged_tab.is_none());
        assert_eq!(plan.tabs[1].x, 100.0);
    }

    #[test]
    fn drop_preview_reserves_the_slot_under_the_pointer() {
        let palette = ColorPalette::default();
        let before = TabBarEntry::Tab(crate::TabInfo {
            label: "Before",
            active: true,
            activity: None,
            drag_left: None,
        });
        let after = TabBarEntry::Tab(crate::TabInfo {
            label: "After",
            active: false,
            activity: None,
            drag_left: None,
        });
        let entries = [before, TabBarEntry::DropSlot, after];
        let plan = build_tab_bar_plan(&entries, &palette, "+".into(), None, false, 460.0, 10.0);
        let (slot, _) = plan.drop_slot.unwrap();
        assert_eq!((slot.x, slot.width), (100.0, 100.0));
        assert_eq!(plan.tabs[1].x, 200.0);
        assert_eq!(plan.new_tab_button.x, 300.0);
        assert_eq!(tab_drop_slot_index(2, 460.0, 10.0, 99.0), 0);
        assert_eq!(tab_drop_slot_index(2, 460.0, 10.0, 100.0), 1);
        assert_eq!(tab_drop_slot_index(2, 460.0, 10.0, 199.0), 1);
        assert_eq!(tab_drop_slot_index(2, 460.0, 10.0, 200.0), 2);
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
            TabBarEntry::Tab(crate::TabInfo {
                label: "Shell",
                active: true,
                activity: None,
                drag_left: None,
            }),
            TabBarEntry::Tab(crate::TabInfo {
                label: &title,
                active: false,
                activity: None,
                drag_left: None,
            }),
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
            let tabs = [TabBarEntry::Tab(crate::TabInfo {
                label: &title,
                active: true,
                activity: None,
                drag_left: None,
            })];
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
        let tabs = [TabBarEntry::Tab(crate::TabInfo {
            label: &title,
            active: true,
            activity: None,
            drag_left: None,
        })];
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
        assert_eq!(tooltip.lines.len(), 4);
        assert_eq!(tooltip.width, 390.0);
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
                .all(|line| crate::text::chrome_cells(line, usize::MAX).len() <= 38)
        );
    }

    #[test]
    fn tab_tooltip_bolds_only_wrapped_title_lines_for_work_or_progress() {
        let title = "A title that wraps";
        for (state, progress, status, bold) in [
            (ActivityState::Working, Some(0), "Working (0%)", true),
            (ActivityState::Working, None, "Working", true),
            (ActivityState::Paused, Some(50), "Paused (50%)", true),
            (ActivityState::Paused, None, "Paused", false),
        ] {
            let activity = TabActivity {
                state,
                progress,
                detail: Some("Building".to_owned()),
            };
            let tooltip = build_tab_tooltip(title, Some(&activity), 0.0, 100.0, 10.0);
            assert_eq!(tooltip.lines[..3].concat(), title);
            assert_eq!(tooltip.lines[3..].concat(), format!("{status}Building"));
            for index in 0..tooltip.lines.len() {
                assert_eq!(
                    tooltip.line_attrs(index).contains(CellAttrs::BOLD),
                    bold && index < 3,
                    "{status}, line {index}"
                );
            }
        }
    }

    #[test]
    fn tab_tooltip_stays_inside_the_right_window_edge() {
        let title = "a".repeat(35);
        let tabs = [
            TabBarEntry::Tab(crate::TabInfo {
                label: "Shell",
                active: true,
                activity: None,
                drag_left: None,
            }),
            TabBarEntry::Tab(crate::TabInfo {
                label: &title,
                active: false,
                activity: None,
                drag_left: None,
            }),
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
        assert_eq!(tooltip.x + tooltip.width, 496.0);
        assert!(tooltip.x < plan.tabs[1].x);
    }

    #[test]
    fn narrow_tabs_keep_labels_within_their_text_budget() {
        for max_chars in 0..=3 {
            assert!(truncate_label("title", max_chars).graphemes(true).count() <= max_chars);
        }
        let tabs = [TabBarEntry::Tab(crate::TabInfo {
            label: "title",
            active: true,
            activity: None,
            drag_left: None,
        })];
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
