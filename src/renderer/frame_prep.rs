use std::sync::Arc;
use std::time::Instant;

#[cfg(feature = "hardware-accelerated")]
use config41::Config;
use parking_lot::Mutex;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::apply_sticky_prompt;
use renderer41::frame_state::sticky_prompt_can_cover_top_row;
#[cfg(all(test, unix))]
use terminal41::TerminalProcessor;

use super::script_status;
use super::tab_presentation::FramePresentationState;
#[cfg(all(test, unix))]
use super::test_support;
use crate::scripting::StatusText;
use crate::session;
use crate::window_host::TabId;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalFrameSource {
    Live,
    NewCapture,
    PreviousPresentation,
    ChromeOnly,
    PendingSnapshot { reuse_rows: bool },
    RetainedAfterWorkerFailure,
}

pub(crate) struct PreparedTerminalFrame {
    pub(crate) scene: session::PresentedTerminalScene,
    pub(crate) captured_selection: Option<Arc<terminal41::selection::CapturedSelection>>,
    source: TerminalFrameSource,
}

pub(crate) fn frame_chrome<'a>(
    interaction: &'a FramePresentationState,
    tabs: &'a [renderer41::TabBarEntry<'a>],
    new_tab_text: smol_str::SmolStr,
    maximized: bool,
) -> FrameChrome<'a> {
    FrameChrome {
        tabs,
        new_tab_text,
        hovered_button: interaction.hovered_button,
        maximized,
        tab_menu: interaction
            .tab_context_menu
            .as_ref()
            .map(|menu| (menu.x, menu.hovered_item)),
        gutter_popup: interaction.gutter_popup.as_ref(),
        command_editor: interaction.command_editor.as_ref(),
    }
}

impl PreparedTerminalFrame {
    fn new(
        selection: Option<Arc<terminal41::selection::CapturedSelection>>,
        scene: session::PresentedTerminalScene,
        source: TerminalFrameSource,
    ) -> Self {
        let captured_selection =
            selection.filter(|selection| selection.matches_scene(&scene.snapshot));
        Self {
            scene,
            source,
            captured_selection,
        }
    }

    pub(crate) fn mode(&self) -> TerminalFrameMode {
        match self.source {
            TerminalFrameSource::Live => TerminalFrameMode::Live,
            TerminalFrameSource::PreviousPresentation
            | TerminalFrameSource::RetainedAfterWorkerFailure => TerminalFrameMode::Frozen {
                refresh_rows: false,
            },
            TerminalFrameSource::NewCapture | TerminalFrameSource::ChromeOnly => {
                TerminalFrameMode::Frozen { refresh_rows: true }
            }
            TerminalFrameSource::PendingSnapshot { reuse_rows } => TerminalFrameMode::Frozen {
                refresh_rows: !reuse_rows,
            },
        }
    }

