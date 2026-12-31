use std::sync::Arc;
use std::sync::atomic::Ordering;

use config41::Config;
use renderer41::local_status_line_row;
use terminal41::TermSnapshot;

use crate::scripting::ScriptInput;
use crate::scripting::ScriptOutput;
use crate::scripting::ScriptRuntime;
use crate::scripting::StatusText;
use crate::session::Tab;
use crate::window_host::ViewId;

const SCRIPT_STATUS_GENERATION_BIT: u64 = 1 << 63;

/// Active-tab script title and status text shared with software and GPU
/// presenters.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ScriptDisplay {
    pub(crate) title: Option<String>,
    pub(crate) status: Option<StatusText>,
    pub(crate) generation: u64,
}

pub(crate) struct ScriptSyncResult {
    pub(crate) window_title: Option<String>,
    pub(crate) display_changed: bool,
}

#[derive(Default)]
struct AppliedTitle {
    title: Option<String>,
    tab_position: Option<(usize, usize)>,
    exit_status: Option<String>,
}

pub(crate) struct ScriptPresentation {
    scripts: ScriptRuntime,
    applied_title: AppliedTitle,
    last_script_status_text: Option<StatusText>,
    script_status_generation: u64,
    current_display: Option<(ViewId, ScriptDisplay)>,
}

impl ScriptPresentation {
    pub(crate) fn empty() -> Self {
        Self {
            scripts: ScriptRuntime::default(),
            applied_title: AppliedTitle::default(),
            last_script_status_text: None,
            script_status_generation: 1,
            current_display: None,
        }
    }

    pub(crate) fn new(
        config: &Config,
        wake: Arc<term41::RenderWake>,
    ) -> Self {
        Self {
            scripts: ScriptRuntime::discover(
                config41::scripts_dir_path(),
                &config.script_permissions,
                wake,
            ),
            applied_title: AppliedTitle::default(),
            last_script_status_text: None,
            script_status_generation: 1,
            current_display: None,
        }
    }

    pub(crate) fn reload(
        &mut self,
        config: &Config,
        wake: Arc<term41::RenderWake>,
    ) {
        self.scripts.reload(
            config41::scripts_dir_path(),
            &config.script_permissions,
            wake,
        );
        self.last_script_status_text = None;
        self.script_status_generation = self.script_status_generation.wrapping_add(1).max(1);
    }

    pub(crate) fn forget_tab(
        &mut self,
        tab_id: ViewId,
    ) {
        self.scripts.forget_tab(tab_id.0);
        if self
            .current_display
            .as_ref()
            .is_some_and(|(id, _)| *id == tab_id)
        {
            self.current_display = None;
        }
    }

    pub(crate) fn display_for_tab(
        &self,
        tab_id: ViewId,
    ) -> Option<&ScriptDisplay> {
        self.current_display
            .as_ref()
            .filter(|(id, _)| *id == tab_id)
            .map(|(_, display)| display)
    }

    #[cfg(all(test, unix, feature = "hardware-accelerated"))]
    pub(crate) fn set_test_display(
        &mut self,
        tab_id: ViewId,
        display: ScriptDisplay,
    ) {
        self.current_display = Some((tab_id, display));
    }

    #[cfg(all(test, unix))]
    pub(crate) fn status(&self) -> (Option<&StatusText>, u64) {
        (
            self.last_script_status_text.as_ref(),
            self.script_status_generation,
        )
    }

    pub(crate) fn sync_active_tab(
        &mut self,
        active_idx: usize,
        tabs: &[Tab],
        tab_position: (usize, usize),
        snapshot: &TermSnapshot,
    ) -> ScriptSyncResult {
        let output = if self.scripts.is_empty() {
            ScriptOutput::default()
        } else {
            self.scripts
                .update(script_input(tabs, active_idx, tab_position, snapshot))
        };
        let window_title = self.compute_window_title(
            active_idx,
            tabs,
            tab_position,
            snapshot.current_title.as_deref(),
            &output,
        );
        self.update_script_status(&output.status_text);
        let tab_id = tabs[active_idx].id;
        let display = ScriptDisplay {
            title: output.title,
            status: output.status_text,
            generation: self.script_status_generation,
        };
        let display_changed = self.current_display.as_ref() != Some(&(tab_id, display.clone()));
        if display_changed {
            self.current_display = Some((tab_id, display));
        }
        ScriptSyncResult {
            window_title,
            display_changed,
        }
    }

