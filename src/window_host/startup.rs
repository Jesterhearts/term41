use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use winit::window::Window;

use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::WindowHost;
use super::command_editor_view_for_input_tab;
use crate::renderer;
use crate::renderer::TabContextMenu;
use crate::renderer::grid::fit_startup_tab;
use crate::unpark_thread_if_started;

pub(crate) const MAX_PRESENT_FAILURES: u8 = 3;

fn startup_tab_labels(
    input: &InputRuntime,
    render: &RenderRuntime,
    script: Option<&renderer::script_status::SoftwareScriptOutput>,
    displayed_tab: TabId,
) -> Vec<(
    TabId,
    String,
    bool,
    Option<terminal41::TabActivity>,
    Option<f32>,
)> {
    let (tab_order, tab_drag) = {
        let state = render.input_state.lock();
        (state.tab_order.clone(), state.tab_drag)
    };
    tab_order
        .iter()
        .filter_map(|tab_id| {
            let tab = input.endpoints.get(tab_id)?;
            let mut output = tab.snapshot_output.lock();
            let snapshot = output.read();
            let title = script
                .filter(|output| output.tab_id == *tab_id)
                .and_then(|output| output.title.clone())
                .or_else(|| snapshot.current_title.clone())
                .unwrap_or_else(|| "Shell".to_owned());
            Some((
                *tab_id,
                title,
                *tab_id == displayed_tab,
                snapshot.activity.clone(),
                tab_drag.and_then(|drag| drag.left_for(*tab_id)),
            ))
        })
        .collect()
}

pub(crate) fn startup_interaction_snapshot(
    render: &RenderRuntime
) -> (
    Option<renderer::TabBarHover>,
    Option<TabContextMenu>,
    Option<renderer::GutterPopup>,
) {
    let state = render.input_state.lock();
    (
        state.tab_bar_hover(),
        state.tab_context_menu.clone(),
        state.gutter_popup.clone(),
    )
}

fn startup_displayed_tab(
    input: &InputRuntime,
    render: &RenderRuntime,
) -> Option<TabId> {
    if let Some(id) = input
        .active_tab
        .filter(|id| input.endpoints.contains_key(id))
    {
        return Some(id);
    }
    let state = render.input_state.lock();
    let retained = || {
        state
            .tab_order
            .iter()
            .copied()
            .filter(|id| input.endpoints.contains_key(id))
    };
    state
        .last_presented_tab
        .filter(|id| state.tab_order.contains(id) && input.endpoints.contains_key(id))
        .or_else(|| retained().find(|id| input.closing_tabs.contains(id)))
        .or_else(|| retained().next())
}