    pub(crate) fn render_input(
        &self,
        tab_id: TabId,
    ) -> TerminalFrame<'_> {
        TerminalFrame {
            tab_id,
            snapshot: &self.scene.snapshot,
            images: &self.scene.images,
            mode: self.mode(),
            blink_sampled_at: self.scene.blink_sampled_at,
            selection: self.captured_selection.as_ref(),
        }
    }

    fn is_pending_snapshot(&self) -> bool {
        matches!(self.source, TerminalFrameSource::PendingSnapshot { .. })
    }

    /// After a successful paint, mark the launch complete once terminal rows
    /// have been presented.
    pub(crate) fn acknowledge_launch(
        &self,
        launch_presented: &mut bool,
    ) -> bool {
        if *launch_presented
            || self.is_pending_snapshot()
            || self.source == TerminalFrameSource::ChromeOnly
        {
            return false;
        }
        *launch_presented = true;
        true
    }

    pub(crate) fn filter_interaction(
        &self,
        interaction: &mut FramePresentationState,
    ) {
        if self.is_pending_snapshot()
            || self.source == TerminalFrameSource::RetainedAfterWorkerFailure
        {
            // Terminal-local input belongs to the new rows and cursor. Window
            // controls and their dialogs can still update over the old scene.
            interaction.command_editor = None;
            interaction.overlays.image_hover_pointer = None;
            if interaction
                .overlays
                .preedit
                .as_ref()
                .is_some_and(|preedit| {
                    matches!(
                        preedit.field,
                        renderer41::PreeditField::Terminal | renderer41::PreeditField::Find
                    )
                })
            {
                interaction.overlays.preedit = None;
            }
        }
    }

    pub(crate) fn image_tooltips_possible(&self) -> bool {
        !self.is_pending_snapshot()
            && self.source != TerminalFrameSource::RetainedAfterWorkerFailure
            && self.scene.images.iter().any(|image| image.name.is_some())
    }

    pub(crate) fn commit_if_presented(
        &self,
        route: &session::SessionRoute,
        presented: bool,
    ) {
        if presented
            && matches!(
                self.source,
                TerminalFrameSource::Live
                    | TerminalFrameSource::NewCapture
                    | TerminalFrameSource::PreviousPresentation
            )
        {
            // A reused scene can still contain a freshly painted status row.
            if self.source == TerminalFrameSource::Live
                && let Some(published) = self.scene.snapshot.visuals.published_at
            {
                tracing::trace!(
                    target: "term41_freshness",
                    generation = self.scene.snapshot.generation,
                    age_us = published.elapsed().as_micros() as u64,
                    "snapshot presented"
                );
            }
            route.commit_presentation(self.scene.clone());
        }
    }
}

fn chrome_only_scene(incoming: &terminal41::TermSnapshot) -> session::PresentedTerminalScene {
    session::PresentedTerminalScene {
        snapshot: Arc::new(renderer41::frame_state::initial_synchronized_snapshot(
            incoming,
        )),
        images: Arc::new([]),
        blink_sampled_at: Instant::now(),
    }
}

pub(crate) fn prepare_pending_terminal_frame(
    incoming: &terminal41::TermSnapshot,
    route: &session::SessionRoute,
    worker_failed: bool,
) -> PreparedTerminalFrame {
    let (previous, selection) = route.presentation_snapshot();
    if worker_failed && let Some(scene) = previous {
        // A failed worker can never publish the resized rows. The last scene
        // is still safe to paint, including its images and frozen cursor.
        return PreparedTerminalFrame::new(
            selection,
            scene,
            TerminalFrameSource::RetainedAfterWorkerFailure,
        );
    }
    let reuse_rows = previous.is_some();
    let scene = previous.unwrap_or_else(|| {
        let mut scene = chrome_only_scene(incoming);
        let snapshot = Arc::make_mut(&mut scene.snapshot);
        snapshot.rows.clear();
        snapshot.status_line_row = None;
        snapshot.status_display = terminal41::StatusDisplayKind::None;
        snapshot.total_rows = snapshot.viewport_rows;
        snapshot.search_active = false;
        snapshot.search = None;
        scene
    });
    PreparedTerminalFrame::new(
        selection,
        scene,
        TerminalFrameSource::PendingSnapshot { reuse_rows },
    )
}

