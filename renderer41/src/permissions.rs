#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionChoice {
    Allow,
    Deny,
}

#[derive(Clone)]
pub struct PermissionModal {
    pub feature: String,
    pub hovered: Option<PermissionChoice>,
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
    let max_chars = lines
        .iter()
        .map(String::len)
        .max()
        .unwrap_or_default()
        .max(19);
    let panel_w = ((max_chars as f32 + 4.0) * cell_w).min(surface_w);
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
    surface_w >= 23.0 * cell_w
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

fn permission_lines(
    feature: &str,
    width: usize,
) -> Vec<String> {
    feature
        .lines()
        .flat_map(|line| {
            line.as_bytes().chunks(width).map(|chunk| {
                chunk
                    .iter()
                    .map(|&byte| {
                        if byte.is_ascii_graphic() || byte == b' ' {
                            char::from(byte)
                        } else {
                            '?'
                        }
                    })
                    .collect()
            })
        })
        .collect()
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
}
