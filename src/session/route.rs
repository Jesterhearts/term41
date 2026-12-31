use std::borrow::Cow;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use terminal41::TerminalOutputEnd;
use terminal41::selection::CapturedSelection;
#[cfg(test)]
use view41::ViewId;

use super::effects::PendingPermissions;
use crate::output_recording::RecorderControl;

/// Monotonic identity of the presenter instance currently allowed to commit
/// terminal frames onto a [`SessionRoute`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PresenterId(NonZeroU64);

static NEXT_PRESENTER_ID: AtomicU64 = AtomicU64::new(1);

impl PresenterId {
    pub(crate) fn next() -> Self {
        let id = NEXT_PRESENTER_ID.fetch_add(1, Ordering::Relaxed);
        Self(NonZeroU64::new(id).expect("presenter id counter wrapped"))
    }
}

/// The terminal and child watcher outlive changes in render ownership.
pub(crate) struct SessionRoute {
    pub(crate) view: Mutex<SessionView>,
    snapshot_watch: Mutex<SnapshotWatch>,
    presentation: Mutex<PresentationState>,
    pub(crate) exited: AtomicBool,
    pub(crate) output_end: OnceLock<TerminalOutputEnd>,
    pub(crate) retain_on_exit: bool,
    pub(crate) exit_status: Mutex<Option<String>>,
    pub(crate) reported_exit: AtomicBool,
    pub(crate) pending_permissions: Mutex<PendingPermissions>,
    /// Monotonic resize epoch requested by the host. Compared against each
    /// snapshot or input mirror's `host_resize_epoch` so callers cannot act on
    /// stale pre-resize state while a resize command is in flight.
    requested_resize_epoch: AtomicU64,
}

enum SnapshotWatch {
    Foreground(ActiveMetadata),
    Background(TabHeader),
}

impl Default for SnapshotWatch {
    fn default() -> Self {
        Self::Foreground(ActiveMetadata::default())
    }
}

#[derive(Default)]
struct ActiveMetadata {
    title: Option<String>,
    current_directory: Option<Arc<Path>>,
}

impl ActiveMetadata {
    fn from_snapshot(snapshot: &terminal41::TermSnapshot) -> Self {
        Self {
            title: snapshot.current_title.clone(),
            current_directory: snapshot.current_directory.clone(),
        }
    }

    fn matches(
        &self,
        snapshot: &terminal41::TermSnapshot,
    ) -> bool {
        self.title == snapshot.current_title && self.current_directory == snapshot.current_directory
    }
}

