use std::sync::Arc;
use std::time::Duration;

use command_data41::CommandLineView;
use config41::CursorShape;
use font41::attrs::CellAttrs;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::selection::CapturedSelection;
use utils41::Instant;
use view41::ViewId;

use crate::GutterPopup;
use crate::TabBarEntry;
use crate::TabBarHover;
use crate::layout::command_cursor_shape;

/// Half-period of the cursor blink. xterm uses 530 ms by default.
pub const CURSOR_BLINK_HALF_PERIOD: Duration = Duration::from_millis(500);
pub const TEXT_BLINK_HALF_PERIOD: Duration = Duration::from_millis(500);
pub const RAPID_TEXT_BLINK_HALF_PERIOD: Duration = Duration::from_millis(250);

pub const BELL_FLASH_DURATION: Duration = Duration::from_millis(150);

#[derive(Debug, PartialEq, Eq)]
pub struct FrameCursor {
    pub row: u32,
    pub col: u32,
    pub shape: CursorShape,
}

/// Whether to wake for cursor blink, including during the phase that hides it.
pub fn terminal_cursor_blinks(snap: &TermSnapshot) -> bool {
    snap.cursor.is_some() && snap.cursor_style.blink
}

/// Resolve visibility and shape before applying row geometry.
pub fn terminal_cursor(
    snap: &TermSnapshot,
    editor: Option<&CommandLineView>,
    blink_off: bool,
) -> Option<FrameCursor> {
    let (row, col) = snap.cursor?;
    if blink_off && terminal_cursor_blinks(snap) {
        return None;
    }
    Some(FrameCursor {
        row,
        col,
        shape: command_cursor_shape(snap.cursor_style.shape, editor),
    })
}

/// The host has already selected the terminal contents for this frame.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TerminalFrameMode {
    Live,
    Frozen { refresh_rows: bool },
}

impl TerminalFrameMode {
    pub fn is_frozen(self) -> bool {
        matches!(self, Self::Frozen { .. })
    }
}

/// The scene to paint, independent of any backend's cached pixels.
pub struct TerminalFrame<'a> {
    pub view_id: ViewId,
    pub snapshot: &'a TermSnapshot,
    pub images: &'a [terminal41::VisibleImage],
    pub mode: TerminalFrameMode,
    pub blink_sampled_at: Instant,
    pub selection: Option<&'a Arc<CapturedSelection>>,
    pub hovered_link: Option<&'a [terminal41::HoveredUrlRow]>,
}

/// One terminal view placed inside a multi-pane window frame.
pub struct PaneFrame<'a> {
    pub view_id: view41::ViewId,
    pub rect: view41::ViewRect,
    pub focused: bool,
    pub terminal: TerminalFrame<'a>,
    pub command_editor: Option<&'a CommandLineView>,
}

impl<'a> PaneFrame<'a> {
    /// Resolve the active command editor for this pane, falling back to the
    /// window chrome editor only when the pane is focused.
    pub fn effective_command_editor(
        &self,
        chrome_editor: Option<&'a CommandLineView>,
    ) -> Option<&'a CommandLineView> {
        if self.focused {
            self.command_editor.or(chrome_editor)
        } else {
            self.command_editor
        }
    }
}

/// Divider rectangle painted between split panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneDivider {
    pub rect: view41::ViewRect,
}

/// Multi-pane layout contents to composite inside one window frame.
pub struct SplitFrame<'a> {
    pub panes: &'a [PaneFrame<'a>],
    pub dividers: &'a [PaneDivider],
    /// Dimming strength in `[0.0, 0.85]` applied over unfocused panes when
    /// more than one pane is visible.
    pub inactive_dim: f32,
}

impl<'a> SplitFrame<'a> {
    /// Return the focused pane, or the first pane when none is marked focused.
    pub fn focused_pane(&self) -> Option<&PaneFrame<'a>> {
        self.panes
            .iter()
            .find(|pane| pane.focused)
            .or_else(|| self.panes.first())
    }

    /// Alpha applied to unfocused panes; zero when at most one pane is visible.
    pub fn inactive_dim_alpha(&self) -> u8 {
        if self.panes.len() > 1 {
            crate::paint::inactive_pane_dim_alpha(self.inactive_dim)
        } else {
            0
        }
    }
}

