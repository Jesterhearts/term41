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
            // Resizing during synchronized output can retain a decorated row.
            if row.generation & SCRIPT_STATUS_GENERATION_BIT != 0 || !row.sized_text.is_empty() {
                return;
            }
            let padding = &row.status_padding;
            let start = padding.start + usize::from(padding.start != 0);
            let end = padding
                .end
                .saturating_sub(usize::from(padding.end < row.cells.len()));
            let cells = renderer41::text::chrome_cells(text, end.saturating_sub(start));
            if !cells.is_empty() {
                let row = std::sync::Arc::make_mut(row);
                row.cells[start..start + cells.len()].clone_from_slice(&cells);
                row.generation = script_status_row_generation(generation, row.generation);
            }
        }
        (existing, StatusText::Replace(text) | StatusText::Append(text)) => {
            let base_generation = existing
                .as_ref()
                .map_or(snap.generation, |row| row.generation);
            let mut row = local_status_line_row(
                text,
                snap.viewport_cols,
                screen_row,
                base_generation,
                &snap.palette,
            );
            // A frozen scene may already contain the replacement. Preserve its
            // generation when repainting it would produce exactly the same row.
            if base_generation & SCRIPT_STATUS_GENERATION_BIT != 0
                && existing
                    .as_ref()
                    .is_some_and(|existing| existing.as_ref() == &row)
            {
                return;
            }
            row.generation = script_status_row_generation(generation, base_generation);
            if let Some(existing) = existing {
                *existing = row.into();
            } else {
                snap.rows.push(row.into());
            }
        }
    }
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
    use terminal41::StatusDisplayKind;
    use terminal41::test_support::empty_snapshot;

    use super::*;

    fn snapshot_with_status_row(generation: u64) -> TermSnapshot {
        let mut snap = empty_snapshot(8, 2);
        snap.generation = generation;
        snap.total_rows = 3;
        snap.status_line_row = Some(2);
        snap.status_display = StatusDisplayKind::Indicator;
        snap.reset_cached_rows = false;
        let mut row = local_status_line_row("/dir", 8, 2, generation, &snap.palette);
        row.status_padding = 4..8;
        snap.rows.push(row.into());
        snap
    }

    #[test]
    fn script_status_is_applied_only_to_the_indicator() {
        let status = StatusText::Replace("script".to_owned());
        let mut snap = snapshot_with_status_row(1);
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].cells.concat(), "script  ");
        let mut snap = snapshot_with_status_row(2);
        snap.status_display = StatusDisplayKind::HostWritable;
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].cells.concat(), "/dir    ");
        snap.status_display = StatusDisplayKind::Indicator;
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

    #[test]
    fn replacing_a_previously_painted_status_keeps_its_generation_until_it_changes() {
        let mut snap = snapshot_with_status_row(1);
        let status = StatusText::Replace("ok".to_owned());
        apply_script_status_line(&mut snap, Some(&status), 1);
        let painted_generation = snap.rows[0].generation;

        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].generation, painted_generation);

        let status = StatusText::Replace("changed".to_owned());
        apply_script_status_line(&mut snap, Some(&status), 2);
        assert_eq!(snap.rows[0].cells.concat(), "changed ");
        assert_ne!(snap.rows[0].generation, painted_generation);
    }

    #[cfg(unix)]
    #[test]
    fn script_status_appends_after_a_directory_with_consecutive_spaces() {
        let mut terminal = terminal41::test_support::TestTerm::new(12, 4, 10, 16, 8);
        terminal.process(b"\x1b[1$~\x1b]7;file:///a%20%20%20%20b\x07");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let mut snap = (**output.output_buffer()).clone();

        apply_script_status_line(&mut snap, Some(&StatusText::Append("X".to_owned())), 1);

        assert_eq!(snap.rows.last().unwrap().cells.concat(), "/ > a    b X");
    }
}