pub(crate) fn prepare_terminal_frame(
    incoming: &Arc<terminal41::TermSnapshot>,
    route: &session::SessionRoute,
    terminal: &Mutex<terminal41::Terminal>,
    worker_failed: bool,
    row_pitch: impl FnOnce(&terminal41::TermSnapshot) -> f32,
    script_status: Option<(&StatusText, u64)>,
) -> PreparedTerminalFrame {
    let (mut scene, source, selection) = if incoming.synchronized_update_active {
        let (previous, selection) = route.presentation_snapshot();
        let (scene, is_new) = session::scene_for_synchronized_update(incoming, previous);
        if let Some(mut scene) = scene {
            scene.snapshot = Arc::new(renderer41::frame_state::suspended_terminal_snapshot(
                &scene.snapshot,
                incoming,
            ));
            let source = if is_new {
                TerminalFrameSource::NewCapture
            } else {
                TerminalFrameSource::PreviousPresentation
            };
            (scene, source, selection)
        } else {
            (
                chrome_only_scene(incoming),
                TerminalFrameSource::ChromeOnly,
                selection,
            )
        }
    } else {
        if incoming.visuals.resized() {
            return prepare_pending_terminal_frame(incoming, route, worker_failed);
        }
        let sampled_at = Instant::now();
        let pitch = std::cell::LazyCell::new(|| row_pitch(incoming));
        // Only resample animations or pitch-dependent clipping when the
        // producer still has this grid. Never wait for or mix in newer rows.
        let images = if incoming.visuals.needs_image_sample(|| *pitch)
            && let Some(terminal) = terminal.try_lock()
            && terminal.matches_render_snapshot(incoming)
        {
            terminal41::view::visible_image_sources_at_pitch(
                terminal.active(),
                terminal.viewport(),
                terminal.cell_height(),
                terminal.cell_width(),
                *pitch,
                terminal.kitty_images(),
                terminal.palette(),
                sampled_at,
            )
            .collect()
        } else {
            incoming.visuals.images.clone()
        };
        let mut snapshot = incoming.clone();
        if let Some(prompt) = &incoming.visuals.sticky_prompt
            && sticky_prompt_can_cover_top_row(&snapshot)
        {
            apply_sticky_prompt(Arc::make_mut(&mut snapshot), Some(prompt.clone()));
        }
        (
            session::PresentedTerminalScene {
                snapshot,
                images,
                blink_sampled_at: sampled_at,
            },
            TerminalFrameSource::Live,
            route.captured_selection(),
        )
    };
    if let Some((status, generation)) = script_status {
        script_status::apply_script_status_line(&mut scene.snapshot, Some(status), generation);
    }
    PreparedTerminalFrame::new(selection, scene, source)
}

#[cfg(all(test, unix))]
#[test]
fn sticky_prompt_reuses_the_published_row_and_skips_cloning_when_covered() {
    let (tab, _, _reader) = test_support::test_tab_pty(TabId(1), "exec cat");
    let mut snapshot = terminal41::test_support::empty_snapshot(80, 24);
    let mut prompt = renderer41::local_status_line_row("prompt", 80, 0, 1, &snapshot.palette);
    prompt.sticky_prompt = true;
    let prompt = Arc::new(prompt);
    snapshot.visuals.sticky_prompt = Some(prompt.clone());
    let mut snapshot = Arc::new(snapshot);
    let prepare = |snapshot: &Arc<terminal41::TermSnapshot>| {
        prepare_terminal_frame(snapshot, &tab.route, &tab.terminal, false, |_| 16.0, None)
    };

    for _ in 0..2 {
        let frame = prepare(&snapshot);
        assert!(Arc::ptr_eq(&frame.scene.snapshot.rows[0], &prompt));
    }

    Arc::make_mut(&mut snapshot).input_caret = Some((0, 0));
    let frame = prepare(&snapshot);
    assert!(Arc::ptr_eq(&frame.scene.snapshot, &snapshot));
}