#[derive(Default)]
struct PresentationState {
    owner: Option<PresenterId>,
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
        host_wake: Arc<term41::RenderWake>,
        retain_on_exit: bool,
    ) -> Self {
        Self {
            view: Mutex::new(SessionView {
                host_wake,
                gpu_wake: None,
            }),
            snapshot_watch: Mutex::default(),
            presentation: Mutex::default(),
            exited: AtomicBool::default(),
            output_end: OnceLock::new(),
            retain_on_exit,
            exit_status: Mutex::default(),
            reported_exit: AtomicBool::default(),
            pending_permissions: Mutex::default(),
            requested_resize_epoch: AtomicU64::new(0),
        }
    }

    pub(crate) fn presented_scene(&self) -> Option<PresentedTerminalScene> {
        self.presentation.lock().scene.clone()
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
            ..
        } = &mut *presentation;
        update(scene.as_ref(), selection, *completion_popup)
    }

    pub(crate) fn set_presenter_owner(
        &self,
        owner: Option<PresenterId>,
    ) {
        self.presentation.lock().owner = owner;
    }

    #[cfg(all(test, unix))]
    pub(crate) fn presenter_owner(&self) -> Option<PresenterId> {
        self.presentation.lock().owner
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
        // Close the recording queue before the owner can handle child exit.
        recorder.finish_session(end);
        let _ = self.output_end.set(end);
        self.view.lock().host_wake.notify();
    }

    pub(crate) fn set_view(
        &self,
        view: SessionView,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut watch = self.snapshot_watch.lock();
        let mut current = self.view.lock();
        let entering_gpu = current.gpu_wake.is_none() && view.gpu_wake.is_some();
        *current = view;
        if entering_gpu && let SnapshotWatch::Foreground(metadata) = &mut *watch {
            *metadata = ActiveMetadata::from_snapshot(snapshots.lock().read());
        }
    }

    pub(crate) fn set_snapshot_foreground(
        &self,
        foreground: bool,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut watch = self.snapshot_watch.lock();
        match (&*watch, foreground) {
            (SnapshotWatch::Background(_), true) => {
                *watch = SnapshotWatch::Foreground(ActiveMetadata::from_snapshot(
                    snapshots.lock().read(),
                ));
            }
            (SnapshotWatch::Foreground(_), false) => {
                // The presenter will read at least this publication on the
                // frame that switches tabs. Later changes must wake it again.
                *watch =
                    SnapshotWatch::Background(TabHeader::from_snapshot(snapshots.lock().read()));
            }
            _ => {}
        }
    }

    pub(crate) fn begin_resize_epoch(&self) -> u64 {
        self.requested_resize_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub(crate) fn has_pending_resize(
        &self,
        observed_resize_epoch: u64,
    ) -> bool {
        observed_resize_epoch < self.requested_resize_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn notify_published_snapshot(
        &self,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut watch = self.snapshot_watch.lock();
        let view = self.view.lock();
        match (&mut *watch, &view.gpu_wake) {
            (SnapshotWatch::Background(previous), _) => {
                let mut output = snapshots.lock();
                let snapshot = output.read();
                if previous.title == snapshot.current_title
                    && previous.activity == snapshot.activity
                {
                    return;
                }
                *previous = TabHeader::from_snapshot(snapshot);
                notify_snapshot_ready(&view);
            }
            (SnapshotWatch::Foreground(previous), Some(gpu)) => {
                let metadata_changed = {
                    let mut output = snapshots.lock();
                    let snapshot = output.read();
                    if previous.matches(snapshot) {
                        false
                    } else {
                        *previous = ActiveMetadata::from_snapshot(snapshot);
                        true
                    }
                };
                if metadata_changed {
                    view.host_wake.notify();
                }
                gpu.notify_snapshot();
            }
            (SnapshotWatch::Foreground(_), None) => {
                notify_snapshot_ready(&view);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn commit_presentation(
        &self,
        scene: PresentedTerminalScene,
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
        presentation.completion_popup = None;
    }

    pub(crate) fn commit_presentation_if_owner(
        &self,
        owner: PresenterId,
        scene: PresentedTerminalScene,
        completion_popup: Option<(f32, f32, f32, f32)>,
    ) -> bool {
        let mut presentation = self.presentation.lock();
        if presentation.owner != Some(owner) {
            return false;
        }
        if presentation
            .selection
            .as_ref()
            .is_some_and(|selected| !selected.matches_scene(&scene.snapshot))
        {
            presentation.selection.take();
        }
        presentation.scene = Some(scene);
        presentation.completion_popup = completion_popup;
        true
    }

    pub(crate) fn set_completion_popup_if_owner(
        &self,
        owner: PresenterId,
        completion_popup: Option<(f32, f32, f32, f32)>,
    ) -> bool {
        let mut presentation = self.presentation.lock();
        if presentation.owner != Some(owner) {
            return false;
        }
        presentation.completion_popup = completion_popup;
        true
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
    let (tab, _reader) = crate::renderer::test_support::test_tab_pty(ViewId(1), "exec cat");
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
    /// Coalesced wake for the session owner (child exit, output end, active-tab
    /// metadata changes, and software-mode redraws).
    pub(crate) host_wake: Arc<term41::RenderWake>,
    /// Direct thread-unpark wake for an active GPU presenter. When `None`,
    /// snapshot redraws wake `host_wake` instead.
    pub(crate) gpu_wake: Option<Arc<term41::RenderWake>>,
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
    if let Some(gpu) = &view.gpu_wake {
        gpu.notify_snapshot();
    } else {
        view.host_wake.notify_snapshot();
    }
}

#[cfg(test)]
#[test]
fn gpu_mode_foreground_snapshots_only_wake_host_on_metadata_changes() {
    use term41::Redraw;
    use terminal41::publish_terminal_snapshot;
    use terminal41::terminal_snapshot_buffer;

    let mut term = terminal41::test_support::TestTerm::new_80x24();
    let (mut publisher, output) = terminal_snapshot_buffer(&mut term.inner);
    let output = Mutex::new(output);
    let host_wake = Arc::new(term41::RenderWake::default());
    let gpu_wake = Arc::new(term41::RenderWake::default());
    let route = SessionRoute::new(host_wake.clone(), false);
    route.view.lock().gpu_wake = Some(gpu_wake.clone());

    let mut publish = |bytes: &[u8]| {
        term.process(bytes);
        publish_terminal_snapshot(&mut term.inner, &mut publisher);
        route.notify_published_snapshot(&output);
        (host_wake.take_request(), gpu_wake.take_request())
    };

    // Plain output wakes only the GPU presenter.
    assert_eq!(publish(b"hello world"), (Redraw::None, Redraw::Snapshot));

    // Title change wakes both host (for title/scripts) and GPU presenter.
    assert_eq!(
        publish(b"\x1b]2;Build\x07"),
        (Redraw::Immediate, Redraw::Snapshot)
    );
    assert_eq!(
        publish(b"\x1b]2;Build\x07more text"),
        (Redraw::None, Redraw::Snapshot)
    );

    // Working directory change inside DECSET 2026 still wakes the host
    // immediately.
    assert_eq!(
        publish(b"\x1b[?2026h\x1b]7;file://localhost/tmp\x07hidden"),
        (Redraw::Immediate, Redraw::Snapshot)
    );
    assert_eq!(publish(b"still hidden"), (Redraw::None, Redraw::Snapshot));

    // Background tab suppresses plain output and wakes only GPU on header
    // changes.
    route.set_snapshot_foreground(false, &output);
    assert_eq!(publish(b"background"), (Redraw::None, Redraw::None));
    assert_eq!(
        publish(b"\x1b]2;Done\x07"),
        (Redraw::None, Redraw::Snapshot)
    );
    assert_eq!(publish(b"more bg"), (Redraw::None, Redraw::None));

    // Switching back to software mode routes snapshot wakes to host_wake.
    route.view.lock().gpu_wake = None;
    route.set_snapshot_foreground(true, &output);
    assert_eq!(publish(b"software"), (Redraw::Snapshot, Redraw::None));
}