pub struct FrameChrome<'a> {
    pub tabs: &'a [TabBarEntry<'a>],
    pub new_tab_text: smol_str::SmolStr,
    pub hovered_button: Option<TabBarHover>,
    pub maximized: bool,
    pub focused: bool,
    /// Horizontal anchor and hovered item of the open tab menu.
    pub tab_menu: Option<(f32, Option<usize>)>,
    pub gutter_popup: Option<&'a GutterPopup>,
    pub command_editor: Option<&'a CommandLineView>,
}

impl Default for FrameChrome<'_> {
    fn default() -> Self {
        Self {
            tabs: &[],
            new_tab_text: smol_str::SmolStr::default(),
            hovered_button: None,
            maximized: false,
            focused: true,
            tab_menu: None,
            gutter_popup: None,
            command_editor: None,
        }
    }
}

/// A capture stays unchanged only while both frames share the same selection,
/// or while neither frame has one.
pub fn captured_selection_changed(
    previous: Option<&Arc<CapturedSelection>>,
    current: Option<&Arc<CapturedSelection>>,
) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
        (None, None) => false,
        _ => true,
    }
}

pub fn bell_flash_alpha(elapsed: Duration) -> Option<u8> {
    (elapsed < BELL_FLASH_DURATION).then(|| {
        let progress = elapsed.as_secs_f32() / BELL_FLASH_DURATION.as_secs_f32();
        (80.0 * (1.0 - progress)) as u8
    })
}

pub fn blink_phase_off(
    elapsed: Duration,
    half_period: Duration,
) -> bool {
    (elapsed.as_nanos() / half_period.as_nanos()) & 1 == 1
}

pub fn duration_until_next_phase(
    elapsed: Duration,
    half_period: Duration,
) -> Duration {
    let period_nanos = half_period.as_nanos();
    let remaining_nanos = period_nanos - elapsed.as_nanos() % period_nanos;
    Duration::from_nanos(remaining_nanos as u64)
}

pub fn cursor_blink_phase_off(elapsed: Duration) -> bool {
    blink_phase_off(elapsed, CURSOR_BLINK_HALF_PERIOD)
}

pub fn cursor_blink_phase(
    frame_time: Instant,
    elapsed: Duration,
) -> (bool, Instant) {
    let off = cursor_blink_phase_off(elapsed);
    let deadline = frame_time + duration_until_next_phase(elapsed, CURSOR_BLINK_HALF_PERIOD);
    (off, deadline)
}

pub fn next_text_blink_deadline(
    frame_time: Instant,
    elapsed: Duration,
    blink_attrs: CellAttrs,
) -> Option<Instant> {
    // Every slow phase boundary is also a rapid phase boundary.
    let half_period = if blink_attrs.contains(CellAttrs::RAPID_BLINK) {
        RAPID_TEXT_BLINK_HALF_PERIOD
    } else if blink_attrs.contains(CellAttrs::BLINK) {
        TEXT_BLINK_HALF_PERIOD
    } else {
        return None;
    };
    Some(frame_time + duration_until_next_phase(elapsed, half_period))
}

/// Keep the last painted terminal geometry and paint settings, with a live
/// status row when it still occupies the same space.
pub fn suspended_terminal_snapshot(
    presented: &TermSnapshot,
    incoming: &TermSnapshot,
) -> TermSnapshot {
    let mut snap = presented.clone();
    snap.synchronized_update_active = incoming.synchronized_update_active;
    if presented.viewport_cols == incoming.viewport_cols
        && let Some(status) = presented.status_line_row
        && incoming.status_line_row == Some(status)
        && let Some(new_row) = incoming.rows.iter().find(|row| row.screen_row == status)
        && let Some(old_row) = snap.rows.iter_mut().find(|row| row.screen_row == status)
    {
        old_row.clone_from(new_row);
        snap.status_display = incoming.status_display;
    }
    snap
}