#[cfg(all(test, unix))]
#[test]
fn synchronized_status_refresh_preserves_host_text_and_does_not_repeat_script_text() {
    use terminal41::StatusDisplayKind;

    let (tab, _endpoint, _reader) = test_support::test_tab_pty(TabId(1), "exec cat");
    let mut processor = TerminalProcessor::new();
    let mut publish = |bytes: &[u8], cols| {
        let mut terminal = tab.terminal.lock();
        terminal.resize(cols, 24);
        processor.process_bytes(&mut terminal, bytes);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let script = StatusText::Append("SCRIPT".to_owned());
    let prepare = |incoming: &Arc<terminal41::TermSnapshot>| {
        prepare_terminal_frame(
            incoming,
            &tab.route,
            &tab.terminal,
            false,
            |_| 16.0,
            Some((&script, 1)),
        )
    };
    let status_text = |frame: &PreparedTerminalFrame| {
        let snapshot = &frame.scene.snapshot;
        snapshot
            .rows
            .iter()
            .find(|row| Some(row.screen_row) == snapshot.status_line_row)
            .unwrap()
            .cells
            .concat()
    };

    let frozen = prepare(&publish(b"\x1b[1$~\x1b[?2026h", 80));
    let original_status = status_text(&frozen);
    assert_eq!(original_status.matches("SCRIPT").count(), 1);
    frozen.commit_if_presented(&tab.route, true);

    let resized = prepare(&publish(b"", 100));
    assert!(resized.source == TerminalFrameSource::PreviousPresentation);
    assert_eq!(status_text(&resized), original_status);

    let host_writable = prepare(&publish(b"\x1b[2$~\x1b[1$}host status\x1b[0$}", 80));
    assert!(host_writable.source == TerminalFrameSource::PreviousPresentation);
    assert_eq!(
        host_writable.scene.snapshot.status_display,
        StatusDisplayKind::HostWritable
    );
    assert_eq!(status_text(&host_writable).trim_end(), "host status");
    host_writable.commit_if_presented(&tab.route, true);

    let failed = prepare(&publish(b"\x1b[1$}\rfailed draw\x1b[0$}", 80));
    assert_eq!(status_text(&failed).trim_end(), "failed draw");
    failed.commit_if_presented(&tab.route, false);

    let resized = prepare(&publish(b"", 100));
    assert!(resized.source == TerminalFrameSource::PreviousPresentation);
    assert_eq!(
        resized.scene.snapshot.status_display,
        StatusDisplayKind::HostWritable
    );
    assert_eq!(status_text(&resized).trim_end(), "host status");
}

#[cfg(all(test, unix))]
#[test]
fn newer_parser_output_cannot_starve_published_rows_or_mix_image_generations() {
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(TabId(1), "exec cat");
    let mut processor = terminal41::TerminalProcessor::new();
    let mut publish = |bytes: &[u8]| {
        let mut terminal = tab.terminal.lock();
        processor.process_bytes(&mut terminal, bytes);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let prepare = |snapshot| {
        prepare_terminal_frame(snapshot, &tab.route, &tab.terminal, false, |_| 15.5, None)
    };
    let initial = publish(b"first\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
    let painted = prepare(&initial);
    assert_eq!(painted.scene.images.len(), 1);
    painted.commit_if_presented(&tab.route, true);

    let next = publish(b" second");
    publish(b"\x1b[2Jthird");
    let busy = tab.terminal.lock();
    let frame = prepare(&next);
    drop(busy);
    assert!(!frame.mode().is_frozen());
    assert!(Arc::ptr_eq(&frame.scene.snapshot, &next));
    assert!(
        frame.scene.snapshot.rows[0]
            .cells
            .concat()
            .contains("second")
    );
    assert_eq!(frame.scene.images.len(), 1);
    assert_eq!(frame.scene.images[0].id, painted.scene.images[0].id);
    frame.commit_if_presented(&tab.route, true);
    assert!(Arc::ptr_eq(
        &tab.route.presented_scene().as_ref().unwrap().snapshot,
        &next
    ));

    let latest = publish(b"");
    let resumed = prepare(&latest);
    assert!(!resumed.mode().is_frozen());
    assert!(resumed.scene.images.is_empty());
    resumed.commit_if_presented(&tab.route, true);
    assert!(Arc::ptr_eq(
        &tab.route.presented_scene().as_ref().unwrap().snapshot,
        &latest,
    ));
}

#[cfg(feature = "hardware-accelerated")]
pub(super) fn empty_window_snapshot(config: &Config) -> terminal41::TermSnapshot {
    terminal41::TermSnapshot {
        visuals: Default::default(),
        generation: 0,
        rows: Vec::new(),
        total_rows: 0,
        viewport_rows: 0,
        viewport_cols: 0,
        viewport_offset: 0,
        status_line_row: None,
        status_display: terminal41::StatusDisplayKind::None,
        drcs_glyphs: Default::default(),
        drcs_generation: 0,
        dec_color: terminal41::dec_color_state_from_palette(&config.palette).into(),
        palette: config.palette.clone().into(),
        runtime_colors: Default::default(),
        search_active: false,
        search: None,
        cursor: None,
        input_caret: None,
        cursor_style: config.cursor_style,
        screen_reverse: false,
        on_alt_screen: false,
        command_editor_hidden: true,
        mouse_tracking: terminal41::MouseTracking::Off,
        synchronized_update_active: false,
        synchronized_scene: None,
        current_title: None,
        current_directory: None,
        activity: None,
        // The last terminal may still own the row cache under active_tab_id.
        reset_cached_rows: true,
    }
}
