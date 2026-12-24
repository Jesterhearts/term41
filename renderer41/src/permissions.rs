use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use unicode_segmentation::UnicodeSegmentation;
use utils41::Instant;

use crate::card::ConsentGeometry;
use crate::card::ConsentPresentation;
use crate::text::reserved_columns;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionChoice {
    Allow,
    Deny,
    Previous,
    Next,
}

type Rect = (f32, f32, f32, f32);

const APPROVAL_DELAY: Duration = Duration::from_millis(300);

#[derive(Clone)]
pub struct PermissionModal {
    prompt: Arc<PermissionPrompt>,
    pub hovered: Option<PermissionChoice>,
    page: Option<(ConsentGeometry, usize)>,
    presented: ConsentPresentation,
}

struct PermissionPrompt {
    feature: String,
    // Keep the last width shared by the host and render snapshots, even when
    // the height or current page changes. Resizing cannot grow the cache.
    wrapped: Mutex<Option<Arc<WrappedPermission>>>,
}

struct WrappedPermission {
    columns: usize,
    lines: Arc<[String]>,
    max_cells: usize,
    // Progress counts bytes of visible text, without line separators.
    reviewed_bytes: Vec<usize>,
}

pub struct PermissionLayout {
    pub panel: Rect,
    lines: Arc<[String]>,
    visible_lines: Range<usize>,
    pub page: Option<(usize, usize)>,
    reviewed_bytes: usize,
    pub buttons: Vec<PermissionButton>,
}

impl PermissionLayout {
    pub fn lines(&self) -> &[String] {
        &self.lines[self.visible_lines.clone()]
    }
}

pub struct PermissionButton {
    pub choice: PermissionChoice,
    pub rect: Rect,
    pub label: &'static str,
}

impl PermissionModal {
    pub fn new(feature: String) -> Self {
        Self {
            prompt: Arc::new(PermissionPrompt {
                feature,
                wrapped: Mutex::new(None),
            }),
            hovered: None,
            page: None,
            presented: ConsentPresentation::default(),
        }
    }

    pub fn feature(&self) -> &str {
        &self.prompt.feature
    }

    pub fn layout(
        &self,
        geometry: ConsentGeometry,
    ) -> PermissionLayout {
        let (cw, ch) = geometry.cell;
        let (sw, sh) = geometry.surface;
        let available_h = sh - geometry.tab_bar_h;
        let columns = ((sw / cw) as usize).saturating_sub(4).min(80);
        let rows = ((available_h / ch) as usize).saturating_sub(4);
        if cw <= 0.0 || ch <= 0.0 || columns < 19 || rows == 0 {
            let panel = (0.0, geometry.tab_bar_h, sw, available_h.max(0.0));
            let height = if ch > 0.0 {
                (available_h / ch) as usize
            } else {
                0
            };
            let can_deny = cw > 0.0 && sw >= 6.0 * cw && height >= 2;
            let text_rows = height.saturating_sub(if can_deny { 3 } else { 1 });
            let lines: Vec<_> = if cw > 0.0 && columns > 0 && text_rows > 0 {
                permission_lines("Resize to see details", columns)
                    .into_iter()
                    .take(text_rows)
                    .collect()
            } else {
                Vec::new()
            };
            let buttons = can_deny.then_some(PermissionButton {
                choice: PermissionChoice::Deny,
                rect: ((sw - 6.0 * cw) * 0.5, sh - 1.5 * ch, 6.0 * cw, ch),
                label: "[n]o",
            });
            let visible_lines = 0..lines.len();
            return PermissionLayout {
                panel,
                lines: lines.into(),
                visible_lines,
                page: None,
                reviewed_bytes: 0,
                buttons: buttons.into_iter().collect(),
            };
        }

        let wrapped = self.prompt.wrapped(columns);
        let pages = wrapped.lines.len().div_ceil(rows).max(1);
        let page = self
            .page
            .filter(|(g, _)| *g == geometry)
            .map_or(0, |(_, p)| p);
        let count = wrapped.lines.len().min(rows);
        let panel_w = (wrapped.max_cells.max(19) + 4) as f32 * cw;
        let panel_h = (count + 4) as f32 * ch;
        let x = (sw - panel_w) * 0.5;
        let y = geometry.tab_bar_h + (available_h - panel_h) * 0.5;
        let control_y = y + panel_h - 2.0 * ch;
        let mut buttons = Vec::with_capacity(4);
        let mut button = |choice, label, x, y, w: f32| {
            buttons.push(PermissionButton {
                choice,
                label,
                rect: (x, y, w * cw, ch),
            });
        };
        let left = x + (panel_w - 15.0 * cw) * 0.5;
        if page + 1 == pages {
            button(PermissionChoice::Allow, "[y]es", left, control_y, 7.0);
        }
        button(
            PermissionChoice::Deny,
            "[n]o",
            left + 9.0 * cw,
            control_y,
            6.0,
        );
        if page > 0 {
            button(
                PermissionChoice::Previous,
                "Prev",
                x + cw,
                control_y - ch,
                6.0,
            );
        }
        if page + 1 < pages {
            button(
                PermissionChoice::Next,
                "Next",
                x + panel_w - 7.0 * cw,
                control_y - ch,
                6.0,
            );
        }
        let start = page * rows;
        let end = start.saturating_add(rows).min(wrapped.lines.len());
        PermissionLayout {
            panel: (x, y, panel_w, panel_h),
            lines: Arc::clone(&wrapped.lines),
            visible_lines: start..end,
            page: Some((page, pages)),
            reviewed_bytes: wrapped.reviewed_bytes[end],
            buttons,
        }
    }

