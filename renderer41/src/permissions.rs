use std::time::Duration;
use std::time::Instant;

use unicode_segmentation::UnicodeSegmentation;

use crate::card::ConsentGeometry;
use crate::card::ConsentPresentation;
use crate::text::chrome_grapheme_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionChoice {
    Allow,
    Deny,
}

#[derive(Clone)]
pub struct PermissionModal {
    pub feature: String,
    pub hovered: Option<PermissionChoice>,
    // Each prompt owns its acknowledgement, including clones held by an
    // in-flight renderer. A late frame cannot arm a replacement prompt.
    presented: ConsentPresentation,
}

impl PermissionModal {
    pub fn new(feature: String) -> Self {
        Self {
            feature,
            hovered: None,
            presented: ConsentPresentation::default(),
        }
    }

    pub fn acknowledge_if_readable(
        &self,
        geometry: ConsentGeometry,
        now: Instant,
    ) {
        let (cell_w, cell_h) = geometry.cell;
        let (surface_w, surface_h) = geometry.surface;
        let fits = permission_details_fit(
            &self.feature,
            cell_w,
            cell_h,
            surface_w,
            surface_h,
            geometry.tab_bar_h,
        );
        self.presented.acknowledge(geometry, fits, now);
    }

    pub fn approval_ready(
        &self,
        geometry: ConsentGeometry,
        now: Instant,
    ) -> bool {
        self.presented
            .visible_for(geometry, now)
            .is_some_and(|shown| shown >= Duration::from_millis(300))
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented = ConsentPresentation::default();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PermissionButtonLayout {
    pub yes: (f32, f32, f32, f32),
    pub no: (f32, f32, f32, f32),
}

pub fn permission_modal_button_at(
    feature: &str,
    x: f32,
    y: f32,
    cell_w: f32,
    cell_h: f32,
    surface_w: f32,
    surface_h: f32,
    tab_bar_h: f32,
) -> Option<PermissionChoice> {
    let layout = permission_button_layout(feature, cell_w, cell_h, surface_w, surface_h, tab_bar_h);
    if point_in_rect(x, y, layout.yes)
        && permission_details_fit(feature, cell_w, cell_h, surface_w, surface_h, tab_bar_h)
    {
        return Some(PermissionChoice::Allow);
    }
    if point_in_rect(x, y, layout.no) {
        return Some(PermissionChoice::Deny);
    }
    None
}

pub fn permission_button_layout(
    feature: &str,
    cell_w: f32,
    cell_h: f32,
    surface_w: f32,
    surface_h: f32,
    tab_bar_h: f32,
) -> PermissionButtonLayout {
    let panel = permission_panel_rect(feature, cell_w, cell_h, surface_w, surface_h, tab_bar_h);
    let button_y = panel.1 + panel.3 - 2.0 * cell_h;
    let yes_w = 7.0 * cell_w;
    let no_w = 6.0 * cell_w;
    let gap = 2.0 * cell_w;
    let buttons_w = yes_w + gap + no_w;
    let yes_x = panel.0 + (panel.2 - buttons_w) * 0.5;
    let no_x = yes_x + yes_w + gap;
    PermissionButtonLayout {
        yes: (yes_x, button_y, yes_w, cell_h),
        no: (no_x, button_y, no_w, cell_h),
    }
}

pub fn permission_panel_rect(
    feature: &str,
    cell_w: f32,
    cell_h: f32,
    surface_w: f32,
    surface_h: f32,
    tab_bar_h: f32,
) -> (f32, f32, f32, f32) {
    let width = permission_text_width(cell_w, surface_w);
    let lines = permission_lines(feature, width);
    let visible_lines = lines
        .len()
        .min(permission_text_height(cell_h, surface_h, tab_bar_h));
    let max_cells = lines
        .iter()
        .map(|line| {
            line.graphemes(true)
                .map(chrome_grapheme_width)
                .sum::<usize>()
        })
        .max()
        .unwrap_or_default()
        .max(19);
    let panel_w = ((max_cells as f32 + 4.0) * cell_w).min(surface_w);
    let panel_h = (visible_lines as f32 + 4.0) * cell_h;
    let panel_x = ((surface_w - panel_w) * 0.5).max(0.0);
    let panel_y = ((surface_h - panel_h + tab_bar_h) * 0.5).max(tab_bar_h);
    (panel_x, panel_y, panel_w, panel_h)
}

pub fn permission_details_fit(
    feature: &str,
    cell_w: f32,
    cell_h: f32,
    surface_w: f32,
    surface_h: f32,
    tab_bar_h: f32,
) -> bool {
    cell_w > 0.0
        && cell_h > 0.0
        && surface_w >= 23.0 * cell_w
        && permission_lines(feature, permission_text_width(cell_w, surface_w)).len()
            <= permission_text_height(cell_h, surface_h, tab_bar_h)
}

pub(crate) fn visible_permission_lines(
    feature: &str,
    cell_w: f32,
    cell_h: f32,
    surface_w: f32,
    surface_h: f32,
    tab_bar_h: f32,
) -> Vec<String> {
    let width = permission_text_width(cell_w, surface_w);
    let rows = permission_text_height(cell_h, surface_h, tab_bar_h);
    let mut lines = permission_lines(feature, width);
    if rows == 0 {
        return Vec::new();
    }
    if lines.len() > rows {
        lines.truncate(rows.saturating_sub(1));
        lines.push("Resize to see details".chars().take(width).collect());
    }
    lines
}

fn permission_text_width(
    cell_w: f32,
    surface_w: f32,
) -> usize {
    ((surface_w / cell_w) as usize)
        .saturating_sub(4)
        .clamp(1, 80)
}

fn permission_text_height(
    cell_h: f32,
    surface_h: f32,
    tab_bar_h: f32,
) -> usize {
    (((surface_h - tab_bar_h) / cell_h) as usize).saturating_sub(4)
}

pub(crate) fn permission_lines(
    feature: &str,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for line in feature.lines() {
        let sanitized: String = line
            .chars()
            .map(|ch| if ch.is_control() { '?' } else { ch })
            .collect();
        let mut cells = 0;
        let mut start = 0;
        for (offset, grapheme) in sanitized.grapheme_indices(true) {
            let grapheme_width = chrome_grapheme_width(grapheme);
            if cells != 0 && cells + grapheme_width > width {
                lines.push(sanitized[start..offset].to_owned());
                cells = 0;
                start = offset;
            }
            cells += grapheme_width;
        }
        lines.push(sanitized[start..].to_owned());
    }
    lines
}

fn point_in_rect(
    x: f32,
    y: f32,
    rect: (f32, f32, f32, f32),
) -> bool {
    let (rx, ry, rw, rh) = rect;
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_requires_a_readable_frame_of_the_same_request() {
        let first = PermissionModal::new("First request".into());
        let next = PermissionModal::new("Next request".into());
        let created = Instant::now();
        let presented = created + Duration::from_secs(4);
        let normal = ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (640.0, 320.0),
            tab_bar_h: 24.0,
        };
        let short = ConsentGeometry {
            surface: (640.0, 40.0),
            ..normal
        };
        let wide = ConsentGeometry {
            surface: (784.0, 320.0),
            ..normal
        };
        assert!(!first.approval_ready(normal, presented));
        first.acknowledge_if_readable(short, presented);
        assert!(!first.approval_ready(short, presented + Duration::from_secs(1)));
        first.clone().acknowledge_if_readable(normal, presented);
        assert!(!first.approval_ready(normal, presented + Duration::from_millis(299)));
        assert!(first.approval_ready(normal, presented + Duration::from_millis(300)));
        assert!(!first.approval_ready(wide, presented + Duration::from_secs(1)));
        assert!(!next.approval_ready(normal, presented + Duration::from_secs(1)));
        first.acknowledge_if_readable(short, presented + Duration::from_secs(2));
        assert!(!first.approval_ready(normal, presented + Duration::from_secs(3)));
    }

    #[test]
    fn permission_buttons_are_centered_in_panel() {
        let panel = permission_panel_rect("the clipboard", 10.0, 20.0, 800.0, 600.0, 20.0);
        let buttons = permission_button_layout("the clipboard", 10.0, 20.0, 800.0, 600.0, 20.0);
        let left_gap = buttons.yes.0 - panel.0;
        let right_gap = panel.0 + panel.2 - (buttons.no.0 + buttons.no.2);
        assert!((left_gap - right_gap).abs() < 0.01);
    }

    #[test]
    fn permission_button_hit_testing_distinguishes_yes_and_no() {
        let buttons = permission_button_layout("the clipboard", 10.0, 20.0, 800.0, 600.0, 20.0);
        let yes = permission_modal_button_at(
            "the clipboard",
            buttons.yes.0 + 1.0,
            buttons.yes.1 + 1.0,
            10.0,
            20.0,
            800.0,
            600.0,
            20.0,
        );
        let no = permission_modal_button_at(
            "the clipboard",
            buttons.no.0 + 1.0,
            buttons.no.1 + 1.0,
            10.0,
            20.0,
            800.0,
            600.0,
            20.0,
        );
        assert_eq!(yes, Some(PermissionChoice::Allow));
        assert_eq!(no, Some(PermissionChoice::Deny));
    }

    #[test]
    fn permission_details_wrap_without_losing_the_path() {
        assert_eq!(
            permission_lines("Read\n/path/to/file", 8),
            ["Read", "/path/to", "/file"]
        );
        assert!(!permission_details_fit(
            "Read\n/path/to/file",
            10.0,
            20.0,
            270.0,
            120.0,
            20.0
        ));
    }

    #[test]
    fn approval_requires_room_for_every_display_cell() {
        let path = format!("/{}", "\u{754c}".repeat(18));
        let feature = format!("Replace\n{path}");
        let (cw, ch, sw, tab) = (10.0, 20.0, 230.0, 20.0);
        let short = tab + 6.0 * ch;
        let tall = short + ch;
        assert!(!permission_details_fit(&feature, cw, ch, sw, short, tab));
        assert!(permission_details_fit(&feature, cw, ch, sw, tall, tab));
        for (height, expected) in [(short, None), (tall, Some(PermissionChoice::Allow))] {
            let buttons = permission_button_layout(&feature, cw, ch, sw, height, tab);
            let (x, y, _, _) = buttons.yes;
            assert_eq!(
                permission_modal_button_at(&feature, x, y, cw, ch, sw, height, tab),
                expected
            );
        }
        let lines = visible_permission_lines(&feature, cw, ch, sw, tall, tab);
        assert_eq!(lines[1..].concat(), path);
        assert!(lines.iter().all(|line| crate::text::chrome_cells(line, 19)
            == crate::text::chrome_cells(line, usize::MAX)));
    }
}
