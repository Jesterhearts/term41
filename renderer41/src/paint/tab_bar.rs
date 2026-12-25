use std::time::Duration;

use config41::ColorPalette;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;
use terminal41::ActivityState;
use terminal41::TabActivity;
use unicode_segmentation::UnicodeSegmentation;

use super::ChromeLabelSpec;
use crate::TabBarEntry;
use crate::TabBarHover;
use crate::card::card_gap;
use crate::tab_ui::BUTTON_CELLS;
use crate::tab_ui::BUTTONS_REGION_CELLS;
use crate::tab_ui::MIN_TITLEBAR_DRAG_CELLS;
use crate::text::blend;
use crate::text::has_text_contrast;
use crate::text::label_columns;
use crate::text::measured_cells;
use crate::text::truncate_label;

const MAX_TAB_WIDTH: f32 = 30.0;
const NEW_TAB_BUTTON_CELLS: f32 = 4.0;

pub struct TabBarPlan {
    base_bg: Srgb<u8>,
    divider: Srgb<u8>,
    pub label_fg: Srgb<u8>,
    pub tabs: Vec<TabVisual>,
    pub dragged_tab: Option<TabVisual>,
    drop_slot: Option<(TabBarRegion, Srgb<u8>)>,
    pub new_tab_button: TabBarButtonVisual,
    pub buttons: [WindowButtonVisual; 3],
    pub tooltip: Option<TabTooltip>,
}

impl TabBarPlan {
    pub fn spark_animates(
        &self,
        surface: (f32, f32),
        tab_bar_h: f32,
    ) -> bool {
        self.tabs.iter().chain(&self.dragged_tab).any(|tab| {
            tab.activity
                .as_ref()
                .is_some_and(|activity| activity.state == ActivityState::Working)
                && tab_spark_bounds_visible(tab.x, tab.width, tab.active, surface, tab_bar_h)
        })
    }
}

#[derive(Default)]
pub struct PaintedTabBar {
    pub tooltip: Option<TabTooltip>,
    pub spark_animates: bool,
}

pub struct TabTooltip {
    pub x: f32,
    pub width: f32,
    pub lines: Vec<String>,
    label_specs: Vec<ChromeLabelSpec>,
}

impl TabTooltip {
    pub fn new(
        x: f32,
        width: f32,
        lines: Vec<String>,
        bold_title_lines: usize,
        cell: (f32, f32),
    ) -> Self {
        let (cell_w, cell_h) = cell;
        let label_specs = (0..lines.len())
            .map(|index| ChromeLabelSpec {
                x: x + cell_w * 0.5,
                y: cell_h * (0.25 + index as f32),
                centered_width: None,
                fitted_height: Some(cell_h),
                attrs: if index < bold_title_lines {
                    CellAttrs::BOLD
                } else {
                    CellAttrs::empty()
                },
            })
            .collect();
        Self {
            x,
            width,
            lines,
            label_specs,
        }
    }

    pub fn line_attrs(
        &self,
        index: usize,
    ) -> CellAttrs {
        self.label_specs[index].attrs
    }