pub(crate) fn present_startup_frame(
    host: &mut WindowHost,
    window: &Arc<Window>,
) -> bool {
    let Some(tab_id) = startup_displayed_tab(&host.input, &host.render) else {
        return false;
    };
    if !host.startup.launch_presented && host.startup.present_failures >= MAX_PRESENT_FAILURES {
        return false;
    }
    if host.startup.present_failures != 0
        && host
            .startup
            .next_redraw
            .is_some_and(|retry| Instant::now() < retry)
    {
        return false;
    }
    let Some(presenter) = host.startup.presenter.as_mut() else {
        return false;
    };
    let size = window.inner_size();
    if size.width == 0 || size.height == 0 {
        return false;
    }
    if presenter.sync_loaded_fonts() && host.startup.release_tx.is_none() {
        unpark_thread_if_started(&host.render.thread_handle);
    }
    let Some(tab) = host.input.endpoints.get(&tab_id) else {
        return false;
    };

    let script = host
        .startup
        .script_output
        .as_ref()
        .filter(|output| output.tab_id == tab_id);
    let tab_labels = startup_tab_labels(&host.input, &host.render, script, tab_id);
    let slot = host.render.input_state.lock().tab_drop_slot;
    let tabs = super::tab_bar_entries(
        tab_labels
            .iter()
            .map(|(id, label, active, activity, drag_left)| {
                (
                    *id,
                    renderer::TabInfo {
                        label,
                        active: *active,
                        activity: activity.as_ref(),
                        drag_left: *drag_left,
                    },
                )
            }),
        slot,
    );
    let startup_grid = host
        .startup
        .tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .map(|tab| fit_startup_tab(tab, presenter, size));
    let snapshot = tab.snapshot_output.lock().read().clone();
    let frozen = snapshot.synchronized_update_active;
    if !frozen
        && startup_grid.is_some_and(|grid| grid != (snapshot.viewport_cols, snapshot.total_rows))
    {
        // The PTY thread requests a redraw when it publishes the resized grid.
        return false;
    }
    let image_sampled_at = Instant::now();
    let mut committed_during_sync = false;
    let mut captured_selection = None;
    let (mut snap, visible_images, blink_sampled_at) = if frozen {
        let (scene, is_new) = crate::session::scene_for_synchronized_update(
            &snapshot,
            tab.route.presented.lock().clone(),
        );
        committed_during_sync = is_new;
        match scene {
            Some(scene) => {
                let snap = renderer41::frame_state::suspended_terminal_snapshot(
                    &scene.snapshot,
                    &snapshot,
                );
                captured_selection =
                    crate::session::captured_selection_for_scene(&tab.route, &scene);
                (snap, scene.images.to_vec(), scene.blink_sampled_at)
            }
            None => (
                renderer41::frame_state::initial_synchronized_snapshot(&snapshot),
                Vec::new(),
                image_sampled_at,
            ),
        }
    } else {
        let mut snap = (*snapshot).clone();
        let terminal = tab.terminal.lock();
        if !terminal.matches_render_snapshot(&snap) {
            return false;
        }
        let sticky_prompt = renderer::sticky_prompt::row_snapshot(&terminal, &snap);
        let row_pitch = renderer41::layout::FrameLayout::snapshot_row_pitch(
            presenter.font_system().cell_height,
            !tabs.is_empty(),
            size.height,
            &snap,
        );
        let images = terminal41::view::visible_image_sources_at_pitch(
            terminal.active(),
            terminal.viewport(),
            terminal.cell_height(),
            terminal.cell_width(),
            row_pitch,
            terminal.kitty_images(),
            terminal.palette(),
            image_sampled_at,
        )
        .collect::<Vec<_>>();
        renderer41::frame_state::apply_sticky_prompt(&mut snap, sticky_prompt);
        (snap, images, image_sampled_at)
    };
    if committed_during_sync {
        // Paint this completed frame once before freezing the software cache.
        snap.synchronized_update_active = false;
    }
    let (hovered_button, tab_context_menu, gutter_popup) =
        startup_interaction_snapshot(&host.render);
    if let Some(script) = script {
        renderer::script_status::apply_script_status_line(
            &mut snap,
            script.status.as_ref(),
            script.generation,
        );
    }
    let (command_editor, overlays) = {
        let input_state = host.render.input_state.lock();
        (
            host.input
                .active_tab
                .filter(|active| *active == tab_id)
                .and_then(|active| command_editor_view_for_input_tab(&input_state, active))
                .cloned(),
            input_state.overlays(),
        )
    };
    let maximized = window.is_maximized();

    let committed =
        (!frozen || committed_during_sync).then(|| crate::session::PresentedTerminalScene {
            snapshot: Arc::new(snap.clone()),
            images: visible_images.clone().into(),
            blink_sampled_at,
        });
    if !frozen {
        captured_selection = committed
            .as_ref()
            .and_then(|scene| crate::session::captured_selection_for_scene(&tab.route, scene));
    }
    let delay = presenter.present(
        window,
        tab_id,
        snap,
        None,
        visible_images,
        blink_sampled_at,
        &tabs,
        host.metrics.new_tab_text.clone(),
        hovered_button,
        tab_context_menu.as_ref(),
        gutter_popup.as_ref(),
        command_editor.as_ref(),
        &overlays,
        maximized,
        captured_selection,
    );
    let success = delay.is_ok();
    if success {
        if let Some(committed) = committed {
            tab.route.commit_presentation(committed);
        }
        host.render.input_state.lock().last_presented_tab = Some(tab_id);
        if !host.startup.launch_presented {
            host.startup.launch_presented = true;
            host.render
                .event_proxy
                .send_event(super::WindowMessage::LaunchPresented);
        }
    }
    host.startup.next_redraw = match delay {
        Ok(deadline) => {
            host.startup.present_failures = 0;
            deadline
        }
        Err(_) => {
            host.startup.present_failures = host.startup.present_failures.saturating_add(1);
            let failures = host.startup.present_failures;
            let retry = present_retry_delay(failures, host.startup.launch_presented);
            if retry.is_none() {
                tracing::warn!("Stopped retrying the software surface after repeated failures");
            } else if failures >= 2
                && let Err(error) = presenter.recreate_surface(window.clone())
                && failures <= MAX_PRESENT_FAILURES
            {
                tracing::warn!("Could not recreate the software surface: {error}");
            }
            retry.map(|delay| Instant::now() + delay)
        }
    };
    success
}

fn present_retry_delay(
    failures: u8,
    launch_presented: bool,
) -> Option<Duration> {
    match failures {
        1 => Some(Duration::from_millis(50)),
        2 => Some(Duration::from_millis(150)),
        _ if launch_presented => Some(Duration::from_secs(1)),
        _ => None,
    }
}

