use std::sync::Arc;
use std::time::Instant;

#[cfg(feature = "hardware-accelerated")]
use config41::Config;
use parking_lot::Mutex;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::PaneDivider;
use renderer41::frame_state::PaneFrame;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::apply_sticky_prompt;
use renderer41::frame_state::sticky_prompt_can_cover_top_row;
#[cfg(all(test, unix))]
use terminal41::TerminalProcessor;
use view41::ViewRect;

use super::script_status;
use super::tab_presentation::FramePresentationState;
use super::tab_presentation::PresentedTabBar;
#[cfg(all(test, unix))]
use super::test_support;
use crate::app_events::WindowLifecycleEvent;
use crate::app_events::WindowProxy;
use crate::scripting::StatusText;
use crate::session;
use crate::split_state::TabSplits;
use crate::window_host::InputState;
use crate::window_host::ViewId;
use crate::window_host::command_editor_view_for_input_tab;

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

pub(crate) struct WindowFrameSource<'a> {
    pub id: ViewId,
    pub route: &'a Arc<session::SessionRoute>,
    pub terminal: &'a Mutex<terminal41::Terminal>,
    pub worker_failed: bool,
    pub startup_grid: Option<(u32, u32)>,
}

pub(crate) struct PreparedWindowFrame {
    pub terminal: PreparedTerminalFrame,
    pub interaction: FramePresentationState,
    snapshots: Vec<(ViewId, Arc<terminal41::TermSnapshot>)>,
    id: ViewId,
    route: Arc<session::SessionRoute>,
}

pub(crate) struct PendingPaneFrame {
    pub(crate) id: ViewId,
    pub(crate) terminal: PreparedTerminalFrame,
    pub(crate) route: Arc<session::SessionRoute>,
}

pub(crate) struct PendingWindowFrame {
    pub(crate) id: ViewId,
    pub(crate) panes: Vec<PendingPaneFrame>,
    pub(crate) split_layout: term41::split::SplitLayout,
    pub(crate) tab_bar: PresentedTabBar,
}