    pub fn labels(
        &self,
        panel_y: f32,
    ) -> impl Iterator<Item = (&str, ChromeLabelSpec)> {
        self.lines
            .iter()
            .zip(&self.label_specs)
            .map(move |(line, &spec)| {
                (
                    line.as_str(),
                    ChromeLabelSpec {
                        y: panel_y + spec.y,
                        ..spec
                    },
                )
            })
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

pub struct TabStatusIndicator {
    pub label: &'static str,
    pub label_spec: ChromeLabelSpec,
    pub color: Srgb<u8>,
}

pub struct TabVisual {
    pub x: f32,
    pub width: f32,
    bg: Srgb<u8>,
    active: bool,
    pub indicator: Option<TabStatusIndicator>,
    pub label: String,
    pub label_spec: ChromeLabelSpec,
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
    let (top, bottom) = tab_vertical_bounds(height, tab.active);
    let left = tab.x.round();
    let right = (tab.x + tab.width).round();
    let (gap, flare) = tab_side_metrics(right - left, cell_w, height);
    let side_length = (bottom - top).hypot(flare);
    let top_left = left + gap + flare;
    let top_width = right - gap - flare - top_left;
    let path_length = 2.0 * side_length + top_width;
    let activity_rects = tab_activity_rects(tab, height, bottom);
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

/// Check spark visibility when the caller has not built a tab bar paint plan.
pub fn tab_spark_animates(
    entries: &[TabBarEntry<'_>],
    surface: (f32, f32),
    cell_w: f32,
    tab_bar_h: f32,
) -> bool {
    let layout = build_tab_bar_layout(entries.len(), surface.0, cell_w);
    entries.iter().zip(&layout.tabs).any(|(entry, region)| {
        let TabBarEntry::Tab(tab) = entry else {
            return false;
        };
        activity_animates(tab.activity)
            && tab_spark_bounds_visible(
                tab_left(tab.drag_left, region, &layout),
                region.width,
                tab.active,
                surface,
                tab_bar_h,
            )
    })
}

fn tab_spark_bounds_visible(
    x: f32,
    width: f32,
    active: bool,
    (surface_w, surface_h): (f32, f32),
    tab_bar_h: f32,
) -> bool {
    let left = x.round().max(0.0);
    let right = (x + width).round().min(surface_w);
    let (top, bottom) = tab_vertical_bounds(tab_bar_h, active);
    right > left && bottom.min(surface_h) > top
}

fn tab_vertical_bounds(
    height: f32,
    active: bool,
) -> (f32, f32) {
    let top = (height * 0.15).round();
    let bottom = height - if active { 0.0 } else { 1.0 };
    (top, bottom)
}

fn tab_side_metrics(
    width: f32,
    cell_w: f32,
    height: f32,
) -> (f32, f32) {
    let gap = (height * 0.04).min(width * 0.15);
    let flare = (width - 2.0 * gap).min(2.0 * cell_w) * 0.3;
    (gap, flare)
}

fn tab_activity_rects(
    tab: &TabVisual,
    bar_h: f32,
    bottom: f32,
) -> Vec<ChromeRect> {
    let Some(activity) = &tab.activity else {
        return Vec::new();
    };
    let Some(progress) = activity.progress else {
        return Vec::new();
    };
    if bar_h < 8.0 {
        return Vec::new();
    }
    let x = (tab.x + TAB_PROGRESS_INSET).round();
    let width = (tab.x + tab.width - TAB_PROGRESS_INSET).round() - x;
    if width <= 0.0 {
        return Vec::new();
    }
    let bar_height = (bar_h / 10.0).round().clamp(1.0, 3.0);
    let bar_y = bottom - bar_height;
    let mut rects = vec![ChromeRect {
        x,
        y: bar_y,
        width,
        height: bar_height,
        color: activity.track,
    }];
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
    rects
}

pub struct TabBarButtonVisual {
    pub x: f32,
    pub width: f32,
    pub bg: Option<Srgb<u8>>,
    pub label: SmolStr,
    pub label_spec: ChromeLabelSpec,
}

pub struct WindowButtonVisual {
    pub x: f32,
    pub width: f32,
    pub bg: Option<Srgb<u8>>,
    pub label: &'static str,
    pub label_spec: ChromeLabelSpec,
}

fn tab_bar_backgrounds(
    bg: Srgb<u8>,
    label_fg: Srgb<u8>,
) -> [Srgb<u8>; 5] {
    [0.0, 0.06, 0.13, 0.21, 0.24].map(|tint| blend(bg, label_fg, tint))
}

fn close_hover_background(
    label_fg: Srgb<u8>,
    base_bg: Srgb<u8>,
    hover_bg: Srgb<u8>,
) -> Srgb<u8> {
    // Centered glyphs can overlap the rounded edge, so use the same readable
    // foreground over the red fill and over the surrounding bar.
    let red = Srgb::new(200, 50, 50);
    [red, blend(base_bg, red, 0.5)]
        .into_iter()
        .find(|&bg| has_text_contrast(label_fg, bg))
        .unwrap_or(hover_bg)
}

pub fn build_tab_bar_plan(
    entries: &[TabBarEntry<'_>],
    palette: &ColorPalette,
    new_tab_text: SmolStr,
    hovered_button: Option<TabBarHover>,
    maximized: bool,
    surface_w: f32,
    fonts: &mut FontSystem,
) -> TabBarPlan {
    let cell_w = fonts.cell_width() as f32;
    // OSC 10 and 11 can set both colors independently. Keep the bar readable
    // even when a terminal command sets the two colors to the same value.
    let backgrounds = tab_bar_backgrounds(palette.bg, palette.fg);
    let (label_fg, [active_bg, base_bg, inactive_bg, hover_bg, divider]) = if backgrounds
        .into_iter()
        .all(|bg| has_text_contrast(palette.fg, bg))
    {
        (palette.fg, backgrounds)
    } else {
        let fg = config41::default_fg();
        (fg, tab_bar_backgrounds(config41::default_bg(), fg))
    };
    let layout = build_tab_bar_layout(entries.len(), surface_w, cell_w);
    let cell_h = fonts.cell_height() as f32;
    let bar_h = crate::layout::tab_bar_height(fonts.cell_height()) as f32;
    let label_y = ((bar_h - cell_h) * 0.5).round();
    let control = ChromeLabelSpec {
        x: 0.0,
        y: label_y,
        centered_width: None,
        fitted_height: Some(cell_h),
        attrs: CellAttrs::empty(),
    };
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
            let bg = if tab.active {
                active_bg
            } else if hovered_button == Some(TabBarHover::Tab(idx)) {
                hover_bg
            } else {
                inactive_bg
            };
            let drag_left = tab.drag_left.filter(|_| region.width > 0.0);
            let x = tab_left(drag_left, &region, &layout);
            let activity = tab
                .activity
                .map(|activity| tab_activity(activity, palette, bg, label_fg));
            let title_y = label_y + tab_title_offset(cell_h);
            let indicator = activity.as_ref().and_then(|activity| {
                tab_status_indicator(
                    activity,
                    x,
                    region.width,
                    cell_w,
                    bar_h,
                    ChromeLabelSpec {
                        y: title_y,
                        ..control
                    },
                )
            });
            let (label_inset, label) = tab_label(
                tab,
                region.width,
                indicator
                    .as_ref()
                    .map(|indicator| indicator.label_spec.x - x),
                fonts,
            );
            if hovered_button == Some(TabBarHover::Tab(idx)) && region.width > 0.0 {
                let title_truncated = label != tab.label;
                if title_truncated || tab.activity.is_some() {
                    tooltip = Some(build_tab_tooltip(
                        tab.label,
                        tab.activity,
                        region.x,
                        surface_w,
                        fonts,
                    ));
                }
            }
            let visual = TabVisual {
                x,
                width: region.width,
                bg,
                active: tab.active,
                indicator,
                label_spec: ChromeLabelSpec {
                    x: x + label_inset,
                    y: title_y,
                    ..control
                },
                label,
                activity,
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
        label_spec: ChromeLabelSpec {
            x: layout.new_tab_button.x,
            centered_width: Some(layout.new_tab_button.width),
            ..control
        },
        width: layout.new_tab_button.width,
        bg: Some(match hovered_button {
            Some(TabBarHover::NewTab) => hover_bg,
            _ => inactive_bg,
        }),
        label: truncate_label(
            fonts,
            CellAttrs::empty(),
            &new_tab_text,
            (layout.new_tab_button.width / cell_w).floor() as usize,
        )
        .into(),
    };

    let buttons = window_buttons(
        &layout,
        hovered_button,
        maximized,
        label_fg,
        base_bg,
        hover_bg,
        control,
    );

    TabBarPlan {
        base_bg,
        divider,
        label_fg,
        tabs,
        dragged_tab,
        drop_slot,
        new_tab_button,
        buttons,
        tooltip,
    }
}

fn status_indicator_label(state: ActivityState) -> Option<&'static str> {
    match state {
        ActivityState::Working => None,
        // U+23F8 defaults to text presentation, so font41 keeps it monochrome
        // and tints it with the tab activity color.
        ActivityState::Paused => Some("\u{23F8}"),
        ActivityState::Blocked => Some("?"),
        ActivityState::Done => Some("\u{2713}"),
        ActivityState::Error => Some("!"),
    }
}

fn tab_status_indicator(
    activity: &ActivityVisual,
    x: f32,
    width: f32,
    cell_w: f32,
    bar_h: f32,
    control: ChromeLabelSpec,
) -> Option<TabStatusIndicator> {
    let label = status_indicator_label(activity.state)?;
    let (gap, flare) = tab_side_metrics(width, cell_w, bar_h);
    let top_inset = gap + flare;
    if width - 2.0 * top_inset < cell_w {
        return None;
    }
    // Align with normal tab titles when a full left margin fits, and center
    // inside narrow titleless tabs so the glyph stays inside the flat top span.
    let slot_x = if width >= 3.0 * cell_w {
        (x + cell_w).clamp(x + top_inset, x + width - top_inset - cell_w)
    } else {
        x + (width - cell_w) * 0.5
    };
    Some(TabStatusIndicator {
        label,
        label_spec: ChromeLabelSpec {
            x: slot_x,
            centered_width: Some(cell_w),
            ..control
        },
        color: activity.color,
    })
}

fn tab_label(
    tab: &crate::TabInfo<'_>,
    width: f32,
    indicator_inset: Option<f32>,
    fonts: &mut FontSystem,
) -> (f32, String) {
    let cell_w = fonts.cell_width() as f32;
    let margin = cell_w;
    let label_inset = indicator_inset.map_or(margin, |inset| inset + 1.5 * cell_w);
    let max_label_cells = ((width - label_inset - margin) / cell_w).max(0.0) as usize;
    let label = truncate_label(fonts, CellAttrs::empty(), tab.label, max_label_cells);
    (label_inset, label)
}

fn tab_activity(
    activity: &terminal41::TabActivity,
    palette: &ColorPalette,
    bg: Srgb<u8>,
    label_fg: Srgb<u8>,
) -> ActivityVisual {
    let color = match activity.state {
        ActivityState::Working => label_fg,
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
}

fn window_buttons(
    layout: &TabBarLayout,
    hovered_button: Option<TabBarHover>,
    maximized: bool,
    label_fg: Srgb<u8>,
    base_bg: Srgb<u8>,
    hover_bg: Srgb<u8>,
    control: ChromeLabelSpec,
) -> [WindowButtonVisual; 3] {
    let button_labels = [
        "\u{1F5D5}",
        if maximized { "\u{1F5D7}" } else { "\u{1F5D6}" },
        "\u{1F5D9}",
    ];
    core::array::from_fn(|i| WindowButtonVisual {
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
                    close_hover_background(label_fg, base_bg, hover_bg)
                } else {
                    hover_bg
                }
            }),
        label: button_labels[i],
        label_spec: ChromeLabelSpec {
            x: layout.buttons[i].x,
            centered_width: Some(layout.buttons[i].width),
            ..control
        },
    })
}

fn tab_left(
    drag_left: Option<f32>,
    region: &TabBarRegion,
    layout: &TabBarLayout,
) -> f32 {
    drag_left.map_or(region.x, |left| {
        left.clamp(0.0, (layout.new_tab_button.x - region.width).max(0.0))
    })
}

fn build_tab_tooltip(
    label: &str,
    activity: Option<&TabActivity>,
    tab_x: f32,
    surface_w: f32,
    fonts: &mut FontSystem,
) -> TabTooltip {
    let cell_w = fonts.cell_width() as f32;
    let edge = (cell_w * 0.35)
        .round()
        .clamp(1.0, 6.0)
        .min(((surface_w - 2.0 * cell_w) * 0.5).max(0.0));
    let available_w = surface_w - 2.0 * edge;
    let max_cells = ((available_w - cell_w) / cell_w).max(1.0) as usize;
    let emphasize_title = activity.is_some_and(|activity| {
        activity.state == ActivityState::Working || activity.progress.is_some()
    });
    let title_attrs = if emphasize_title {
        CellAttrs::BOLD
    } else {
        CellAttrs::empty()
    };
    let mut text = vec![truncate_label(
        fonts,
        title_attrs,
        label,
        max_cells.saturating_mul(8),
    )];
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
            text.push(truncate_label(
                fonts,
                CellAttrs::empty(),
                detail,
                max_cells.saturating_mul(3),
            ));
        }
    }
    let mut width_cells = 0;
    let mut lines = Vec::new();
    let mut bold_title_lines = 0;
    for (index, text) in text.into_iter().enumerate() {
        let attrs = if index == 0 {
            title_attrs
        } else {
            CellAttrs::empty()
        };
        let mut line = String::new();
        let mut line_width = 0;
        for grapheme in text.graphemes(true) {
            let width = label_columns(fonts, attrs, grapheme);
            if line_width + width > max_cells && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_width = 0;
            }
            if width <= max_cells {
                line.push_str(grapheme);
                line_width += width;
            } else {
                line.push(if label_columns(fonts, attrs, "\u{2026}") == 1 {
                    '\u{2026}'
                } else {
                    '.'
                });
                line_width += 1;
            }
            width_cells = width_cells.max(line_width);
        }
        if !line.is_empty() {
            lines.push(line);
        }
        if index == 0 && emphasize_title {
            bold_title_lines = lines.len();
        }
    }
    let width = ((width_cells + 1) as f32 * cell_w).min(available_w);
    let x = tab_x.clamp(edge, (surface_w - edge - width).max(edge));
    TabTooltip::new(
        x,
        width,
        lines,
        bold_title_lines,
        (cell_w, fonts.cell_height() as f32),
    )
}