/// Draw the window chrome even if a synchronized update began before the
/// first terminal frame. No terminal text or images have been committed yet.
pub fn initial_synchronized_snapshot(incoming: &TermSnapshot) -> TermSnapshot {
    let mut snap = incoming.clone();
    snap.rows
        .retain(|row| Some(row.screen_row) == snap.status_line_row);
    snap.cursor = None;
    snap.input_caret = None;
    snap.host_mouse_rows = terminal41::HostMouseRowMap::default();
    snap.command_editor_hidden = true;
    // Sentinel 0 never matches live snapshots (which start at 1), so replacing
    // this placeholder with a live snapshot always resets cached rows.
    snap.reset_generation = 0;
    snap
}

/// A pinned prompt may cover row zero only if it leaves the live input row
/// and visible search results exposed.
pub fn sticky_prompt_can_cover_top_row(snap: &TermSnapshot) -> bool {
    !snap.on_alt_screen
        && snap.viewport_rows > 1
        && snap.input_caret.is_none_or(|(row, _)| row != 0)
        && !snap
            .rows
            .iter()
            .any(|row| row.screen_row == 0 && row.matched.iter().any(|matched| *matched))
}

/// Return whether `snap` displays a pinned prompt covering `viewport_row`.
pub fn sticky_prompt_covers_row(
    snap: &TermSnapshot,
    viewport_row: u32,
) -> bool {
    viewport_row == 0
        && snap
            .rows
            .iter()
            .any(|row| row.screen_row == 0 && row.sticky_prompt)
}

/// Apply the pinned prompt after deciding whether to reuse the terminal area.
pub fn apply_sticky_prompt(
    snap: &mut TermSnapshot,
    row: Option<Arc<RowSnapshot>>,
) {
    let Some(mut row) = row else {
        return;
    };
    if !sticky_prompt_can_cover_top_row(snap) {
        return;
    }

    if row.screen_row != 0 {
        Arc::make_mut(&mut row).screen_row = 0;
    }
    if let Some(first) = snap
        .rows
        .iter_mut()
        .find(|row| row.screen_row == 0 && snap.status_line_row != Some(row.screen_row))
    {
        *first = row;
    } else {
        snap.rows.push(row);
        snap.rows.sort_by_key(|row| row.screen_row);
    }
}

#[cfg(test)]
mod tests {
    use command_data41::CommandEditorCursorStyle;
    use terminal41::selection::SelectionMode;
    use terminal41::test_support::TestTerm;

    use super::*;

    #[test]
    fn captured_selection_changes_follow_allocation_identity() {
        let mut term = TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snapshot = output.read();
        let capture = || {
            Arc::new(CapturedSelection::start(snapshot.clone(), 0, 0, SelectionMode::Char).unwrap())
        };
        let initial = capture();
        let same = initial.clone();
        let replacement = capture();

        assert!(!captured_selection_changed(None, None));
        assert!(captured_selection_changed(None, Some(&initial)));
        assert!(!captured_selection_changed(Some(&initial), Some(&same)));
        assert!(captured_selection_changed(Some(&same), Some(&replacement)));
        assert!(captured_selection_changed(Some(&replacement), None));
    }

    #[test]
    fn terminal_cursor_visibility_and_blink_wakes_follow_the_snapshot() {
        let mut term = TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        let visible = Some(FrameCursor {
            row: 4,
            col: 2,
            shape: CursorShape::Underline,
        });

        snap.cursor_style.shape = CursorShape::Underline;
        snap.cursor_style.blink = true;
        snap.cursor = None;
        assert_eq!(terminal_cursor(&snap, None, false), None);
        assert!(!terminal_cursor_blinks(&snap));

        snap.cursor = Some((4, 2));
        assert_eq!(terminal_cursor(&snap, None, false), visible);
        assert_eq!(terminal_cursor(&snap, None, true), None);
        assert!(terminal_cursor_blinks(&snap));

        snap.cursor_style.blink = false;
        assert_eq!(terminal_cursor(&snap, None, true), visible);
        assert!(!terminal_cursor_blinks(&snap));
    }

