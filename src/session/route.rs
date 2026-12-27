use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

use parking_lot::Mutex;
use terminal41::TerminalOutputEnd;
use terminal41::selection::CapturedSelection;
#[cfg(test)]
use view41::ViewId;

use super::effects::PendingPermissions;
use crate::app_events::WindowProxy;
use crate::output_recording::RecorderControl;
use crate::window_host::SoftwareRendererUpdate;
use crate::window_host::WindowMessage;

/// The terminal and child watcher outlive changes in render ownership.
pub(crate) struct SessionRoute {
    pub(crate) view: Mutex<SessionView>,
    pub(crate) background_header: Mutex<Option<TabHeader>>,
    presentation: Mutex<PresentationState>,
    pub(crate) exited: AtomicBool,
    pub(crate) output_end: OnceLock<TerminalOutputEnd>,
    pub(crate) retain_on_exit: bool,
    pub(crate) exit_status: Mutex<Option<String>>,
    pub(crate) reported_exit: AtomicBool,
    pub(crate) pending_permissions: Mutex<PendingPermissions>,
}

#[derive(Default)]
struct PresentationState {
    // The last complete scene survives surface replacement and tab moves.
    scene: Option<PresentedTerminalScene>,
    selection: Option<Arc<CapturedSelection>>,
    /// Window-space rect of the completion candidate popup painted with
    /// `scene`.
    completion_popup: Option<(f32, f32, f32, f32)>,
}

#[derive(Clone)]
pub(crate) struct PresentedTerminalScene {
    pub(crate) snapshot: Arc<terminal41::TermSnapshot>,
    pub(crate) images: Arc<[terminal41::VisibleImage]>,
    pub(crate) blink_sampled_at: std::time::Instant,
}

impl PresentedTerminalScene {
    pub(crate) fn is_synchronized(&self) -> bool {
        self.snapshot.synchronized_scene.is_some()
    }
}

impl SessionRoute {
    pub(crate) fn new(
        renderer: Arc<term41::RenderWake>,
        retain_on_exit: bool,
    ) -> Self {
        Self {
            view: Mutex::new(SessionView {
                renderer,
                startup_redraw: None,
            }),
            background_header: Mutex::default(),
            presentation: Mutex::default(),
            exited: AtomicBool::default(),
            output_end: OnceLock::new(),
            retain_on_exit,
            exit_status: Mutex::default(),
            reported_exit: AtomicBool::default(),
            pending_permissions: Mutex::default(),
        }
    }

    pub(crate) fn presented_scene(&self) -> Option<PresentedTerminalScene> {
        self.presentation.lock().scene.clone()
    }

    pub(crate) fn set_startup_redraw(
        &self,
        proxy: Option<WindowProxy>,
    ) {
        self.view.lock().startup_redraw = proxy;
    }

    pub(crate) fn captured_selection(&self) -> Option<Arc<CapturedSelection>> {
        self.presentation.lock().selection.clone()
    }

    pub(crate) fn take_captured_selection(&self) -> Option<Arc<CapturedSelection>> {
        self.presentation.lock().selection.take()
    }

    pub(crate) fn presentation_snapshot(
        &self
    ) -> (
        Option<PresentedTerminalScene>,
        Option<Arc<CapturedSelection>>,
    ) {
        self.with_presentation(|scene, selection| (scene.cloned(), selection.clone()))
    }

    pub(crate) fn with_presentation<T>(
        &self,
        update: impl FnOnce(Option<&PresentedTerminalScene>, &mut Option<Arc<CapturedSelection>>) -> T,
    ) -> T {
        let mut presentation = self.presentation.lock();
        let PresentationState {
            scene, selection, ..
        } = &mut *presentation;
        update(scene.as_ref(), selection)
    }