    fn update_script_status(
        &mut self,
        status: &Option<StatusText>,
    ) {
        if &self.last_script_status_text != status {
            self.script_status_generation = self.script_status_generation.wrapping_add(1).max(1);
            self.last_script_status_text.clone_from(status);
        }
    }

    fn compute_window_title(
        &mut self,
        active_idx: usize,
        tabs: &[Tab],
        tab_position: (usize, usize),
        published_title: Option<&str>,
        script_output: &ScriptOutput,
    ) -> Option<String> {
        use pty_pipe41::PtyOutputEnd;
        use terminal41::TerminalOutputEnd;

        let tab = &tabs[active_idx];
        let (tab_index, tab_count) = tab_position;
        let position = (tab_count > 1).then_some((tab_index + 1, tab_count));
        let exit_status = (tab.route.retain_on_exit && tab.route.exited.load(Ordering::Acquire))
            .then(|| {
                tab.route
                    .exit_status
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "status unavailable".into())
            });
        // The worker can also fail after output ends while handling host
        // changes.
        let output_end = if tab.terminal_thread.has_failed() {
            Some(TerminalOutputEnd::WorkerFailed)
        } else {
            tab.route.output_end.get().copied()
        };
        let status = match output_end {
            Some(TerminalOutputEnd::WorkerFailed) => Some("Terminal worker failed".to_owned()),
            Some(TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed)) => {
                Some("Terminal output failed; input disabled".to_owned())
            }
            Some(TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout)) => {
                Some("PTY output did not close; final output may be incomplete".to_owned())
            }
            Some(TerminalOutputEnd::Pty(PtyOutputEnd::Eof) | TerminalOutputEnd::Closed) | None => {
                exit_status.map(|status| format!("Command exited: {status}"))
            }
        };
        let base = script_output.title.as_deref().or(published_title);
        if self.applied_title.title.as_deref() == base
            && self.applied_title.tab_position == position
            && self.applied_title.exit_status == status
        {
            return None;
        }
        let current = AppliedTitle {
            title: base.map(str::to_owned),
            tab_position: position,
            exit_status: status,
        };
        let label = current.title.as_deref().unwrap_or("term41");
        let mut title = match position {
            Some((index, count)) => format!("[{index}/{count}] {label}"),
            None => label.to_owned(),
        };
        if let Some(status) = &current.exit_status {
            title.push_str(&format!(" - {status}"));
        }
        self.applied_title = current;
        Some(title)
    }
}

fn script_input(
    tabs: &[Tab],
    active_idx: usize,
    tab_position: (usize, usize),
    snapshot: &terminal41::TermSnapshot,
) -> ScriptInput {
    let (tab_index, tab_count) = tab_position;
    ScriptInput {
        tab_id: tabs[active_idx].id.0,
        tab_title: snapshot.current_title.clone(),
        cwd: snapshot
            .current_directory
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        tab_count,
        active_tab_index: tab_index + 1,
    }
}

pub(crate) fn apply_script_status_line(
    snap: &mut Arc<TermSnapshot>,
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
    let snap = Arc::make_mut(snap);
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

    fn snapshot_with_status_row(generation: u64) -> Arc<TermSnapshot> {
        let mut snap = empty_snapshot(8, 2);
        snap.generation = generation;
        snap.total_rows = 3;
        snap.status_line_row = Some(2);
        snap.status_display = StatusDisplayKind::Indicator;
        snap.reset_generation = 1;
        let mut row = local_status_line_row("/dir", 8, 2, generation, &snap.palette);
        row.status_padding = 4..8;
        snap.rows.push(row.into());
        Arc::new(snap)
    }

    #[test]
    fn script_status_is_applied_only_to_the_indicator() {
        let status = StatusText::Replace("script".to_owned());
        let mut snap = snapshot_with_status_row(1);
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert_eq!(snap.rows[0].cells.concat(), "script  ");
        let mut snap = snapshot_with_status_row(2);
        Arc::make_mut(&mut snap).status_display = StatusDisplayKind::HostWritable;
        let published = snap.clone();
        apply_script_status_line(&mut snap, Some(&status), 1);
        assert!(Arc::ptr_eq(&snap, &published));
        assert_eq!(snap.rows[0].cells.concat(), "/dir    ");
        Arc::make_mut(&mut snap).status_display = StatusDisplayKind::Indicator;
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
        let mut snap = output.output_buffer().clone();

        apply_script_status_line(&mut snap, Some(&StatusText::Append("X".to_owned())), 1);

        assert_eq!(snap.rows.last().unwrap().cells.concat(), "/ > a    b X");
    }
}