impl PendingWindowFrame {
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn is_split(&self) -> bool {
        self.panes.len() > 1
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn focused_is_frozen(&self) -> bool {
        self.panes
            .iter()
            .find(|pane| pane.id == self.id)
            .or_else(|| self.panes.first())
            .is_some_and(|pane| pane.terminal.mode().is_frozen())
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn all_panes_frozen(&self) -> bool {
        !self.panes.is_empty()
            && self
                .panes
                .iter()
                .all(|pane| pane.terminal.mode().is_frozen())
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn live_visible_images(&self) -> Arc<[terminal41::VisibleImage]> {
        if self.panes.len() == 1 {
            let pane = &self.panes[0];
            return if pane.terminal.mode().is_frozen() {
                Arc::new([])
            } else {
                pane.terminal.scene.images.clone()
            };
        }
        let images: Vec<_> = self
            .panes
            .iter()
            .filter(|pane| !pane.terminal.mode().is_frozen())
            .flat_map(|pane| pane.terminal.scene.images.iter().cloned())
            .collect();
        images.into()
    }

    fn image_tooltips_possible(&self) -> bool {
        self.panes
            .iter()
            .any(|pane| pane.terminal.image_tooltips_possible())
    }
}

pub(crate) struct SplitPaneSource<'a> {
    pub(crate) source: WindowFrameSource<'a>,
    pub(crate) output: &'a Mutex<terminal41::TermSnapshotOutput>,
    pub(crate) rect: ViewRect,
}

pub(crate) struct PreparedPane {
    pub(crate) id: ViewId,
    pub(crate) rect: ViewRect,
    pub(crate) focused: bool,
    pub(crate) terminal: PreparedTerminalFrame,
    route: Arc<session::SessionRoute>,
    pub(crate) command_editor: Option<commands41::CommandLineView>,
}

pub(crate) struct PreparedSplitWindowFrame {
    pub(crate) active_id: ViewId,
    pub(crate) panes: Vec<PreparedPane>,
    pub(crate) dividers: Vec<PaneDivider>,
    split_layout: term41::split::SplitLayout,
    pub(crate) interaction: FramePresentationState,
    snapshots: Vec<(ViewId, Arc<terminal41::TermSnapshot>)>,
}

pub(crate) fn read_snapshot(
    output: &Mutex<terminal41::TermSnapshotOutput>
) -> Arc<terminal41::TermSnapshot> {
    output.lock().read().clone()
}

pub(crate) struct WindowSnapshots {
    tabs: Vec<(ViewId, Arc<terminal41::TermSnapshot>)>,
    active: Arc<terminal41::TermSnapshot>,
}

impl WindowSnapshots {
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn active(&self) -> &terminal41::TermSnapshot {
        &self.active
    }

    pub(crate) fn snapshot_for(
        &self,
        id: ViewId,
    ) -> Option<&Arc<terminal41::TermSnapshot>> {
        self.tabs
            .iter()
            .find(|(tab_id, _)| *tab_id == id)
            .map(|(_, snapshot)| snapshot)
    }
}

pub(crate) fn collect_window_snapshots<'a>(
    snapshots: impl Iterator<Item = (ViewId, &'a Mutex<terminal41::TermSnapshotOutput>)>,
    active: ViewId,
    active_output: &Mutex<terminal41::TermSnapshotOutput>,
) -> WindowSnapshots {
    let mut tabs: Vec<_> = snapshots
        .map(|(id, output)| (id, read_snapshot(output)))
        .collect();
    let active_snapshot = tabs.iter().find(|(id, _)| *id == active).map_or_else(
        || read_snapshot(active_output),
        |(_, snapshot)| snapshot.clone(),
    );
    if tabs.is_empty() {
        // The software host can still paint a retained endpoint after its
        // entry is removed from the window's tab order.
        tabs.push((active, active_snapshot.clone()));
    }
    WindowSnapshots {
        tabs,
        active: active_snapshot,
    }
}

pub(crate) fn prepare_window_frame(
    source: WindowFrameSource<'_>,
    snapshots: WindowSnapshots,
    active_output: &Mutex<terminal41::TermSnapshotOutput>,
    row_pitch: FrameRowPitch,
    editing_tab: Option<ViewId>,
    script_status: Option<(&StatusText, u64)>,
    input: &Mutex<InputState>,
) -> PreparedWindowFrame {
    // Scripts and startup sizing can take time. Use a newer active snapshot
    // if it is ready, without waiting for a reader or the parser.
    let refreshed = active_output
        .try_lock()
        .map(|mut output| output.read().clone());
    let incoming = refreshed.as_ref().unwrap_or(&snapshots.active);
    let terminal = prepare_window_terminal(incoming, &source, row_pitch, script_status);
    let mut interaction = FramePresentationState::capture(
        &mut input.lock(),
        editing_tab,
        terminal.image_tooltips_possible(),
    );
    terminal.filter_interaction(&mut interaction);
    PreparedWindowFrame {
        terminal,
        interaction,
        snapshots: snapshots.tabs,
        id: source.id,
        route: source.route.clone(),
    }
}

pub(crate) fn prepare_split_window_frame(
    active_id: ViewId,
    pane_sources: &[SplitPaneSource<'_>],
    dividers: &[term41::split::Divider],
    snapshots: WindowSnapshots,
    cell_height: u32,
    editing_tab: Option<ViewId>,
    script_status: Option<(&StatusText, u64)>,
    input: &Mutex<InputState>,
) -> PreparedSplitWindowFrame {
    let mut panes = Vec::with_capacity(pane_sources.len());
    for pane in pane_sources {
        let refreshed = pane
            .output
            .try_lock()
            .map(|mut output| output.read().clone());
        let fallback = snapshots
            .snapshot_for(pane.source.id)
            .unwrap_or(&snapshots.active);
        let incoming = refreshed.as_ref().unwrap_or(fallback);
        let focused = pane.source.id == active_id;
        let terminal = prepare_window_terminal(
            incoming,
            &pane.source,
            FrameRowPitch::FitPane {
                cell_height,
                pane_height: pane.rect.height,
            },
            focused.then_some(script_status).flatten(),
        );
        panes.push(PreparedPane {
            id: pane.source.id,
            rect: pane.rect,
            focused,
            terminal,
            route: pane.source.route.clone(),
            command_editor: None,
        });
    }
    let any_tooltips = panes
        .iter()
        .any(|pane| pane.terminal.image_tooltips_possible());
    let mut interaction = {
        let mut state = input.lock();
        if editing_tab.is_some() {
            for pane in &mut panes {
                if !pane.terminal.is_suspended_interaction() {
                    pane.command_editor =
                        command_editor_view_for_input_tab(&state, pane.id).cloned();
                }
            }
        }
        FramePresentationState::capture(&mut state, editing_tab, any_tooltips)
    };
    let saved_hover = interaction.overlays.image_hover_pointer;
    if let Some(focused) = panes.iter().find(|pane| pane.focused) {
        focused.terminal.filter_interaction(&mut interaction);
        if focused.terminal.is_suspended_interaction()
            && panes
                .iter()
                .any(|pane| !pane.focused && pane.terminal.image_tooltips_possible())
        {
            interaction.overlays.image_hover_pointer = saved_hover;
        }
    }
    let split_layout = term41::split::SplitLayout {
        panes: panes
            .iter()
            .map(|pane| term41::split::PaneSlot {
                view_id: pane.id,
                rect: pane.rect,
            })
            .collect(),
        dividers: dividers.to_vec(),
    };
    let dividers = dividers
        .iter()
        .map(|divider| PaneDivider { rect: divider.rect })
        .collect();
    PreparedSplitWindowFrame {
        active_id,
        panes,
        dividers,
        split_layout,
        interaction,
        snapshots: snapshots.tabs,
    }
}

pub(crate) fn build_tab_bar_entries<'a>(
    interaction: &FramePresentationState,
    splits: &TabSplits,
    snapshots: &'a [(ViewId, Arc<terminal41::TermSnapshot>)],
    active_pane: ViewId,
    script_title: Option<&'a str>,
    surface_width: u32,
    cell: (u32, u32),
) -> (PresentedTabBar, Vec<renderer41::TabBarEntry<'a>>) {
    let snapshot_of = |id: ViewId| {
        snapshots
            .iter()
            .find(|(tab_id, _)| *tab_id == id)
            .map(|(_, snapshot)| snapshot.as_ref())
    };
    let (slots, entries) = if splits.tab_count() == 0 {
        interaction.entries(
            snapshots.iter().map(|(id, snapshot)| {
                (
                    renderer41::TabId(id.0),
                    snapshot.current_title.as_deref(),
                    snapshot.activity.as_ref(),
                )
            }),
            renderer41::TabId(active_pane.0),
            script_title,
        )
    } else {
        let displayed_tab = splits
            .tab_id_for_pane(active_pane)
            .unwrap_or(renderer41::TabId(active_pane.0));
        interaction.entries(
            splits.tabs().iter().map(|split_tab| {
                let focused = split_tab.focused_pane();
                let focused_snap = snapshot_of(focused);
                let title = focused_snap.and_then(|snap| snap.current_title.as_deref());
                let activity = focused_snap
                    .and_then(|snap| snap.activity.as_ref())
                    .or_else(|| {
                        split_tab.panes().into_iter().find_map(|pane| {
                            snapshot_of(pane).and_then(|snap| snap.activity.as_ref())
                        })
                    });
                (split_tab.tab_id, title, activity)
            }),
            displayed_tab,
            script_title,
        )
    };
    (
        PresentedTabBar::new(surface_width, cell.0, cell.1, slots, &entries),
        entries,
    )
}

impl PreparedWindowFrame {
    pub(crate) fn tabs<'a>(
        &'a self,
        splits: &TabSplits,
        script_title: Option<&'a str>,
        surface_width: u32,
        cell: (u32, u32),
    ) -> (PresentedTabBar, Vec<renderer41::TabBarEntry<'a>>) {
        build_tab_bar_entries(
            &self.interaction,
            splits,
            &self.snapshots,
            self.id,
            script_title,
            surface_width,
            cell,
        )
    }

    pub(crate) fn chrome<'a>(
        &'a self,
        tabs: &'a [renderer41::TabBarEntry<'a>],
        new_tab_text: smol_str::SmolStr,
        maximized: bool,
        focused: bool,
    ) -> FrameChrome<'a> {
        frame_chrome(&self.interaction, tabs, new_tab_text, maximized, focused)
    }

    pub(crate) fn into_pending(
        self,
        tab_bar: PresentedTabBar,
    ) -> PendingWindowFrame {
        PendingWindowFrame {
            id: self.id,
            panes: vec![PendingPaneFrame {
                id: self.id,
                terminal: self.terminal,
                route: self.route,
            }],
            split_layout: term41::split::SplitLayout::default(),
            tab_bar,
        }
    }
}