    pub(crate) fn with_presentation_and_popup<T>(
        &self,
        update: impl FnOnce(
            Option<&PresentedTerminalScene>,
            &mut Option<Arc<CapturedSelection>>,
            Option<(f32, f32, f32, f32)>,
        ) -> T,
    ) -> T {
        let mut presentation = self.presentation.lock();
        let PresentationState {
            scene,
            selection,
            completion_popup,
        } = &mut *presentation;
        update(scene.as_ref(), selection, *completion_popup)
    }

    #[cfg(test)]
    pub(crate) fn take_presented_scene(&self) -> Option<PresentedTerminalScene> {
        self.presentation.lock().scene.take()
    }

    pub(crate) fn finish_output(
        &self,
        recorder: &RecorderControl,
        end: TerminalOutputEnd,
    ) {
        // Close the recording queue before the renderer can handle child exit.
        recorder.finish_session(end);
        let _ = self.output_end.set(end);
        self.view.lock().renderer.notify();
    }

    pub(crate) fn set_snapshot_foreground(
        &self,
        foreground: bool,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut header = self.background_header.lock();
        if foreground {
            *header = None;
        } else if header.is_none() {
            // The renderer will read at least this publication on the frame
            // that switches tabs. Later changes must wake it again.
            *header = Some(TabHeader::from_snapshot(snapshots.lock().read()));
        }
    }

    pub(crate) fn notify_published_snapshot(
        &self,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut header = self.background_header.lock();
        let view = self.view.lock();
        if view.startup_redraw.is_none()
            && let Some(previous) = header.as_mut()
        {
            let mut output = snapshots.lock();
            let snapshot = output.read();
            if previous.title == snapshot.current_title && previous.activity == snapshot.activity {
                return;
            }
            *previous = TabHeader::from_snapshot(snapshot);
        }
        notify_snapshot_ready(&view);
    }

    #[cfg(test)]
    pub(crate) fn commit_presentation(
        &self,
        scene: PresentedTerminalScene,
    ) {
        self.commit_presentation_with_completion_popup(scene, None);
    }

    pub(crate) fn commit_presentation_with_completion_popup(
        &self,
        scene: PresentedTerminalScene,
        completion_popup: Option<(f32, f32, f32, f32)>,
    ) {
        let mut presentation = self.presentation.lock();
        if presentation
            .selection
            .as_ref()
            .is_some_and(|selected| !selected.matches_scene(&scene.snapshot))
        {
            presentation.selection.take();
        }
        presentation.scene = Some(scene);
        presentation.completion_popup = completion_popup;
    }

    pub(crate) fn set_completion_popup(
        &self,
        completion_popup: Option<(f32, f32, f32, f32)>,
    ) {
        self.presentation.lock().completion_popup = completion_popup;
    }
}

#[cfg(test)]
pub(crate) fn captured_selection_for_scene(
    route: &SessionRoute,
    scene: &PresentedTerminalScene,
) -> Option<Arc<terminal41::selection::CapturedSelection>> {
    route
        .captured_selection()
        .filter(|selection| selection.matches_scene(&scene.snapshot))
}

pub(crate) fn scene_for_synchronized_update(
    incoming: &terminal41::TermSnapshot,
    presented: Option<PresentedTerminalScene>,
) -> (Option<PresentedTerminalScene>, bool) {
    let Some(committed) = &incoming.synchronized_scene else {
        return (presented, false);
    };
    if presented.as_ref().is_some_and(|scene| {
        scene
            .snapshot
            .synchronized_scene
            .as_ref()
            .is_some_and(|source| Arc::ptr_eq(source, committed))
    }) {
        return (presented, false);
    }
    let mut snapshot = committed.snapshot.as_ref().clone();
    // Image-only changes do not have to advance a row generation. Track
    // the scene that was presented so a new capture still gets painted.
    snapshot.synchronized_scene = Some(committed.clone());
    renderer41::frame_state::apply_sticky_prompt(
        &mut snapshot,
        committed.snapshot.visuals.sticky_prompt.clone(),
    );
    (
        Some(PresentedTerminalScene {
            snapshot: Arc::new(snapshot),
            images: committed.images.clone(),
            blink_sampled_at: committed.sampled_at,
        }),
        true,
    )
}