    pub fn acknowledge_if_readable(
        &self,
        geometry: ConsentGeometry,
        now: Instant,
    ) {
        self.presented
            .acknowledge(geometry, self.layout(geometry).page.is_some(), now);
    }

    pub(crate) fn clear_presentation(&self) {
        self.presented.clear();
    }

    pub fn approval_ready(
        &self,
        geometry: ConsentGeometry,
        now: Instant,
    ) -> bool {
        self.presented
            .visible_for(geometry, now)
            .is_some_and(|shown| shown >= APPROVAL_DELAY)
            && self
                .layout(geometry)
                .page
                .is_some_and(|(page, pages)| page + 1 == pages)
    }

    pub fn button_at(
        &self,
        geometry: ConsentGeometry,
        (x, y): (f32, f32),
        now: Instant,
    ) -> Option<PermissionChoice> {
        let shown = self.presented.visible_for(geometry, now);
        self.layout(geometry)
            .buttons
            .into_iter()
            .find_map(|button| {
                let enabled = match button.choice {
                    PermissionChoice::Allow => shown.is_some_and(|t| t >= APPROVAL_DELAY),
                    PermissionChoice::Next => shown.is_some(),
                    _ => true,
                };
                (enabled && point_in_rect(x, y, button.rect)).then_some(button.choice)
            })
    }

    pub fn navigate(
        &mut self,
        geometry: ConsentGeometry,
        forward: bool,
        now: Instant,
    ) -> bool {
        self.navigate_with_review_progress(geometry, forward, now)
            .is_some()
    }

    pub fn navigate_with_review_progress(
        &mut self,
        geometry: ConsentGeometry,
        forward: bool,
        now: Instant,
    ) -> Option<usize> {
        let layout = self.layout(geometry);
        let (page, pages) = layout.page?;
        let next = if forward {
            if page + 1 >= pages || self.presented.visible_for(geometry, now).is_none() {
                return None;
            }
            page + 1
        } else {
            page.checked_sub(1)?
        };
        let reviewed_bytes = if forward { layout.reviewed_bytes } else { 0 };
        self.page = Some((geometry, next));
        self.hovered = None;
        self.presented.invalidate();
        Some(reviewed_bytes)
    }

    pub fn invalidate_presentation(&mut self) {
        self.page = None;
        self.hovered = None;
        self.presented.invalidate();
    }
}

impl PermissionPrompt {
    fn wrapped(
        &self,
        columns: usize,
    ) -> Arc<WrappedPermission> {
        let mut cache = self.wrapped.lock().unwrap();
        if let Some(wrapped) = cache.as_ref().filter(|wrapped| wrapped.columns == columns) {
            return Arc::clone(wrapped);
        }

        let lines = permission_lines(&self.feature, columns);
        let mut reviewed_bytes = Vec::with_capacity(lines.len() + 1);
        reviewed_bytes.push(0);
        let mut total = 0;
        let mut max_cells = 0;
        for line in &lines {
            let cells = line.graphemes(true).map(reserved_columns).sum();
            max_cells = max_cells.max(cells);
            total += line.len();
            reviewed_bytes.push(total);
        }

        let wrapped = Arc::new(WrappedPermission {
            columns,
            lines: lines.into(),
            max_cells,
            reviewed_bytes,
        });
        *cache = Some(Arc::clone(&wrapped));
        wrapped
    }
}