impl PreparedSplitWindowFrame {
    pub(crate) fn tabs<'a>(
        &'a self,
        splits: &TabSplits,
        script_title: Option<&'a str>,
        surface_width: u32,
        cell: (u32, u32),
    ) -> (PresentedTabBar, Vec<renderer41::TabBarEntry<'a>>) {
        build_tab_bar_entries(
            &self.interaction,
            splits,
            &self.snapshots,
            self.active_id,
            script_title,
            surface_width,
            cell,
        )
    }

    pub(crate) fn chrome<'a>(
        &'a self,
        tabs: &'a [renderer41::TabBarEntry<'a>],
        new_tab_text: smol_str::SmolStr,
        maximized: bool,
        focused: bool,
    ) -> FrameChrome<'a> {
        frame_chrome(&self.interaction, tabs, new_tab_text, maximized, focused)
    }

    pub(crate) fn pane_frames(&self) -> Vec<PaneFrame<'_>> {
        self.panes
            .iter()
            .map(|pane| PaneFrame {
                view_id: pane.id,
                rect: pane.rect,
                focused: pane.focused,
                terminal: pane.terminal.render_input(pane.id),
                command_editor: pane.command_editor.as_ref(),
            })
            .collect()
    }

    pub(crate) fn into_pending(
        self,
        tab_bar: PresentedTabBar,
    ) -> PendingWindowFrame {
        PendingWindowFrame {
            id: self.active_id,
            panes: self
                .panes
                .into_iter()
                .map(|pane| PendingPaneFrame {
                    id: pane.id,
                    terminal: pane.terminal,
                    route: pane.route,
                })
                .collect(),
            split_layout: self.split_layout,
            tab_bar,
        }
    }
}