pub(crate) fn snapshot_for_tab_preview<'a>(
    incoming: &'a terminal41::TermSnapshot,
    route: &SessionRoute,
) -> Cow<'a, terminal41::TermSnapshot> {
    if !incoming.synchronized_update_active {
        return Cow::Borrowed(incoming);
    }
    let (scene, _) = scene_for_synchronized_update(incoming, route.presented_scene());
    let snapshot = match scene {
        Some(scene) => {
            renderer41::frame_state::suspended_terminal_snapshot(&scene.snapshot, incoming)
        }
        None => renderer41::frame_state::initial_synchronized_snapshot(incoming),
    };
    Cow::Owned(snapshot)
}

#[cfg(all(test, unix))]
#[test]
fn tab_preview_uses_the_latest_synchronized_capture_before_presentation() {
    let (tab, _, _reader) = crate::renderer::test_support::test_tab_pty(ViewId(1), "exec cat");
    let mut terminal = terminal41::test_support::TestTerm::new_80x24();
    let snapshot = |terminal: &mut terminal41::Terminal| {
        let (_, mut output) = terminal41::terminal_snapshot_buffer(terminal);
        output.read().clone()
    };

    terminal.process(b"old\x1b[?2026h");
    let first = snapshot(&mut terminal.inner);
    let (presented, _) = scene_for_synchronized_update(&first, None);
    tab.route.commit_presentation(presented.unwrap());

    terminal.process(b"\x1b[?2026l\rnew\x1b[?2026h\rhidden");
    let incoming = snapshot(&mut terminal.inner);
    let preview = snapshot_for_tab_preview(&incoming, &tab.route);
    assert_eq!(preview.rows[0].cells.concat().trim_end(), "new");
    let presented = tab.route.presented_scene();
    let presented = presented.as_ref().unwrap();
    assert_eq!(presented.snapshot.rows[0].cells.concat().trim_end(), "old");
}

#[test]
fn a_different_synchronized_capture_is_presented_even_if_rows_are_unchanged() {
    let mut terminal = terminal41::test_support::TestTerm::new_80x24();
    terminal.process(b"\x1b[?2026h");
    let (_, first) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
    let (presented, changed) = scene_for_synchronized_update(first.output_buffer(), None);
    assert!(changed);
    let (presented, changed) = scene_for_synchronized_update(first.output_buffer(), presented);
    assert!(!changed);

    terminal.process(b"\x1b[?2026l\x1b[?2026h");
    let (_, next) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
    let next = next.output_buffer();
    let mut presented = presented.unwrap();
    // Toggling mode 2026 also invalidates the row cache. Equalize the
    // generations to check that capture identity alone triggers the repaint.
    Arc::make_mut(&mut presented.snapshot).generation = next
        .synchronized_scene
        .as_ref()
        .unwrap()
        .snapshot
        .generation;
    let (_, changed) = scene_for_synchronized_update(next, Some(presented));
    assert!(changed);
}

pub(crate) struct SessionView {
    pub(crate) renderer: Arc<term41::RenderWake>,
    pub(crate) startup_redraw: Option<WindowProxy>,
}

pub(crate) struct TabHeader {
    title: Option<String>,
    activity: Option<terminal41::TabActivity>,
}

impl TabHeader {
    fn from_snapshot(snapshot: &terminal41::TermSnapshot) -> Self {
        Self {
            title: snapshot.current_title.clone(),
            activity: snapshot.activity.clone(),
        }
    }
}

pub(crate) fn notify_snapshot_ready(view: &SessionView) {
    if let Some(proxy) = &view.startup_redraw {
        proxy.send_event(WindowMessage::Software(
            SoftwareRendererUpdate::RequestRedraw,
        ));
    }
    view.renderer.notify_snapshot();
}