#[test]
fn established_surfaces_keep_retrying_after_the_startup_failure_limit() {
    assert_eq!(
        present_retry_delay(1, false),
        Some(Duration::from_millis(50))
    );
    assert_eq!(present_retry_delay(MAX_PRESENT_FAILURES, false), None);
    for failures in [MAX_PRESENT_FAILURES, u8::MAX] {
        assert_eq!(
            present_retry_delay(failures, true),
            Some(Duration::from_secs(1))
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn recording_close_can_draw_while_new_tab_input_is_pending() {
    use winit::event::Ime;
    use winit::event::WindowEvent;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::renderer::RenderEvent;
    use crate::window_host::RecordingPopupState;
    use crate::window_host::RecordingStart;
    use crate::window_host::WindowMessage;
    use crate::window_host::active_input_target;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty;

    let (mut host, _) = headless_host();
    let (render_tx, render_rx) = std::sync::mpsc::channel();
    host.render.event_tx = render_tx;
    let earlier = TabId(1);
    let recording = TabId(2);
    let terminal = || terminal41::test_support::TestTerm::new_80x24().inner;
    let (earlier_endpoint, _earlier_pty, _earlier_reader) =
        test_pty(earlier, terminal(), "exec cat");
    let (mut endpoint, _pty, _reader) = test_pty(recording, terminal(), "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    host.input.endpoints.insert(earlier, earlier_endpoint);
    host.input.endpoints.insert(recording, endpoint);
    let displayed_tab = |host: &WindowHost| startup_displayed_tab(&host.input, &host.render);
    {
        let mut state = host.render.input_state.lock();
        state.tab_count = 2;
        state.tab_order = vec![earlier, recording];
        state.last_presented_tab = Some(earlier);
        state.cell_width = 8;
        state.cell_height = 16;
    }
    super::activate_input_tab(&mut host, Some(recording));
    assert_eq!(displayed_tab(&host), Some(recording));
    host.render.input_state.lock().last_presented_tab = Some(recording);
    super::events::queue_input_tab(&mut host, Default::default());
    assert!(matches!(
        render_rx.try_recv(),
        Ok(RenderEvent::SpawnNewTab(..))
    ));
    assert!(host.input.closing_tabs.is_empty());
    assert_eq!(displayed_tab(&host), Some(recording));
    assert!(active_input_target(&mut host.input).is_none());
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    assert!(
        host.input
            .new_tab_input
            .as_ref()
            .unwrap()
            .has_queued_events()
    );

    host.handle_message(WindowMessage::FinalizeRecordingsBeforeClose {
        tabs: vec![earlier, recording],
    })
    .unwrap();
    assert_eq!(displayed_tab(&host), Some(recording));
    assert!(
        host.render
            .input_state
            .lock()
            .overlays()
            .recording_popup
            .is_some()
    );
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Enter),
    ));
    assert!(matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::PendingClose { .. })
    ));
    assert!(render_rx.try_recv().is_err());
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape),
    ));
    assert!(matches!(
        render_rx.try_recv(),
        Ok(RenderEvent::CancelWindowClose)
    ));
    assert!(active_input_target(&mut host.input).is_none());

    host.render.input_state.lock().tab_order = vec![earlier];
    assert_eq!(displayed_tab(&host), Some(earlier));
    host.render.input_state.lock().tab_order = vec![earlier, recording];
    host.handle_message(WindowMessage::RemoveInputEndpoint(recording))
        .unwrap();
    assert_eq!(displayed_tab(&host), Some(earlier));
    assert!(active_input_target(&mut host.input).is_none());
    let focus_request = host.input.pending_tab_focus.unwrap();
    host.handle_message(WindowMessage::SetActiveInputTab {
        tab_id: Some(earlier),
        focus_request: Some(focus_request),
    })
    .unwrap();
    assert_eq!(host.input.active_tab, Some(earlier));
    assert_eq!(displayed_tab(&host), Some(earlier));
    host.handle_message(WindowMessage::RemoveInputEndpoint(earlier))
        .unwrap();
    assert_eq!(displayed_tab(&host), None);
}

pub(crate) fn request_due_startup_redraw(
    startup: &mut StartupState,
    window: Option<&Arc<Window>>,
) {
    if startup.presenter.is_none() {
        return;
    }
    let Some(when) = startup.next_redraw else {
        return;
    };
    if Instant::now() < when {
        return;
    }
    startup.next_redraw = None;
    if let Some(window) = window {
        window.request_redraw();
    }
}