fn frame_chrome<'a>(
    interaction: &'a FramePresentationState,
    tabs: &'a [renderer41::TabBarEntry<'a>],
    new_tab_text: smol_str::SmolStr,
    maximized: bool,
    focused: bool,
) -> FrameChrome<'a> {
    FrameChrome {
        tabs,
        new_tab_text,
        hovered_button: interaction.hovered_button,
        maximized,
        focused,
        tab_menu: interaction
            .tab_context_menu
            .as_ref()
            .map(|menu| (menu.x, menu.hovered_item)),
        gutter_popup: interaction.gutter_popup.as_ref(),
        command_editor: interaction.command_editor.as_ref(),
    }
}

pub(crate) fn commit_window_frame(
    frame: PendingWindowFrame,
    presented: bool,
    input: &Mutex<InputState>,
    launch_presented: &mut bool,
    proxy: &WindowProxy,
) {
    let image_tooltips_possible = frame.image_tooltips_possible();
    let PendingWindowFrame {
        id,
        panes,
        split_layout,
        tab_bar,
    } = frame;
    let mut acknowledged_launch = false;
    for pane in &panes {
        pane.terminal.commit_if_presented(&pane.route, presented);
        if presented && pane.id == id && pane.terminal.acknowledge_launch(launch_presented) {
            acknowledged_launch = true;
        }
    }
    if presented {
        input.lock().record_terminal_presentation(
            id,
            tab_bar,
            split_layout,
            image_tooltips_possible,
        );
        if acknowledged_launch {
            proxy.send_lifecycle_event(WindowLifecycleEvent::LaunchPresented);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FrameRowPitch {
    Fit {
        cell_height: u32,
        surface_height: u32,
    },
    FitPane {
        cell_height: u32,
        pane_height: u32,
    },
    #[cfg(test)]
    Fixed(f32),
    #[cfg(test)]
    Unavailable,
}

impl FrameRowPitch {
    fn resolve(
        self,
        snapshot: &terminal41::TermSnapshot,
    ) -> f32 {
        match self {
            Self::Fit {
                cell_height,
                surface_height,
            } => renderer41::layout::FrameLayout::snapshot_row_pitch(
                cell_height,
                true,
                surface_height,
                snapshot,
            ),
            Self::FitPane {
                cell_height,
                pane_height,
            } => view41::terminal_cell_pitch(
                pane_height,
                cell_height,
                snapshot.total_rows,
                snapshot.search_active,
            ),
            #[cfg(test)]
            Self::Fixed(pitch) => pitch,
            #[cfg(test)]
            Self::Unavailable => panic!("the retained scene must not sample live images"),
        }
    }
}

pub(crate) fn prepare_window_terminal(
    snapshot: &Arc<terminal41::TermSnapshot>,
    source: &WindowFrameSource<'_>,
    pitch: FrameRowPitch,
    script_status: Option<(&StatusText, u64)>,
) -> PreparedTerminalFrame {
    if !snapshot.synchronized_update_active
        && source
            .startup_grid
            .is_some_and(|grid| grid != (snapshot.viewport_cols, snapshot.total_rows))
    {
        return prepare_pending_terminal_frame(snapshot, source.route, source.worker_failed);
    }
    prepare_terminal_frame(
        snapshot,
        source.route,
        source.terminal,
        source.worker_failed,
        pitch,
        script_status,
    )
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
        view_id: ViewId,
    ) -> TerminalFrame<'_> {
        TerminalFrame {
            view_id,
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

    fn is_suspended_interaction(&self) -> bool {
        self.is_pending_snapshot() || self.source == TerminalFrameSource::RetainedAfterWorkerFailure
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

fn prepare_pending_terminal_frame(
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
    row_pitch: FrameRowPitch,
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
        let pitch = std::cell::LazyCell::new(|| row_pitch.resolve(incoming));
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
    let (tab, _, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let mut snapshot = terminal41::test_support::empty_snapshot(80, 24);
    let mut prompt = renderer41::local_status_line_row("prompt", 80, 0, 1, &snapshot.palette);
    prompt.sticky_prompt = true;
    let prompt = Arc::new(prompt);
    snapshot.visuals.sticky_prompt = Some(prompt.clone());
    let mut snapshot = Arc::new(snapshot);
    let prepare = |snapshot: &Arc<terminal41::TermSnapshot>| {
        prepare_terminal_frame(
            snapshot,
            &tab.route,
            &tab.terminal,
            false,
            FrameRowPitch::Fixed(16.0),
            None,
        )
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

    let (tab, _endpoint, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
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
            FrameRowPitch::Fixed(16.0),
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
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let mut processor = terminal41::TerminalProcessor::new();
    let mut publish = |bytes: &[u8]| {
        let mut terminal = tab.terminal.lock();
        processor.process_bytes(&mut terminal, bytes);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let prepare = |snapshot| {
        prepare_terminal_frame(
            snapshot,
            &tab.route,
            &tab.terminal,
            false,
            FrameRowPitch::Fixed(15.5),
            None,
        )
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
        // Sentinel 0 never matches live snapshots (>= 1), so reusing
        // active_tab_id after closing the last terminal always resets cached
        // rows.
        reset_generation: 0,
    }
}
