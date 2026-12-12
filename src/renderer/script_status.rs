use renderer41::local_status_line_row;
use terminal41::TermSnapshot;

use crate::scripting::StatusText;

const SCRIPT_STATUS_GENERATION_BIT: u64 = 1 << 63;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SoftwareScriptOutput {
    pub tab_id: renderer41::TabId,
    pub title: Option<String>,
    pub status: Option<StatusText>,
    pub generation: u64,
}

pub(crate) fn apply_script_status_line(
    snap: &mut TermSnapshot,
    status_text: Option<&StatusText>,
    generation: u64,
) {
    let Some(status_text) = status_text else {
        return;
    };
    if snap.status_display != terminal41::StatusDisplayKind::Indicator {
        return;
    }
    let Some(screen_row) = snap.status_line_row else {
        return;
    };
    let existing = snap
        .rows
        .iter_mut()
        .find(|row| row.screen_row == screen_row);
    match (existing, status_text) {
        (Some(row), StatusText::Append(text)) => {
            if !row.sized_text.is_empty() {
                return;
            }
            let gap = largest_status_gap(&row.cells);
            let cells = renderer41::text::chrome_cells(text, gap.len());
            if !cells.is_empty() {
                let row = std::sync::Arc::make_mut(row);
                let start = gap.start;
                row.cells[start..start + cells.len()].clone_from_slice(&cells);
                row.generation = script_status_row_generation(generation, row.generation);
            }
        }
        (existing, StatusText::Replace(text) | StatusText::Append(text)) => {
            let base_generation = existing
                .as_ref()
                .map_or(snap.generation, |row| row.generation);
            let row = local_status_line_row(
                text,
                snap.viewport_cols,
                screen_row,
                script_status_row_generation(generation, base_generation),
                &snap.palette,
            );
            if let Some(existing) = existing {
                *existing = row.into();
            } else {
                snap.rows.push(row.into());
            }
        }
    }
}

fn largest_status_gap(cells: &[smol_str::SmolStr]) -> std::ops::Range<usize> {
    let mut best = 0..0;
    let mut start = 0;
    for group in cells.chunk_by(|left, right| (left == " ") == (right == " ")) {
        let end = start + group.len();
        if group[0] == " " {
            let left = start + usize::from(start != 0);
            let right = end - usize::from(end != cells.len());
            if right.saturating_sub(left) > best.len() {
                best = left..right;
            }
        }
        start = end;
    }
    best
}

fn script_status_row_generation(
    script_generation: u64,
    base_generation: u64,
) -> u64 {
    SCRIPT_STATUS_GENERATION_BIT
        | script_generation
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(base_generation)
            & !SCRIPT_STATUS_GENERATION_BIT
}

#[cfg(test)]
mod tests {
    use config41::ColorPalette;
    use config41::CursorStyle;
    use terminal41::TermSnapshot;

    use super::*;

    fn snapshot_with_status_row(generation: u64) -> TermSnapshot {
        let palette = ColorPalette::default();
        TermSnapshot {
            generation,
            rows: vec![local_status_line_row("/dir", 8, 2, generation, &palette).into()],
            total_rows: 3,
            viewport_rows: 2,
            viewport_cols: 8,
            viewport_offset: 0,
            status_line_row: Some(2),
            status_display: terminal41::StatusDisplayKind::Indicator,
            drcs_glyphs: Default::default(),
            drcs_generation: 0,
            dec_color: terminal41::dec_color_state_from_palette(&palette),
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
            reset_cached_rows: false,
        }
    }

    #[test]
    fn script_status_is_applied_only_to_the_indicator() {
        let status = StatusText::Replace("script".to_owned());
        let mut snap = snapshot_with_status_row(1);
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].cells.concat(), "script  ");
        let mut snap = snapshot_with_status_row(2);
        snap.status_display = terminal41::StatusDisplayKind::HostWritable;
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].cells.concat(), "/dir    ");
        snap.status_display = terminal41::StatusDisplayKind::Indicator;
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].cells.concat(), "script  ");
    }

    #[test]
    fn script_status_generation_cannot_collide_with_terminal_status_row_generation() {
        let mut snap = snapshot_with_status_row(1);

        apply_script_status_line(&mut snap, Some(&StatusText::Replace("ok".to_owned())), 1);

        let status_row = snap.rows.last().expect("status row");
        assert_eq!(status_row.cells.concat(), "ok      ");
        assert_ne!(status_row.generation, 1);
        assert_eq!(status_row.generation, script_status_row_generation(1, 1));
    }

    #[test]
    fn script_status_generation_tracks_base_status_row_generation() {
        let mut before = snapshot_with_status_row(1);
        let mut after = snapshot_with_status_row(2);

        let status = StatusText::Append("ok".to_owned());
        apply_script_status_line(&mut before, Some(&status), 1);
        apply_script_status_line(&mut after, Some(&status), 1);

        assert_eq!(
            before.rows.last().expect("status row").cells.concat(),
            "/dir ok "
        );
        assert_ne!(
            before.rows.last().expect("before status row").generation,
            after.rows.last().expect("after status row").generation
        );
    }
}