    #[test]
    fn sticky_prompt_preserves_the_live_row_when_a_command_homes_the_cursor() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(
            b"\x1b]133;A\x07$ long\x1b]133;B\x07\r\n\x1b]133;C\x07out1\r\nout2\r\nout3\r\nout4\x1b[H",
        );
        for cursor in [Some((0, 0)), None] {
            if cursor.is_none() {
                term.process(b"\x1b[?25l");
            }
            let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let mut snap = output.read().as_ref().clone();
            assert_eq!(snap.cursor, cursor);
            assert_eq!(snap.input_caret, Some((0, 0)));
            let sticky = terminal41::sticky_prompt_for_snapshot(&term.inner, &snap)
                .expect("active prompt above output");
            assert_eq!(snap.rows[0].cells.concat().trim_end(), "out2");

            apply_sticky_prompt(&mut snap, Some(sticky.into()));
            assert!(!snap.rows[0].sticky_prompt);
            assert_eq!(snap.rows[0].cells.concat().trim_end(), "out2");
        }
    }

    #[test]
    fn command_editor_overrides_cursor_shape_but_keeps_the_terminal_blink() {
        let mut term = TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        snap.cursor = Some((4, 2));
        snap.cursor_style.shape = CursorShape::Underline;
        snap.cursor_style.blink = true;
        let mut editor = CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: None,
            candidates: Vec::new(),
            candidate_index: 0,
        };

        for (editor_shape, shape) in [
            (CommandEditorCursorStyle::Beam, CursorShape::Beam),
            (CommandEditorCursorStyle::Block, CursorShape::Block),
        ] {
            editor.cursor_style = editor_shape;
            assert_eq!(
                terminal_cursor(&snap, Some(&editor), false),
                Some(FrameCursor {
                    row: 4,
                    col: 2,
                    shape,
                })
            );
            assert_eq!(terminal_cursor(&snap, Some(&editor), true), None);
        }
    }

    #[test]
    fn blink_phase_toggles_on_half_period_boundaries() {
        let half = Duration::from_millis(500);
        assert!(!blink_phase_off(Duration::from_millis(499), half));
        assert!(blink_phase_off(Duration::from_millis(500), half));
        assert!(blink_phase_off(Duration::from_millis(999), half));
        assert!(!blink_phase_off(Duration::from_millis(1000), half));
    }

    #[test]
    fn duration_until_next_phase_returns_remaining_half_period() {
        let remaining =
            duration_until_next_phase(Duration::from_millis(125), Duration::from_millis(500));
        assert_eq!(remaining, Duration::from_millis(375));
    }

    #[test]
    fn early_redraws_keep_the_same_cursor_blink_deadline() {
        let started = Instant::now();
        let first_deadline = started + Duration::from_millis(500);
        for elapsed in [100, 300, 499] {
            let elapsed = Duration::from_millis(elapsed);
            assert_eq!(
                cursor_blink_phase(started + elapsed, elapsed),
                (false, first_deadline)
            );
        }
        assert_eq!(
            cursor_blink_phase(first_deadline, Duration::from_millis(500)),
            (true, started + Duration::from_secs(1))
        );
    }

    #[test]
    fn an_initial_synchronized_frame_keeps_chrome_without_showing_partial_text() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[1$~\x1b]2;Shell\x07\x1b[?2026hpartial");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let incoming = output.read();
        let first = initial_synchronized_snapshot(incoming);
        assert_eq!(first.current_title.as_deref(), Some("Shell"));
        assert_eq!(first.rows.len(), 1);
        assert_eq!(Some(first.rows[0].screen_row), incoming.status_line_row);
        assert!(first.cursor.is_none());
        assert!(first.input_caret.is_none());
        assert!(first.command_editor_hidden);
        assert_eq!(first.reset_generation, 0);
        assert_ne!(first.reset_generation, incoming.reset_generation);
    }

    #[test]
    fn suspended_status_display_kind_follows_the_status_row() {
        use terminal41::StatusDisplayKind;

        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1$~");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let presented = output.read().clone();
        term.process(b"\x1b[2$~\x1b[1$}host text\x1b[0$}");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let incoming = output.read().clone();

        let refreshed = suspended_terminal_snapshot(&presented, &incoming);
        assert_eq!(refreshed.status_display, StatusDisplayKind::HostWritable);
        assert_eq!(
            refreshed.rows.last().unwrap().cells.concat().trim_end(),
            "host text"
        );

        term.inner.resize(100, 24);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let resized = suspended_terminal_snapshot(&presented, output.read());
        assert_eq!(resized.status_display, StatusDisplayKind::Indicator);
        assert!(Arc::ptr_eq(
            resized.rows.last().unwrap(),
            presented.rows.last().unwrap()
        ));
    }
}