pub fn build_tab_bar_layout(
    tab_count: usize,
    surface_w: f32,
    cell_w: f32,
) -> TabBarLayout {
    let buttons_region_w = (cell_w * BUTTONS_REGION_CELLS).min(surface_w);
    let min_drag_region_w = cell_w * MIN_TITLEBAR_DRAG_CELLS;
    let tabs_region_w = (surface_w - buttons_region_w - min_drag_region_w).max(0.0);
    let new_tab_button_w = if tabs_region_w >= (tab_count as f32 + NEW_TAB_BUTTON_CELLS) * cell_w {
        NEW_TAB_BUTTON_CELLS * cell_w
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
    let cells = measured_cells(text, usize::MAX, |g| label_columns(font_system, attrs, g));
    font_system.shape_uniform_row(&cells, attrs)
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

#[cfg(test)]
mod tests {
    use smol_str::ToSmolStr;

    use super::*;

    fn test_fonts() -> FontSystem {
        let mut fonts = FontSystem::embedded(18.0, 1);
        fonts.set_cell_dimensions(10, fonts.cell_height()).unwrap();
        fonts
    }

    #[test]
    fn centered_ink_origin_centers_visible_bounds_in_region() {
        let origin = centered_ink_origin_x(100.0, 40.0, 3.0, 11.0);

        assert_eq!(origin, 113.0);
        assert_eq!(origin + (3.0 + 11.0) * 0.5, 120.0);
    }

    #[test]
    fn tab_bar_labels_contrast_with_tabs_and_controls() {
        let gray = Srgb::new(125, 136, 155);
        let dark = ColorPalette::default();
        let light = ColorPalette {
            fg: Srgb::new(35, 40, 45),
            bg: Srgb::new(240, 238, 232),
            ..dark.clone()
        };
        let matching = ColorPalette {
            fg: gray,
            bg: gray,
            ..dark.clone()
        };
        let tabs = [
            TabBarEntry::Tab(crate::TabInfo {
                label: "Shell",
                active: true,
                activity: None,
                drag_left: Some(20.0),
            }),
            TabBarEntry::Tab(crate::TabInfo {
                label: "Build",
                active: false,
                activity: None,
                drag_left: None,
            }),
        ];
        for (palette, expected_fg) in [(&dark, dark.fg), (&light, light.fg), (&matching, dark.fg)] {
            for hover in [
                None,
                Some(TabBarHover::Tab(1)),
                Some(TabBarHover::NewTab),
                Some(TabBarHover::Minimize),
                Some(TabBarHover::Maximize),
                Some(TabBarHover::Close),
            ] {
                let plan = build_tab_bar_plan(
                    &tabs,
                    palette,
                    "+".into(),
                    hover,
                    false,
                    460.0,
                    &mut test_fonts(),
                );
                assert_eq!(plan.label_fg, expected_fg);
                let backgrounds = [
                    plan.base_bg,
                    plan.divider,
                    plan.tabs[0].bg,
                    plan.dragged_tab.unwrap().bg,
                    plan.new_tab_button.bg.unwrap(),
                ]
                .into_iter()
                .chain(plan.buttons.into_iter().filter_map(|button| button.bg));
                for bg in backgrounds {
                    assert!(has_text_contrast(plan.label_fg, bg), "{hover:?}: {bg:?}");
                }
            }
        }
    }

    #[test]
    fn label_fit_moves_top_edge_inside_row() {
        assert_eq!(fitted_ink_origin_y(0.0, 28.0, -0.5, 18.0), 1.5);
    }

    #[test]
    fn label_fit_prefers_top_inset_when_ink_is_taller_than_row() {
        assert_eq!(fitted_ink_origin_y(0.0, 10.0, -3.0, 12.0), 4.0);
    }

    #[test]
    fn spark_visibility_uses_the_clipped_dragged_tab_in_the_plan() {
        let activity = TabActivity {
            state: ActivityState::Working,
            progress: None,
            detail: None,
        };
        let tabs = [
            TabBarEntry::DropSlot,
            TabBarEntry::Tab(crate::TabInfo {
                label: "Build",
                active: true,
                activity: Some(&activity),
                drag_left: Some(20.0),
            }),
        ];
        let mut fonts = test_fonts();
        let plan = build_tab_bar_plan(
            &tabs,
            &ColorPalette::default(),
            "+".into(),
            None,
            false,
            400.0,
            &mut fonts,
        );
        assert!(plan.tabs.is_empty());
        let dragged = plan.dragged_tab.as_ref().unwrap();
        let left = dragged.x.round();
        let top = tab_vertical_bounds(20.0, true).0;
        assert!(left > 0.0);
        assert!(!plan.spark_animates((left, 400.0), 20.0));
        assert!(!plan.spark_animates((400.0, top), 20.0));
        assert!(plan.spark_animates((left + 20.0, top + 1.0), 20.0));
        let cell_w = fonts.cell_width() as f32;
        assert!(!tab_spark_animates(&tabs, (400.0, top), cell_w, 20.0));
        assert!(tab_spark_animates(&tabs, (400.0, top + 1.0), cell_w, 20.0));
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
                &mut test_fonts(),
            );
            let [idle, busy] = plan.tabs.as_slice() else {
                panic!("expected two tabs");
            };
            assert!(tab_activity_rects(idle, 20.0, 20.0).is_empty());
            let rects = tab_activity_rects(busy, 20.0, 19.0);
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
        let normal = build_tab_bar_plan(
            &[],
            &palette,
            '🞦'.to_smolstr(),
            None,
            false,
            200.0,
            &mut test_fonts(),
        );
        let hovered = build_tab_bar_plan(
            &[],
            &palette,
            '🞦'.to_smolstr(),
            Some(TabBarHover::NewTab),
            false,
            200.0,
            &mut test_fonts(),
        );

        assert_ne!(normal.new_tab_button.bg, hovered.new_tab_button.bg);
        let window_hover = build_tab_bar_plan(
            &[],
            &palette,
            "+".into(),
            Some(TabBarHover::Maximize),
            false,
            200.0,
            &mut test_fonts(),
        );
        assert_eq!(hovered.new_tab_button.bg, window_hover.buttons[1].bg);
    }

    #[test]
    fn new_tab_labels_and_their_ink_fit_the_hit_region() {
        let palette = ColorPalette::default();
        for label in ["Open new tab", "\u{754c}\u{754c}\u{754c}"] {
            let plan = build_tab_bar_plan(
                &[],
                &palette,
                label.into(),
                None,
                false,
                200.0,
                &mut test_fonts(),
            );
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
    fn widening_past_the_new_tab_threshold_keeps_existing_tabs_clickable() {
        let cell_w = 8.0;
        for tab_count in [1, 2, 5] {
            let button_threshold = 16 + tab_count;
            for cells in 15..=button_threshold {
                let layout = build_tab_bar_layout(tab_count, cells as f32 * cell_w, cell_w);
                for (i, tab) in layout.tabs.iter().enumerate() {
                    assert_eq!(
                        layout.hover_at(tab.x + tab.width * 0.5),
                        Some(TabBarHover::Tab(i))
                    );
                }
                let button = layout.new_tab_button;
                if cells == button_threshold {
                    assert_eq!(
                        layout.hover_at(button.x + button.width * 0.5),
                        Some(TabBarHover::NewTab)
                    );
                } else {
                    assert_eq!(button.width, 0.0);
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
            build_tab_bar_plan(
                tabs,
                &palette,
                "+".into(),
                None,
                false,
                360.0,
                &mut test_fonts(),
            )
        };
        let check_drag = |tabs: &[TabBarEntry<'_>], neighbor_x| {
            let plan = build(tabs);
            assert_eq!(plan.tabs.len(), 1);
            assert_eq!(plan.tabs[0].x, neighbor_x);
            let dragged = plan.dragged_tab.unwrap();
            assert_eq!(dragged.x, 45.0);
            assert_eq!(dragged.label_spec.x, 55.0);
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
        let plan = build_tab_bar_plan(
            &entries,
            &palette,
            "+".into(),
            None,
            false,
            460.0,
            &mut test_fonts(),
        );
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
            let plan = build_tab_bar_plan(
                &tabs,
                &palette,
                "+".into(),
                hover,
                false,
                1000.0,
                &mut test_fonts(),
            );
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
                &mut test_fonts(),
            );
            assert_eq!(
                plan.tooltip.is_some(),
                clipped,
                "title={title:?}, width={width}"
            );
        }
    }

    #[test]
    fn wide_ellipsis_uses_two_cells_in_titles_tooltips_and_shaping() {
        let mut fonts = test_fonts();
        fonts.set_cell_dimensions(5, fonts.cell_height()).unwrap();
        let attrs = CellAttrs::empty();
        let title = truncate_label(&mut fonts, attrs, "abcdef", 4);
        assert_eq!(title, "ab\u{2026}");
        let tooltip = build_tab_tooltip(&title, None, 0.0, 100.0, &mut fonts);
        assert_eq!(tooltip.width, 25.0);
        let shaped = shape_chrome_label(&mut fonts, "ab\u{2026}c", attrs);
        assert_eq!(shaped.last().unwrap().col, 4);
        let wrapped = build_tab_tooltip("ab\u{2026}c", None, 0.0, 24.0, &mut fonts);
        assert_eq!(wrapped.lines, ["ab", "\u{2026}c"]);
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
            &mut test_fonts(),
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
            let tooltip = build_tab_tooltip(title, Some(&activity), 0.0, 100.0, &mut test_fonts());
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
            &mut test_fonts(),
        );
        let tooltip = plan.tooltip.unwrap();
        assert_eq!(tooltip.lines, [title]);
        assert_eq!(tooltip.x + tooltip.width, 496.0);
        assert!(tooltip.x < plan.tabs[1].x);
    }

    #[test]
    fn narrow_tabs_keep_labels_within_their_text_budget() {
        for max_chars in 0..=3 {
            assert!(
                truncate_label(&mut test_fonts(), CellAttrs::empty(), "title", max_chars)
                    .graphemes(true)
                    .count()
                    <= max_chars
            );
        }
        let tabs = [TabBarEntry::Tab(crate::TabInfo {
            label: "title",
            active: true,
            activity: None,
            drag_left: None,
        })];
        for (width, label_budget, tooltip_visible) in
            [(120.0, 0, false), (160.0, 2, true), (170.0, 0, true)]
        {
            let mut fonts = test_fonts();
            let plan = build_tab_bar_plan(
                &tabs,
                &ColorPalette::default(),
                "+".into(),
                Some(TabBarHover::Tab(0)),
                false,
                width,
                &mut fonts,
            );
            let label_width: usize = plan.tabs[0]
                .label
                .graphemes(true)
                .map(|grapheme| label_columns(&mut fonts, CellAttrs::empty(), grapheme))
                .sum();
            assert!(label_width <= label_budget);
            assert_eq!(plan.tooltip.is_some(), tooltip_visible);
        }
    }

    #[test]
    fn tab_status_indicators_plan_full_character_glyphs_and_reserve_title_space() {
        let palette = ColorPalette::default();
        let mut fonts = test_fonts();
        let cell_w = fonts.cell_width() as f32;
        let cell_h = fonts.cell_height() as f32;
        let bar_h = crate::layout::tab_bar_height(fonts.cell_height()) as f32;
        let cases = [
            (ActivityState::Paused, "\u{23F8}", palette.ansi[11]),
            (ActivityState::Blocked, "?", palette.ansi[11]),
            (ActivityState::Done, "\u{2713}", palette.ansi[10]),
            (ActivityState::Error, "!", palette.ansi[9]),
        ];
        let reference_shaped = shape_chrome_label(&mut fonts, "A", CellAttrs::empty());
        let reference_height = crate::paint::chrome_label_raster_request(
            &fonts,
            &reference_shaped[0],
            CellAttrs::empty(),
            [palette.fg.red, palette.fg.green, palette.fg.blue],
        )
        .rasterize(&fonts)
        .height;

        for (state, expected_label, expected_color) in cases {
            let activity = TabActivity {
                state,
                progress: None,
                detail: None,
            };
            let tabs = [TabBarEntry::Tab(crate::TabInfo {
                label: "Build",
                active: false,
                activity: Some(&activity),
                drag_left: None,
            })];
            let plan =
                build_tab_bar_plan(&tabs, &palette, "+".into(), None, false, 400.0, &mut fonts);
            let tab = &plan.tabs[0];
            assert!(tab_activity_rects(tab, bar_h, bar_h - 1.0).is_empty());
            let indicator = tab.indicator.as_ref().expect("status indicator");
            assert_eq!(indicator.label, expected_label);
            assert_eq!(indicator.color, expected_color);
            assert_eq!(indicator.label_spec.x, tab.x + cell_w);
            assert_eq!(indicator.label_spec.centered_width, Some(cell_w));
            assert_eq!(indicator.label_spec.fitted_height, Some(cell_h));
            assert_eq!(indicator.label_spec.y, tab.label_spec.y);
            assert_eq!(tab.label_spec.x, tab.x + 2.5 * cell_w);

            let shaped =
                shape_chrome_label(&mut fonts, indicator.label, indicator.label_spec.attrs);
            assert_eq!(shaped.len(), 1, "{state:?} should shape to one glyph");
            assert_ne!(shaped[0].glyph_id, 0, "{state:?} should not produce tofu");
            let raster = crate::paint::chrome_label_raster_request(
                &fonts,
                &shaped[0],
                indicator.label_spec.attrs,
                [
                    expected_color.red,
                    expected_color.green,
                    expected_color.blue,
                ],
            )
            .rasterize(&fonts);
            assert!(!raster.is_color, "{state:?} should stay monochrome");
            assert!(
                raster.height * 3 >= reference_height * 2,
                "{state:?} glyph height {} should be full-character scale (cap height \
                 {reference_height})",
                raster.height,
            );
        }

        let working = TabActivity {
            state: ActivityState::Working,
            progress: Some(40),
            detail: None,
        };
        let working_plan = build_tab_bar_plan(
            &[TabBarEntry::Tab(crate::TabInfo {
                label: "Build",
                active: false,
                activity: Some(&working),
                drag_left: None,
            })],
            &palette,
            "+".into(),
            None,
            false,
            400.0,
            &mut fonts,
        );
        assert!(working_plan.tabs[0].indicator.is_none());
        assert_eq!(working_plan.tabs[0].label_spec.x, cell_w);
    }

    #[test]
    fn narrow_and_dragged_tabs_keep_status_indicators_inside_tab_bounds() {
        let palette = ColorPalette::default();
        let mut fonts = test_fonts();
        let cell_w = fonts.cell_width() as f32;
        let bar_h = crate::layout::tab_bar_height(fonts.cell_height()) as f32;
        let done = TabActivity {
            state: ActivityState::Done,
            progress: None,
            detail: None,
        };

        // Narrow tab where title does not fit, but a full-character indicator
        // still fits centered.
        let narrow_surface = (BUTTONS_REGION_CELLS + MIN_TITLEBAR_DRAG_CELLS + 4.0) * cell_w + 12.5;
        let narrow_plan = build_tab_bar_plan(
            &[
                TabBarEntry::Tab(crate::TabInfo {
                    label: "Shell",
                    active: true,
                    activity: None,
                    drag_left: None,
                }),
                TabBarEntry::Tab(crate::TabInfo {
                    label: "Build",
                    active: false,
                    activity: Some(&done),
                    drag_left: None,
                }),
            ],
            &palette,
            "+".into(),
            None,
            false,
            narrow_surface,
            &mut fonts,
        );
        let narrow_tab = &narrow_plan.tabs[1];
        assert!(narrow_tab.label.is_empty());
        let indicator = narrow_tab.indicator.as_ref().expect("centered indicator");
        let (gap, flare) = tab_side_metrics(narrow_tab.width, cell_w, bar_h);
        let top_left = narrow_tab.x + gap + flare;
        let top_right = narrow_tab.x + narrow_tab.width - gap - flare;
        assert!(indicator.label_spec.x >= top_left);
        assert!(indicator.label_spec.x + cell_w <= top_right);

        // Sliver tab too narrow for a full character omits the indicator.
        let sliver_plan = build_tab_bar_plan(
            &[TabBarEntry::Tab(crate::TabInfo {
                label: "Build",
                active: true,
                activity: Some(&done),
                drag_left: None,
            })],
            &palette,
            "+".into(),
            None,
            false,
            170.0,
            &mut fonts,
        );
        assert!(sliver_plan.tabs[0].indicator.is_none());

        // Dragged tab moves its indicator alongside the tab and title.
        let dragged_plan = build_tab_bar_plan(
            &[
                TabBarEntry::Tab(crate::TabInfo {
                    label: "Build",
                    active: true,
                    activity: Some(&done),
                    drag_left: Some(45.0),
                }),
                TabBarEntry::Tab(crate::TabInfo {
                    label: "Shell",
                    active: false,
                    activity: None,
                    drag_left: None,
                }),
            ],
            &palette,
            "+".into(),
            None,
            false,
            360.0,
            &mut fonts,
        );
        let dragged = dragged_plan.dragged_tab.as_ref().expect("dragged tab");
        let dragged_indicator = dragged.indicator.as_ref().expect("dragged indicator");
        assert_eq!(dragged_indicator.label_spec.x, 45.0 + cell_w);
        assert_eq!(dragged.label_spec.x, 45.0 + 2.5 * cell_w);
    }
}