pub(crate) fn permission_lines(
    feature: &str,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for line in feature.lines() {
        let sanitized = terminal41::single_line_display_text(line, Some('?'));
        let mut cells = 0;
        let mut start = 0;
        for (offset, grapheme) in sanitized.grapheme_indices(true) {
            let grapheme_width = reserved_columns(grapheme);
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
    fn long_details_require_presenting_each_page_before_allowing() {
        let url = format!("https://example.test/{}?tail=final", "界a".repeat(600));
        let feature = format!("Tab 1: Open link in browser\n{url}");
        let mut modal = PermissionModal::new(feature.clone());
        let geometry = ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (640.0, 280.0),
            tab_bar_h: 24.0,
        };
        let mut now = Instant::now();
        let first = modal.clone();
        let (_, pages) = modal.layout(geometry).page.unwrap();
        assert!(pages > 1);
        let mut details = Vec::new();
        for page in 0..pages {
            let view = modal.layout(geometry);
            assert_eq!(view.page, Some((page, pages)));
            assert!(
                view.lines()
                    .iter()
                    .all(|line| crate::text::chrome_cells(line, 76)
                        == crate::text::chrome_cells(line, usize::MAX))
            );
            assert_eq!(
                view.buttons
                    .iter()
                    .any(|b| b.choice == PermissionChoice::Allow),
                page + 1 == pages
            );
            details.extend_from_slice(view.lines());
            assert!(!modal.approval_ready(geometry, now));
            assert!(!modal.navigate(geometry, true, now));
            if page > 0 {
                first.acknowledge_if_readable(geometry, now);
                assert!(!modal.navigate(geometry, true, now));
            }
            modal.clone().acknowledge_if_readable(geometry, now);
            if page + 1 < pages {
                assert!(modal.navigate(geometry, true, now));
                now += Duration::from_secs(1);
            }
        }
        assert_eq!(details, permission_lines(&feature, 76));
        assert_eq!(details[1..].concat(), url);
        let button = modal
            .layout(geometry)
            .buttons
            .into_iter()
            .find(|b| b.choice == PermissionChoice::Allow)
            .unwrap();
        let point = (button.rect.0 + 1.0, button.rect.1 + 1.0);
        assert_eq!(
            modal.button_at(geometry, point, now + Duration::from_millis(299)),
            None
        );
        now += Duration::from_millis(300);
        assert!(modal.approval_ready(geometry, now));
        assert_eq!(
            modal.button_at(geometry, point, now),
            Some(PermissionChoice::Allow)
        );
        assert!(modal.navigate(geometry, false, now));
        assert!(!modal.approval_ready(geometry, now));
        assert!(!modal.navigate(geometry, true, now));
    }

    #[test]
    fn resize_restarts_review_and_rejects_in_flight_acknowledgements() {
        let mut modal = PermissionModal::new("a".repeat(300));
        let narrow = ConsentGeometry {
            cell: (10.0, 20.0),
            surface: (230.0, 160.0),
            tab_bar_h: 30.0,
        };
        let wide = ConsentGeometry {
            surface: (800.0, 160.0),
            ..narrow
        };
        let now = Instant::now();
        modal.acknowledge_if_readable(narrow, now);
        assert!(modal.navigate(narrow, true, now));
        assert_eq!(modal.layout(narrow).page.unwrap().0, 1);
        assert_eq!(modal.layout(wide).page.unwrap().0, 0);
        let stale = modal.clone();
        modal.invalidate_presentation();
        stale.acknowledge_if_readable(narrow, now);
        assert_eq!(modal.layout(narrow).page.unwrap().0, 0);
        assert!(!modal.navigate(narrow, true, now));
    }

    #[test]
    fn pagination_reuses_wrapping_and_preserves_reviewed_bytes_across_resize() {
        let feature = format!("Details:\n{}\nTail", "界a".repeat(60));
        let mut modal = PermissionModal::new(feature.clone());
        let narrow = ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (192.0, 110.0),
            tab_bar_h: 16.0,
        };
        let taller = ConsentGeometry {
            surface: (narrow.surface.0, 144.0),
            ..narrow
        };
        let wider = ConsentGeometry {
            surface: (280.0, taller.surface.1),
            ..taller
        };
        let now = Instant::now();
        let first = modal.layout(narrow);
        modal.clone().acknowledge_if_readable(narrow, now);
        assert_eq!(
            modal.navigate_with_review_progress(narrow, true, now),
            Some(first.lines().concat().len())
        );
        let second = modal.layout(narrow);
        assert!(Arc::ptr_eq(&first.lines, &second.lines));
        modal.acknowledge_if_readable(narrow, now);
        assert_eq!(
            modal.navigate_with_review_progress(narrow, true, now),
            Some(first.lines().concat().len() + second.lines().concat().len())
        );

        let resized = modal.layout(taller);
        assert_eq!(resized.page.unwrap().0, 0);
        assert!(resized.lines().len() > first.lines().len());
        assert!(Arc::ptr_eq(&first.lines, &resized.lines));
        let rewrapped = modal.layout(wider);
        assert_eq!(rewrapped.page.unwrap().0, 0);
        assert!(!Arc::ptr_eq(&first.lines, &rewrapped.lines));
        assert_eq!(
            rewrapped.lines(),
            &permission_lines(&feature, 31)[..rewrapped.lines().len()]
        );
        assert_eq!(modal.navigate_with_review_progress(wider, true, now), None);
        modal.acknowledge_if_readable(wider, now);
        assert_eq!(
            modal.navigate_with_review_progress(wider, true, now),
            Some(rewrapped.lines().concat().len())
        );
    }

    #[test]
    fn permission_details_mark_hidden_characters_and_keep_explicit_lines() {
        assert_eq!(
            permission_lines("👩\u{200d}💻\u{2028}a", 32),
            ["👩\u{200d}💻?a"]
        );
        assert_eq!(
            permission_lines("Read\r\n/a\u{2028}b\u{2029}c\u{202e}d\t e\u{301}", 32),
            ["Read", "/a?b?c?d? e\u{301}"]
        );
    }

    #[test]
    fn permission_details_wrap_without_losing_the_path() {
        assert_eq!(
            permission_lines("Read\n/path/to/file", 8),
            ["Read", "/path/to", "/file"]
        );
    }
}
