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
    pub(crate) hovered_link: Option<Vec<terminal41::HoveredUrlRow>>,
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
    completion_popup: Option<(ViewId, (f32, f32, f32, f32))>,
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
    pub(crate) completion_popup: Option<(ViewId, (f32, f32, f32, f32))>,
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
    completion_popup: Option<(ViewId, (f32, f32, f32, f32))>,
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_window_frame(
    source: WindowFrameSource<'_>,
    snapshots: WindowSnapshots,
    active_output: &Mutex<terminal41::TermSnapshotOutput>,
    row_pitch: FrameRowPitch,
    editing_tab: Option<ViewId>,
    script_status: Option<(&StatusText, u64)>,
    input: &Mutex<InputState>,
    fonts: Option<&mut font41::FontSystem>,
) -> PreparedWindowFrame {
    // Scripts and startup sizing can take time. Use a newer active snapshot
    // if it is ready, without waiting for a reader or the parser.
    let refreshed = active_output
        .try_lock()
        .map(|mut output| output.read().clone());
    let incoming = refreshed.as_ref().unwrap_or(&snapshots.active);
    let mut terminal = prepare_window_terminal(incoming, &source, row_pitch, script_status);
    let (mut interaction, hover_ctx, view_metrics, tab_bar_height) = {
        let mut state = input.lock();
        let hover = capture_url_hover(&state);
        let (view_metrics, tab_bar_height) = capture_pane_metrics(&state);
        let interaction = FramePresentationState::capture(
            &mut state,
            editing_tab,
            terminal.image_tooltips_possible(),
        );
        (interaction, hover, view_metrics, tab_bar_height)
    };
    terminal.filter_interaction(&mut interaction);
    let pane_rect = single_pane_rect(tab_bar_height, row_pitch);
    let completion_popup = pane_rect.and_then(|rect| {
        let resolved = interaction.overlays.resolve();
        let chrome = resolved.resolve_chrome(
            &terminal.scene.snapshot,
            terminal.mode().is_frozen(),
            interaction.tab_context_menu.as_ref().map(|_| ()),
            interaction.gutter_popup.as_ref(),
            interaction.command_editor.as_ref(),
        );
        let editor = chrome.completion_editor?;
        completion_popup_rect(
            &terminal.scene.snapshot,
            terminal.captured_selection.as_deref(),
            editor,
            view_metrics,
            rect,
            fonts,
        )
        .map(|popup_rect| (source.id, popup_rect))
    });
    if let Some(ctx) = hover_ctx
        && let Some(pane_rect) = pane_rect
    {
        terminal.hovered_link = resolve_hovered_link_for_pane(
            &ctx,
            pane_rect,
            &terminal,
            source.terminal,
            completion_popup.map(|(_, rect)| rect),
        );
    }
    PreparedWindowFrame {
        terminal,
        interaction,
        snapshots: snapshots.tabs,
        id: source.id,
        route: source.route.clone(),
        completion_popup,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_split_window_frame(
    active_id: ViewId,
    pane_sources: &[SplitPaneSource<'_>],
    dividers: &[term41::split::Divider],
    snapshots: WindowSnapshots,
    cell_height: u32,
    editing_tab: Option<ViewId>,
    script_status: Option<(&StatusText, u64)>,
    input: &Mutex<InputState>,
    fonts: Option<&mut font41::FontSystem>,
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
    let (mut interaction, hover_ctx, view_metrics) = {
        let mut state = input.lock();
        let hover = capture_url_hover(&state);
        let (view_metrics, _) = capture_pane_metrics(&state);
        if editing_tab.is_some() {
            for pane in &mut panes {
                if !pane.terminal.is_suspended_interaction() {
                    pane.command_editor =
                        command_editor_view_for_input_tab(&state, pane.id).cloned();
                }
            }
        }
        (
            FramePresentationState::capture(&mut state, editing_tab, any_tooltips),
            hover,
            view_metrics,
        )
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
    // Split renderers paint completion candidates only for the focused pane,
    // so compute and record the popup geometry for the focused pane alone.
    let completion_popup = panes.iter().find(|pane| pane.focused).and_then(|focused| {
        let resolved = interaction.overlays.resolve();
        let chrome = resolved.resolve_chrome(
            &focused.terminal.scene.snapshot,
            focused.terminal.mode().is_frozen(),
            interaction.tab_context_menu.as_ref().map(|_| ()),
            interaction.gutter_popup.as_ref(),
            focused.command_editor.as_ref(),
        );
        let editor = chrome.completion_editor?;
        completion_popup_rect(
            &focused.terminal.scene.snapshot,
            focused.terminal.captured_selection.as_deref(),
            editor,
            view_metrics,
            focused.rect,
            fonts,
        )
        .map(|popup_rect| (focused.id, popup_rect))
    });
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
    if let Some(ctx) = hover_ctx
        && let term41::split::SplitHit::Pane { view_id, .. } = term41::split::hit_test_layout(
            &split_layout,
            f64::from(ctx.pointer.0),
            f64::from(ctx.pointer.1),
            term41::split::DIVIDER_HIT_SLOP,
        )
        && let Some((pane, pane_source)) = panes
            .iter_mut()
            .zip(pane_sources)
            .find(|(pane, _)| pane.id == view_id)
    {
        let popup_rect = completion_popup
            .filter(|(popup_id, _)| *popup_id == pane.id)
            .map(|(_, rect)| rect);
        pane.terminal.hovered_link = resolve_hovered_link_for_pane(
            &ctx,
            pane.rect,
            &pane.terminal,
            pane_source.source.terminal,
            popup_rect,
        );
    }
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
        completion_popup,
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
            completion_popup: self.completion_popup,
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
            completion_popup: self.completion_popup,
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
        completion_popup,
    } = frame;
    let mut acknowledged_launch = false;
    for pane in &panes {
        let pane_popup = completion_popup
            .filter(|(popup_id, _)| *popup_id == pane.id)
            .map(|(_, rect)| rect);
        pane.terminal
            .commit_if_presented_with_popup(&pane.route, presented, pane_popup);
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
            hovered_link: None,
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
            hovered_link: self.hovered_link.as_deref(),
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

    #[cfg(all(test, unix))]
    pub(crate) fn commit_if_presented(
        &self,
        route: &session::SessionRoute,
        presented: bool,
    ) {
        self.commit_if_presented_with_popup(route, presented, None);
    }

    pub(crate) fn commit_if_presented_with_popup(
        &self,
        route: &session::SessionRoute,
        presented: bool,
        completion_popup: Option<(f32, f32, f32, f32)>,
    ) {
        if !presented {
            return;
        }
        if matches!(
            self.source,
            TerminalFrameSource::Live
                | TerminalFrameSource::NewCapture
                | TerminalFrameSource::PreviousPresentation
        ) {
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
            route.commit_presentation_with_completion_popup(self.scene.clone(), completion_popup);
        } else {
            route.set_completion_popup(None);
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
                terminal.viewport_offset(),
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

struct UrlHoverContext {
    pointer: (f32, f32),
    modifiers: crate::window_host::UrlHoverModifiers,
    view_metrics: view41::ViewMetrics,
}

fn capture_pane_metrics(state: &InputState) -> (view41::ViewMetrics, u32) {
    let tab_bar_height = if state.tab_count == 0 {
        0
    } else {
        renderer41::layout::tab_bar_height(state.cell_height)
    };
    (
        view41::ViewMetrics {
            cell_width: state.cell_width,
            cell_height: state.cell_height,
            gutter_width: state.gutter_width,
        },
        tab_bar_height,
    )
}

fn capture_url_hover(state: &InputState) -> Option<UrlHoverContext> {
    let pointer = state.url_hover_pointer()?;
    if state.cell_width == 0 || state.cell_height == 0 {
        return None;
    }
    let (view_metrics, _) = capture_pane_metrics(state);
    Some(UrlHoverContext {
        pointer,
        modifiers: state.url_hover_modifiers,
        view_metrics,
    })
}

fn single_pane_rect(
    tab_bar_height: u32,
    row_pitch: FrameRowPitch,
) -> Option<ViewRect> {
    match row_pitch {
        FrameRowPitch::Fit { surface_height, .. } => Some(ViewRect::new(
            0,
            tab_bar_height,
            u32::MAX,
            surface_height.saturating_sub(tab_bar_height),
        )),
        FrameRowPitch::FitPane { pane_height, .. } => {
            Some(ViewRect::new(0, tab_bar_height, u32::MAX, pane_height))
        }
        #[cfg(test)]
        _ => None,
    }
}

fn hover_blocked_by_mouse_tracking(
    snapshot: &terminal41::TermSnapshot,
    terminal: &terminal41::Terminal,
    modifiers: crate::window_host::UrlHoverModifiers,
    viewport_row: u32,
) -> bool {
    if modifiers.shift && !terminal.pane().modes.reports_shift_mouse() {
        return false;
    }
    let live_tracking =
        terminal41::host::mouse_tracking_enabled(terminal.pane().modes.mouse_tracking);
    let displayed_tracking = terminal41::host::mouse_tracking_enabled(snapshot.mouse_tracking);
    let viewport = terminal.viewport();
    let scene_matches = snapshot.on_alt_screen == terminal.on_alt_screen()
        && snapshot.mouse_tracking == terminal.pane().modes.mouse_tracking
        && snapshot.viewport_cols == viewport.cols
        && snapshot.viewport_rows == viewport.rows
        && snapshot.viewport_offset == terminal.viewport_offset()
        && snapshot.total_rows == terminal41::view::total_rows(terminal.active(), viewport)
        && snapshot.search_active == terminal.search().is_active();
    if !scene_matches {
        return live_tracking || displayed_tracking;
    }
    if !live_tracking {
        return false;
    }
    // Match `mouse_report_position_on_live_scene`: clicks on displayed pinned
    // prompts and scrollback rows have no application report position, so they
    // fall through to the terminal.
    if renderer41::frame_state::sticky_prompt_covers_row(snapshot, viewport_row) {
        return false;
    }
    snapshot
        .host_mouse_row_at_viewport_row(viewport_row)
        .is_some()
}

/// Return whether `pointer` lies inside a pixel-aligned `(x, y, width, height)`
/// rectangle.
pub(crate) fn rect_contains(
    (x, y, w, h): (f32, f32, f32, f32),
    pointer: (f32, f32),
) -> bool {
    pointer.0 >= x && pointer.0 < x + w && pointer.1 >= y && pointer.1 < y + h
}

/// Return the pixel-aligned window-space bounding box of the command completion
/// candidate popup for `snapshot` inside `pane_rect`, sharing the exact layout
/// used during painting.
pub(crate) fn completion_popup_rect(
    snapshot: &terminal41::TermSnapshot,
    selection: Option<&terminal41::selection::CapturedSelection>,
    editor: &commands41::CommandLineView,
    metrics: view41::ViewMetrics,
    pane_rect: ViewRect,
    fonts: Option<&mut font41::FontSystem>,
) -> Option<(f32, f32, f32, f32)> {
    if metrics.cell_width == 0 || metrics.cell_height == 0 {
        return None;
    }
    let pane_layout = renderer41::layout::FrameLayout::for_snapshot_metrics(
        metrics.cell_width,
        metrics.cell_height,
        metrics.gutter_width,
        false,
        pane_rect.height,
        snapshot,
    );
    let (x, y, w, h) = renderer41::overlay::command_completion_popup_rect(
        snapshot,
        selection,
        editor,
        &pane_layout,
        fonts,
    )?;
    Some((x + pane_rect.x as f32, y + pane_rect.y as f32, w, h))
}

/// Return whether any foreground image (`z_index >= 0`) covers `pointer` in
/// `pane_rect` for `snapshot`.
pub(crate) fn foreground_image_contains(
    snapshot: &terminal41::TermSnapshot,
    images: &[terminal41::VisibleImage],
    metrics: view41::ViewMetrics,
    pane_rect: ViewRect,
    pointer: (f32, f32),
) -> bool {
    if images.is_empty() || metrics.cell_width == 0 || metrics.cell_height == 0 {
        return false;
    }
    let pane_layout = renderer41::layout::FrameLayout::for_snapshot_metrics(
        metrics.cell_width,
        metrics.cell_height,
        metrics.gutter_width,
        false,
        pane_rect.height,
        snapshot,
    );
    let surface_w = if pane_rect.width == u32::MAX {
        pane_layout.gutter_px + snapshot.viewport_cols as f32 * pane_layout.cell_w
    } else {
        pane_rect.width as f32
    };
    let local = (
        pointer.0 - pane_rect.x as f32,
        pointer.1 - pane_rect.y as f32,
    );
    pane_layout.foreground_image_contains(
        snapshot,
        images,
        (surface_w, pane_rect.height as f32),
        local,
    )
}

fn resolve_hovered_link_for_pane(
    ctx: &UrlHoverContext,
    pane_rect: ViewRect,
    terminal_frame: &PreparedTerminalFrame,
    terminal: &Mutex<terminal41::Terminal>,
    completion_popup: Option<(f32, f32, f32, f32)>,
) -> Option<Vec<terminal41::HoveredUrlRow>> {
    if terminal_frame.is_suspended_interaction() {
        return None;
    }
    let snapshot = &terminal_frame.scene.snapshot;
    if completion_popup.is_some_and(|rect| rect_contains(rect, ctx.pointer))
        || foreground_image_contains(
            snapshot,
            &terminal_frame.scene.images,
            ctx.view_metrics,
            pane_rect,
            ctx.pointer,
        )
    {
        return None;
    }
    let geometry = view41::ViewViewport::presented(ctx.view_metrics, pane_rect, snapshot);
    let pos = (f64::from(ctx.pointer.0), f64::from(ctx.pointer.1));
    if !geometry.contains(pos)
        || geometry.status_contains(snapshot.status_line_row, pos.1)
        || pos.1 >= geometry.bottom()
    {
        return None;
    }
    let hit = geometry.mouse_position_with_offset(pos, 0);
    let offset = renderer41::layout::terminal_block_y_offset_rows(&snapshot.rows, snapshot);
    let row = snapshot.rows.iter().find(|row| {
        row.screen_row < snapshot.viewport_rows
            && renderer41::layout::snapshot_display_row(row.screen_row, snapshot, offset) == hit.row
    })?;

    let hovered = if let Some(guard) = terminal.try_lock() {
        if hover_blocked_by_mouse_tracking(snapshot, &guard, ctx.modifiers, hit.row) {
            return None;
        }
        let live_terminal = (!terminal_frame.mode().is_frozen()).then_some(&*guard);
        terminal41::url::plain_text_url_at_snapshot_with_terminal(
            snapshot,
            live_terminal,
            row.screen_row,
            hit.col,
        )
    } else {
        // Without locking the terminal we cannot verify whether XTSHIFTESCAPE
        // claimed Shift, so suppress hover underlines while mouse tracking is
        // active until the next frame can inspect the terminal modes.
        if terminal41::host::mouse_tracking_enabled(snapshot.mouse_tracking) {
            return None;
        }
        terminal41::url::plain_text_url_at_snapshot(snapshot, row.screen_row, hit.col)
    };
    hovered.filter(|h| !h.rows.is_empty()).map(|h| h.rows)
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
        host_mouse_rows: terminal41::HostMouseRowMap::default(),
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

#[cfg(all(test, unix))]
#[test]
fn ctrl_hover_underlines_plain_text_url_and_respects_mouse_tracking_and_detect_urls() {
    let (tab, endpoint, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let mut processor = TerminalProcessor::new();
    let snapshot = {
        let mut terminal = endpoint.terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?1049hSee https://hover.example now");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let input = Mutex::new(InputState {
        cell_width: 10,
        cell_height: 20,
        gutter_width: 0,
        tab_count: 0,
        image_hover_pointer: Some((65.0, 10.0)), // col 6, row 0 ('t' in https://hover.example)
        ..Default::default()
    });
    let make_frame = |input: &Mutex<InputState>, snap: &Arc<terminal41::TermSnapshot>| {
        let source = WindowFrameSource {
            id: tab.id,
            route: &tab.route,
            terminal: &tab.terminal,
            worker_failed: false,
            startup_grid: None,
        };
        let snapshots = WindowSnapshots {
            tabs: vec![(tab.id, snap.clone())],
            active: snap.clone(),
        };
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
        let output = Mutex::new(output);
        prepare_window_frame(
            source,
            snapshots,
            &output,
            FrameRowPitch::Fit {
                cell_height: 20,
                surface_height: 24 * 20,
            },
            None,
            None,
            input,
            None,
        )
    };

    // Without Ctrl held, no plain-text URL underline is produced.
    let without_ctrl = make_frame(&input, &snapshot);
    assert_eq!(without_ctrl.terminal.hovered_link, None);

    // With Ctrl held (and !Alt), the hovered URL's visible span is underlined.
    input.lock().url_hover_modifiers = crate::window_host::UrlHoverModifiers {
        ctrl_no_alt: true,
        shift: false,
    };
    let with_ctrl = make_frame(&input, &snapshot);
    assert_eq!(
        with_ctrl.terminal.hovered_link,
        Some(vec![terminal41::HoveredUrlRow {
            screen_row: 0,
            start_col: 4,
            end_col: 25,
        }])
    );

    // Disabling `detect_urls` suppresses the hover underline.
    input.lock().set_detect_urls(false);
    assert_eq!(make_frame(&input, &snapshot).terminal.hovered_link, None);
    input.lock().set_detect_urls(true);

    // Under mouse tracking, Ctrl alone does not underline; Ctrl+Shift does.
    let tracked_snapshot = {
        let mut terminal = endpoint.terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?1000h");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    assert_eq!(
        make_frame(&input, &tracked_snapshot).terminal.hovered_link,
        None
    );
    input.lock().url_hover_modifiers.shift = true;
    assert_eq!(
        make_frame(&input, &tracked_snapshot).terminal.hovered_link,
        Some(vec![terminal41::HoveredUrlRow {
            screen_row: 0,
            start_col: 4,
            end_col: 25,
        }])
    );

    // When the terminal lock is contended while mouse tracking is active,
    // fallback hover suppresses the underline rather than guessing whether
    // XTSHIFTESCAPE claimed Shift.
    let _busy = endpoint.terminal.lock();
    let contended_source = WindowFrameSource {
        id: tab.id,
        route: &tab.route,
        terminal: &tab.terminal,
        worker_failed: false,
        startup_grid: None,
    };
    let contended_snapshots = WindowSnapshots {
        tabs: vec![(tab.id, tracked_snapshot.clone())],
        active: tracked_snapshot.clone(),
    };
    let contended = prepare_window_frame(
        contended_source,
        contended_snapshots,
        &tab.snapshot_output,
        FrameRowPitch::Fit {
            cell_height: 20,
            surface_height: 24 * 20,
        },
        None,
        None,
        &input,
        None,
    );
    assert_eq!(contended.terminal.hovered_link, None);
}

#[cfg(all(test, unix))]
#[test]
fn ctrl_hover_underlines_scrollback_and_sticky_prompt_urls_during_mouse_tracking() {
    let (tab, endpoint, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let mut processor = TerminalProcessor::new();
    let scrolled_snapshot = {
        let mut terminal = endpoint.terminal.lock();
        processor.process_bytes(&mut terminal, b"https://scrollback.example\r\n");
        for i in 0..22 {
            processor.process_bytes(&mut terminal, format!("line {i}\r\n").as_bytes());
        }
        processor.process_bytes(
            &mut terminal,
            b"https://live.example\r\nbottom 1\r\nbottom 2\x1b[?1000h",
        );
        terminal.scroll_viewport_up(2);
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let make_frame = |pointer: (f32, f32), snap: &Arc<terminal41::TermSnapshot>| {
        let input = Mutex::new(InputState {
            cell_width: 10,
            cell_height: 20,
            gutter_width: 0,
            tab_count: 0,
            image_hover_pointer: Some(pointer),
            url_hover_modifiers: crate::window_host::UrlHoverModifiers {
                ctrl_no_alt: true,
                shift: false,
            },
            ..Default::default()
        });
        let source = WindowFrameSource {
            id: tab.id,
            route: &tab.route,
            terminal: &tab.terminal,
            worker_failed: false,
            startup_grid: None,
        };
        let snapshots = WindowSnapshots {
            tabs: vec![(tab.id, snap.clone())],
            active: snap.clone(),
        };
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
        let output = Mutex::new(output);
        prepare_window_frame(
            source,
            snapshots,
            &output,
            FrameRowPitch::Fit {
                cell_height: 20,
                surface_height: 24 * 20,
            },
            None,
            None,
            &input,
            None,
        )
    };

    // Row 0 is scrolled into scrollback, so Ctrl-hover underlines it even
    // while mouse tracking is enabled.
    assert_eq!(
        make_frame((55.0, 10.0), &scrolled_snapshot)
            .terminal
            .hovered_link,
        Some(vec![terminal41::HoveredUrlRow {
            screen_row: 0,
            start_col: 0,
            end_col: 26,
        }])
    );

    // Row 23 is still part of the live screen area and contains
    // `https://live.example`, so mouse tracking suppresses Ctrl-hover there
    // while Ctrl+Shift still underlines it.
    assert!(
        scrolled_snapshot.rows[23]
            .cells
            .concat()
            .starts_with("https://live.example")
    );
    let live_row_y = 23.0 * 20.0 + 10.0;
    assert_eq!(
        make_frame((55.0, live_row_y), &scrolled_snapshot)
            .terminal
            .hovered_link,
        None
    );

    // On the live viewport with mouse tracking enabled, a pinned OSC 133
    // sticky prompt on row 0 is not reported to the application and still
    // underlines on Ctrl-hover.
    let (sticky_tab, sticky_endpoint, _sticky_reader) =
        test_support::test_tab_pty(ViewId(2), "exec cat");
    let sticky_snapshot = {
        let mut terminal = sticky_endpoint.terminal.lock();
        processor.process_bytes(
            &mut terminal,
            b"\x1b]133;A\x07https://sticky.example\x1b]133;B\x07\r\n\x1b]133;C\x07",
        );
        for i in 0..26 {
            processor.process_bytes(&mut terminal, format!("out {i}\r\n").as_bytes());
        }
        processor.process_bytes(&mut terminal, b"\x1b[?1000h");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let sticky_input = Mutex::new(InputState {
        cell_width: 10,
        cell_height: 20,
        gutter_width: 0,
        tab_count: 0,
        image_hover_pointer: Some((55.0, 10.0)),
        url_hover_modifiers: crate::window_host::UrlHoverModifiers {
            ctrl_no_alt: true,
            shift: false,
        },
        ..Default::default()
    });
    let sticky_source = WindowFrameSource {
        id: sticky_tab.id,
        route: &sticky_tab.route,
        terminal: &sticky_tab.terminal,
        worker_failed: false,
        startup_grid: None,
    };
    let sticky_snapshots = WindowSnapshots {
        tabs: vec![(sticky_tab.id, sticky_snapshot.clone())],
        active: sticky_snapshot.clone(),
    };
    let (_, sticky_output) =
        terminal41::terminal_snapshot_buffer(&mut sticky_endpoint.terminal.lock());
    let sticky_output = Mutex::new(sticky_output);
    let sticky_frame = prepare_window_frame(
        sticky_source,
        sticky_snapshots,
        &sticky_output,
        FrameRowPitch::Fit {
            cell_height: 20,
            surface_height: 24 * 20,
        },
        None,
        None,
        &sticky_input,
        None,
    );
    assert!(sticky_frame.terminal.scene.snapshot.rows[0].sticky_prompt);
    assert_eq!(
        sticky_frame.terminal.hovered_link,
        Some(vec![terminal41::HoveredUrlRow {
            screen_row: 0,
            start_col: 0,
            end_col: 22,
        }])
    );

    // Commit that sticky-prompt scene, start a synchronized update, and clear
    // scrollback/screen while homing the live cursor to row 0. Because the
    // frozen presented frame still displays the pinned prompt at row 0, mouse
    // tracking excludes row 0 (clicks and wheel stay local on the displayed
    // prompt) and Ctrl-hover keeps the displayed prompt URL underlined.
    sticky_tab
        .route
        .commit_presentation(sticky_frame.terminal.scene.clone());
    let home_snapshot = {
        let mut terminal = sticky_endpoint.terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?2026h\x1b[3J\x1b[2J\x1b[H");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let (_, home_output) =
        terminal41::terminal_snapshot_buffer(&mut sticky_endpoint.terminal.lock());
    let home_output = Mutex::new(home_output);
    let frozen_source = WindowFrameSource {
        id: sticky_tab.id,
        route: &sticky_tab.route,
        terminal: &sticky_tab.terminal,
        worker_failed: false,
        startup_grid: None,
    };
    let frozen_snapshots = WindowSnapshots {
        tabs: vec![(sticky_tab.id, home_snapshot.clone())],
        active: home_snapshot,
    };
    let frozen_frame = prepare_window_frame(
        frozen_source,
        frozen_snapshots,
        &home_output,
        FrameRowPitch::Fit {
            cell_height: 20,
            surface_height: 24 * 20,
        },
        None,
        None,
        &sticky_input,
        None,
    );
    assert!(frozen_frame.terminal.scene.snapshot.rows[0].sticky_prompt);
    assert_eq!(
        frozen_frame.terminal.hovered_link,
        Some(vec![terminal41::HoveredUrlRow {
            screen_row: 0,
            start_col: 0,
            end_col: 22,
        }])
    );
}

#[cfg(all(test, unix))]
#[test]
fn split_pane_ctrl_hover_excludes_divider_resize_slop() {
    let (left_tab, left_ep, _left_reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let (right_tab, right_ep, _right_reader) = test_support::test_tab_pty(ViewId(2), "exec cat");
    let mut processor = TerminalProcessor::new();
    let left_snap = {
        let mut terminal = left_ep.terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?1049hleft");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let right_snap = {
        let mut terminal = right_ep.terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?1049hhttps://right.example");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let (_, left_out) = terminal41::terminal_snapshot_buffer(&mut left_ep.terminal.lock());
    let (_, right_out) = terminal41::terminal_snapshot_buffer(&mut right_ep.terminal.lock());
    let left_out = Mutex::new(left_out);
    let right_out = Mutex::new(right_out);

    let left_rect = ViewRect::new(0, 0, 200, 240);
    let divider = term41::split::Divider {
        node_id: term41::split::SplitNodeId(1),
        axis: term41::split::SplitAxis::Horizontal,
        rect: ViewRect::new(200, 0, 2, 240),
        container: ViewRect::new(0, 0, 402, 240),
        min_first_span: 10,
        min_second_span: 10,
    };
    let right_rect = ViewRect::new(202, 0, 200, 240);

    let run = |pointer_x: f32| {
        let input = Mutex::new(InputState {
            cell_width: 10,
            cell_height: 20,
            gutter_width: 0,
            tab_count: 0,
            image_hover_pointer: Some((pointer_x, 10.0)),
            url_hover_modifiers: crate::window_host::UrlHoverModifiers {
                ctrl_no_alt: true,
                shift: false,
            },
            ..Default::default()
        });
        let pane_sources = [
            SplitPaneSource {
                source: WindowFrameSource {
                    id: left_tab.id,
                    route: &left_tab.route,
                    terminal: &left_tab.terminal,
                    worker_failed: false,
                    startup_grid: None,
                },
                output: &left_out,
                rect: left_rect,
            },
            SplitPaneSource {
                source: WindowFrameSource {
                    id: right_tab.id,
                    route: &right_tab.route,
                    terminal: &right_tab.terminal,
                    worker_failed: false,
                    startup_grid: None,
                },
                output: &right_out,
                rect: right_rect,
            },
        ];
        let snapshots = WindowSnapshots {
            tabs: vec![
                (left_tab.id, left_snap.clone()),
                (right_tab.id, right_snap.clone()),
            ],
            active: right_snap.clone(),
        };
        prepare_split_window_frame(
            right_tab.id,
            &pane_sources,
            &[divider],
            snapshots,
            20,
            None,
            None,
            &input,
            None,
        )
    };

    // x = 204 is inside the right pane (`right_rect.x == 202`) on col 0 of
    // `https://right.example`, but still inside the 4px divider hit slop
    // (`202 + 4 = 206`), so Ctrl-hover must not underline it.
    let in_slop = run(204.0);
    assert_eq!(in_slop.panes[1].terminal.hovered_link, None);

    // x = 208 is past the divider slop and on col 0 of `https://right.example`.
    let past_slop = run(208.0);
    assert_eq!(
        past_slop.panes[1].terminal.hovered_link,
        Some(vec![terminal41::HoveredUrlRow {
            screen_row: 0,
            start_col: 0,
            end_col: 21,
        }])
    );

    // Unfocused split panes never paint completion popups, so stale completion
    // candidates stored on an unfocused pane must not suppress URL hover there.
    let (unfocused_tab, unfocused_ep, _unfocused_reader) =
        test_support::test_tab_pty(ViewId(3), "exec cat");
    let unfocused_snap = {
        let mut terminal = unfocused_ep.terminal.lock();
        terminal.resize(40, 6);
        processor.process_bytes(
            &mut terminal,
            b"line0\r\nline1\r\nline2\r\nline3\r\nhttps://unfocused.example\r\n$ ",
        );
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let (_, unfocused_out) =
        terminal41::terminal_snapshot_buffer(&mut unfocused_ep.terminal.lock());
    let unfocused_out = Mutex::new(unfocused_out);
    let unfocused_input = Mutex::new({
        let mut state = InputState {
            cell_width: 10,
            cell_height: 20,
            gutter_width: 0,
            tab_count: 0,
            image_hover_pointer: Some((45.0, 4.0 * 20.0 + 10.0)),
            url_hover_modifiers: crate::window_host::UrlHoverModifiers {
                ctrl_no_alt: true,
                shift: false,
            },
            ..Default::default()
        };
        Arc::make_mut(&mut state.command_editor_config).enabled = true;
        state.command_editor_views.insert(
            unfocused_tab.id,
            commands41::CommandLineView {
                text: "cd ".into(),
                cursor: 3,
                cursor_style: commands41::CommandEditorCursorStyle::Beam,
                spans: Vec::new(),
                selection: None,
                completion: None,
                candidates: vec!["alpha".into(), "beta".into()],
                candidate_index: 0,
            },
        );
        state
    });
    let unfocused_rect = ViewRect::new(0, 0, 200, 6 * 20);
    let focused_rect = ViewRect::new(202, 0, 200, 6 * 20);
    let split_sources = [
        SplitPaneSource {
            source: WindowFrameSource {
                id: unfocused_tab.id,
                route: &unfocused_tab.route,
                terminal: &unfocused_tab.terminal,
                worker_failed: false,
                startup_grid: None,
            },
            output: &unfocused_out,
            rect: unfocused_rect,
        },
        SplitPaneSource {
            source: WindowFrameSource {
                id: right_tab.id,
                route: &right_tab.route,
                terminal: &right_tab.terminal,
                worker_failed: false,
                startup_grid: None,
            },
            output: &right_out,
            rect: focused_rect,
        },
    ];
    let split_snapshots = WindowSnapshots {
        tabs: vec![
            (unfocused_tab.id, unfocused_snap.clone()),
            (right_tab.id, right_snap.clone()),
        ],
        active: right_snap,
    };
    let unfocused_frame = prepare_split_window_frame(
        right_tab.id,
        &split_sources,
        &[divider],
        split_snapshots,
        20,
        Some(right_tab.id),
        None,
        &unfocused_input,
        None,
    );
    assert_eq!(unfocused_frame.completion_popup, None);
    assert!(unfocused_frame.panes[0].terminal.hovered_link.is_some());
}

#[cfg(all(test, unix))]
#[test]
fn ctrl_hover_uses_presented_snapshot_mouse_row_map_during_synchronized_output() {
    let (tab, endpoint, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let mut processor = TerminalProcessor::new();
    let frozen_snapshot = {
        let mut terminal = endpoint.terminal.lock();
        processor.process_bytes(
            &mut terminal,
            b"\x1b[?1000hhttps://sync.example\r\nline2\r\nline3",
        );
        // Freeze the presented frame with synchronized output, then clear the
        // live screen and home the cursor so the live buffer shrinks to 1 row
        // while the displayed synchronized frame still shows 3 rows.
        processor.process_bytes(&mut terminal, b"\x1b[?2026h\x1b[2J\x1b[H");
        Arc::new(terminal41::snapshot_terminal(&mut terminal))
    };
    let (_, output) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
    let output = Mutex::new(output);
    let frozen_scene = frozen_snapshot
        .synchronized_scene
        .as_ref()
        .expect("synchronized scene");
    // Row 21 of a 24-row bottom-aligned 3-row scene holds the URL, which is a
    // valid host mouse row in the presented frame even though the live screen
    // now has only 1 row (row 23).
    let url_viewport_row = 21_u32;
    assert!(
        frozen_scene
            .snapshot
            .host_mouse_row_at_viewport_row(url_viewport_row)
            .is_some()
    );
    assert!(
        endpoint
            .terminal
            .lock()
            .host_mouse_row_at_viewport_row(url_viewport_row)
            .is_none()
    );

    let input = Mutex::new(InputState {
        cell_width: 10,
        cell_height: 20,
        gutter_width: 0,
        tab_count: 0,
        image_hover_pointer: Some((20.0, (url_viewport_row * 20 + 10) as f32)),
        url_hover_modifiers: crate::window_host::UrlHoverModifiers {
            ctrl_no_alt: true,
            shift: false,
        },
        ..Default::default()
    });
    let source = WindowFrameSource {
        id: tab.id,
        route: &tab.route,
        terminal: &tab.terminal,
        worker_failed: false,
        startup_grid: None,
    };
    let snapshots = WindowSnapshots {
        tabs: vec![(tab.id, frozen_snapshot.clone())],
        active: frozen_snapshot,
    };
    let frame = prepare_window_frame(
        source,
        snapshots,
        &output,
        FrameRowPitch::Fit {
            cell_height: 20,
            surface_height: 24 * 20,
        },
        None,
        None,
        &input,
        None,
    );
    assert_eq!(frame.terminal.hovered_link, None);
}
