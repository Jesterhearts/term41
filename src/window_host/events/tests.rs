use std::time::Duration;

use config41::keybindings::Action;
use winit::dpi::PhysicalSize;
use winit::event::Ime;

use super::*;

#[cfg(unix)]
#[test]
fn removing_a_tab_discards_its_gutter_popup_composition_recording_and_keys() {
    use terminal41::selection::SelectionMode;
    use terminal41::selection::start_document_selection;
    use terminal41::test_support::TestTerm;
    use winit::keyboard::KeyCode;
    use winit::keyboard::PhysicalKey;

    use crate::window_host::LocalKeyOwner;
    use crate::window_host::recording::RecordingModalState;
    use crate::window_host::test_support::HostFixture;

    let mut term = TestTerm::new_80x24();
    term.process(b"echo draft");
    let selection = start_document_selection(term.active(), 0, 0, SelectionMode::Line).unwrap();
    term.set_selection(Some(selection));
    let mut fx = HostFixture::cat(term.inner);
    let tab = fx.tab;
    let other = ViewId(2);
    fx.ime_preedit("unfinished", None);
    crate::window_host::recording::show_recording_start_popup(
        &mut fx.host,
        tab,
        "recording".into(),
    );
    fx.host.render.input_state.lock().gutter_popup = Some(
        renderer41::GutterPopup {
            view_id: tab,
            text: Default::default(),
            anchor_x: 0.0,
            anchor_y: 50.0,
            duration_text: None,
            hovered_item: None,
        }
        .into(),
    );
    let [terminal, editor, find, shortcut, other_key, window_key] = [
        KeyCode::KeyA,
        KeyCode::KeyB,
        KeyCode::KeyC,
        KeyCode::KeyD,
        KeyCode::KeyE,
        KeyCode::KeyF,
    ]
    .map(PhysicalKey::Code);
    let window_shortcut = LocalKeyOwner::Shortcut {
        action: Action::NextTab,
        tab: None,
    };
    fx.host.keyboard.local_keys.extend([
        (terminal, LocalKeyOwner::Terminal(tab)),
        (editor, LocalKeyOwner::Editor(tab)),
        (find, LocalKeyOwner::Find(tab)),
        (
            shortcut,
            LocalKeyOwner::Shortcut {
                action: Action::Copy,
                tab: Some(tab),
            },
        ),
        (other_key, LocalKeyOwner::Terminal(other)),
        (window_key, window_shortcut),
    ]);

    assert!(
        matches!(fx.host.keyboard.ime_owner, Some(ImeOwner::Tab { tab: owner, .. }) if owner == tab)
    );
    assert!(matches!(
        fx.host.modals.recording,
        RecordingModalState::PendingStart { .. }
    ));
    assert!(fx.host.render.input_state.lock().preedit.is_some());

    fx.host.take_input_endpoint(ViewId(3), None);
    assert!(fx.host.render.input_state.lock().gutter_popup.is_some());
    assert!(fx.host.render.input_state.lock().preedit.is_some());
    assert!(fx.host.render.input_state.lock().modals.recording.is_some());
    assert!(fx.terminal().lock().has_selection());

    let endpoint = fx.host.take_input_endpoint(tab, None).unwrap();

    assert!(!endpoint.terminal.lock().has_selection());
    assert_eq!(fx.host.keyboard.ime_owner, Some(ImeOwner::Canceled));
    let state = fx.host.render.input_state.lock();
    assert!(state.gutter_popup.is_none());
    assert!(state.preedit.is_none());
    assert!(state.modals.recording.is_none());
    assert_eq!(
        fx.host.keyboard.local_keys,
        [
            (other_key, LocalKeyOwner::Terminal(other)),
            (window_key, window_shortcut)
        ]
        .into()
    );
}

#[cfg(test)]
#[test]
fn cursor_exit_clears_overlay_hover_without_closing_overlays() {
    use renderer41::GutterPopup;
    use renderer41::PermissionChoice;
    use renderer41::PermissionModal;
    use renderer41::TabContextMenu;
    use winit::event::DeviceId;

    let (mut host, _) = crate::window_host::headless_host();
    let tab_id = crate::window_host::TabId(10);
    let view_id = ViewId(1);
    {
        let mut state = host.render.input_state.lock();
        let mut permission = PermissionModal::new("Clipboard access".into());
        permission.hovered = Some(PermissionChoice::Deny);
        state.modals.permission = Some(permission);
        state.tab_context_menu = Some(TabContextMenu {
            tab_id,
            x: 0.0,
            hovered_item: Some(0),
        });
        state.gutter_popup = Some(
            GutterPopup {
                view_id,
                text: Default::default(),
                anchor_x: 0.0,
                anchor_y: 50.0,
                duration_text: None,
                hovered_item: Some(0),
            }
            .into(),
        );
    }

    host.handle_window_event(
        WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        },
        false,
    );

    let state = host.render.input_state.lock();
    assert_eq!(state.modals.permission.as_ref().unwrap().hovered, None);
    assert_eq!(state.tab_context_menu.as_ref().unwrap().hovered_item, None);
    assert_eq!(state.gutter_popup.as_ref().unwrap().hovered_item, None);
}

#[cfg(test)]
#[test]
fn an_explicit_resize_cancels_font_fitting_before_the_resize_event() {
    let (mut host, _) = crate::window_host::headless_host();
    let initial = PhysicalSize::new(800, 600);
    host.metrics.initial_size = Some(initial.into());

    host.handle_window_event(WindowEvent::Resized(initial), false);
    assert_eq!(host.metrics.initial_size, Some(initial.into()));

    host.request_inner_size(PhysicalSize::new(1024, 768));
    assert_eq!(host.metrics.window_size, initial.into());
    assert_eq!(host.metrics.initial_size, None);
}

#[cfg(test)]
#[test]
fn failed_tab_launch_restores_focus_and_reports_error() {
    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    open_input_tab(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("dropped".into())), false);
    let focus_request = host.input.pending_tab_focus.unwrap();
    host.report_tab_launch_failure(
        focus_request,
        crate::session::LaunchFailure::NotStarted("test launch error".into()),
    );
    assert!(host.input.pending_tab_focus.is_none());
    assert_eq!(
        host.render.input_state.lock().toast.as_ref().unwrap().text,
        "Could not open tab: test launch error",
    );
}

#[cfg(test)]
#[test]
fn multiple_tab_launches_keep_pending_focus_until_latest_settles() {
    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    queue_input_tab(
        &mut host,
        crate::session::SessionLaunch {
            umask: Some(0o027),
            ..Default::default()
        },
        crate::window_host::NewTabPlacement::End,
    );
    let (first, first_focus, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected the initial launch");
    assert_eq!(first.umask, Some(0o027));

    queue_input_tab(
        &mut host,
        crate::session::SessionLaunch {
            umask: Some(0o077),
            ..Default::default()
        },
        crate::window_host::NewTabPlacement::End,
    );
    let (second, second_focus, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected the second launch");
    assert_eq!(second.umask, Some(0o077));
    assert_ne!(first_focus, second_focus);
    assert_eq!(host.input.pending_tab_focus, Some(second_focus));

    // Failing the older launch must not clear focus for the newer launch.
    host.report_tab_launch_failure(
        first_focus,
        crate::session::LaunchFailure::NotStarted("first failed".into()),
    );
    assert_eq!(host.input.pending_tab_focus, Some(second_focus));

    host.report_tab_launch_failure(
        second_focus,
        crate::session::LaunchFailure::NotStarted("second failed".into()),
    );
    assert!(host.input.pending_tab_focus.is_none());
}

#[cfg(test)]
#[test]
fn new_tab_shortcut_queues_follow_up_tab_while_launch_is_pending() {
    use winit::keyboard::KeyCode;
    use winit::keyboard::ModifiersState;

    use crate::window_host::test_support::press_test_key;

    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    host.session.config.keybindings = config41::keybindings::Keybindings::defaults();

    open_input_tab(&mut host);
    let (_, first_focus, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected initial tab launch");

    // Plain typing while the first tab is launching is dropped.
    press_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
    assert!(host.session.tab_launches.take_queued_launch().is_none());

    // Pressing the NewTab shortcut queues a follow-up launch directly, while
    // held repeats do not.
    host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
    press_test_key(&mut host, Key::Character("T".into()), KeyCode::KeyT, false);
    let (_, second_focus, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected follow-up tab launch from NewTab shortcut");
    assert_ne!(second_focus, first_focus);
    assert_eq!(host.input.pending_tab_focus, Some(second_focus));

    press_test_key(&mut host, Key::Character("T".into()), KeyCode::KeyT, true);
    assert!(host.session.tab_launches.take_queued_launch().is_none());

    // An open modal still owns the shortcut instead of queuing another tab.
    crate::window_host::command_palette::open_command_palette(&mut host);
    press_test_key(&mut host, Key::Character("T".into()), KeyCode::KeyT, false);
    assert!(host.session.tab_launches.take_queued_launch().is_none());
}

#[cfg(test)]
#[test]
fn focus_loss_clears_window_and_physical_modifiers() {
    use winit::keyboard::ModifiersState;

    let (mut host, _) = crate::window_host::headless_host();
    host.handle_window_event(WindowEvent::Focused(true), false);
    host.handle_window_event(
        WindowEvent::ModifiersChanged((ModifiersState::CONTROL | ModifiersState::ALT).into()),
        false,
    );
    host.keyboard.physical_modifiers.shift_left = true;

    host.handle_window_event(WindowEvent::Focused(false), false);
    host.handle_window_event(WindowEvent::Focused(true), false);

    assert!(host.keyboard.modifiers.is_empty());
    assert!(host.keyboard.effective_modifiers().is_empty());
}

#[cfg(all(test, unix))]
mod ime_tests {
    use clip41::ClipboardKind;
    use terminal41::test_support::TestTerm;
    use terminal41::view;
    use winit::keyboard::KeyCode;
    use winit::keyboard::NamedKey;

    use super::*;
    use crate::window_host::TabLaunchTarget;
    use crate::window_host::command_palette::close_command_palette;
    use crate::window_host::command_palette::open_command_palette;
    use crate::window_host::headless_host;
    use crate::window_host::history_deletion_view;
    use crate::window_host::test_support::HostFixture;
    use crate::window_host::test_support::capture_pty_input;
    use crate::window_host::test_support::press_test_key;
    use crate::window_host::test_support::ready_echo_pty;

    fn install_ready_tab(
        host: &mut WindowHost,
        pane: crate::window_host::PaneSession,
        focus_request: u64,
        target: TabLaunchTarget,
    ) {
        host.install_new_tab(
            crate::session::Session {
                pane,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            target,
        );
    }

    #[test]
    fn close_confirmation_and_tab_menu_remain_usable_during_tab_launch() {
        use crate::renderer::test_support::test_tab_pty;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let (t1, _r1) = test_tab_pty(ViewId(1), "exec cat");
        let (t2, _r2) = test_tab_pty(ViewId(2), "exec cat");
        host.install_test_tabs(vec![t1, t2]);
        host.set_test_cell_metrics(8, 16, 0);
        open_input_tab(&mut host);
        assert!(host.input.pending_tab_focus.is_some());

        // Tab context menu accepts Escape while the new tab is launching.
        host.render.input_state.lock().tab_context_menu = Some(renderer41::TabContextMenu {
            tab_id: crate::window_host::TabId(1),
            x: 0.0,
            hovered_item: None,
        });
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Escape),
            KeyCode::Escape,
            false,
        );
        assert!(host.render.input_state.lock().tab_context_menu.is_none());

        // Close confirmation opens and accepts Enter while a launch is pending.
        host.handle_window_event(WindowEvent::CloseRequested, false);
        {
            let geometry = host.consent_geometry();
            let state = host.render.input_state.lock();
            let modal = state.modals.confirmation.as_ref().unwrap();
            modal.acknowledge_if_readable(geometry, Instant::now());
            assert!(modal.was_presented_at(geometry));
        }
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        assert!(host.session.should_exit);
    }

    #[test]
    fn ime_composition_does_not_move_from_a_dismissed_palette_to_the_child() {
        let mut fx = HostFixture::echo_default();

        open_command_palette(&mut fx.host);
        fx.ime_preedit("old", None);
        close_command_palette(&mut fx.host);
        fx.ime_commit("late");
        fx.ime_commit("fresh|");
        assert_eq!(fx.read_pty_until(b"|"), b"fresh|");
    }

    #[test]
    fn ime_composition_waits_for_editor_paste_and_does_not_cross_prompts() {
        use crate::window_host::paste::request_editor_paste;

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
        let mut fx = HostFixture::echo(term.inner)
            .with_in_memory_clipboard()
            .with_command_editor();
        fx.set_clipboard(ClipboardKind::Clipboard, "paste ");
        let tab = fx.tab;

        fx.ime_preedit("composing", None);
        assert!(request_editor_paste(
            &mut fx.host,
            tab,
            ClipboardKind::Clipboard
        ));
        fx.press_key_text(
            Key::Character("c".into()),
            KeyCode::KeyC,
            false,
            Key::Character("c".into()),
            Some("c"),
        );
        fx.ime_commit("composed");
        assert_eq!(fx.capture_pty(), b"|");
        fx.deliver_local_paste_reply();
        assert_eq!(fx.capture_pty(), b"paste composed|");

        assert!(request_editor_paste(
            &mut fx.host,
            tab,
            ClipboardKind::Clipboard
        ));
        fx.ime_preedit("old prompt", None);
        fx.process_terminal_bytes(
            b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07",
        );
        fx.deliver_local_paste_reply();
        fx.ime_commit("stale");
        fx.ime_preedit("new prompt", None);
        fx.ime_commit("fresh");
        assert_eq!(fx.capture_pty(), b"fresh|");
    }

    #[test]
    fn ime_commits_only_to_the_active_modal_query() {
        use renderer41::Dialog;
        use renderer41::PreeditField;

        let mut fx = HostFixture::echo_default();
        fx.terminal().lock().update_search(view::SearchAction::Open);

        fx.host
            .modals
            .history_deletion
            .open(history_deletion_view(Vec::new()));
        crate::window_host::history_actions::publish_history_deletion(&mut fx.host);

        open_command_palette(&mut fx.host);
        fx.ime_preedit("界", Some((3, 3)));
        {
            let state = fx.host.render.input_state.lock();
            let overlays = state.overlays();
            assert_eq!(
                overlays.preedit.unwrap().field,
                PreeditField::CommandPalette
            );
            assert!(matches!(
                overlays.dialog,
                Some(Dialog::Palette(view)) if view.query.is_empty()
            ));
            assert!(state.modals.history_deletion.is_some());
        }
        fx.ime_commit("界");
        assert_eq!(
            fx.host
                .render
                .input_state
                .lock()
                .modals
                .command_palette()
                .unwrap()
                .query,
            "界"
        );
        close_command_palette(&mut fx.host);

        fx.ime_preedit("界", Some((3, 3)));
        {
            let overlays = fx.host.render.input_state.lock().overlays();
            assert_eq!(overlays.preedit.unwrap().field, PreeditField::HistoryFilter);
            assert!(matches!(
                overlays.dialog,
                Some(Dialog::HistoryDeletion(view)) if view.query().is_empty()
            ));
        }
        fx.host.modals.confirmation = Some(crate::window_host::state::Confirmation::CloseWindow(
            Vec::new(),
        ));
        fx.host
            .set_history_confirmation_view(Some(renderer41::HistoryConfirmationModal::new(
                "Review".into(),
                "Confirm".into(),
            )));
        assert!(
            fx.host
                .render
                .input_state
                .lock()
                .overlays()
                .preedit
                .is_none()
        );
        fx.ime_commit("界");
        fx.host.modals.confirmation = None;
        fx.host.set_history_confirmation_view(None);
        assert!(
            fx.host
                .modals
                .history_deletion
                .state()
                .unwrap()
                .query()
                .is_empty()
        );
        fx.ime_preedit("界", Some((3, 3)));
        fx.ime_commit("界");
        let overlays = fx.host.render.input_state.lock().overlays();
        assert!(overlays.preedit.is_none());
        assert!(matches!(
            overlays.dialog,
            Some(Dialog::HistoryDeletion(view)) if view.query() == "界"
        ));
        assert!(fx.terminal().lock().search().query().is_empty());
        assert_eq!(fx.capture_pty(), b"|");
    }

    #[test]
    fn find_ime_preedit_is_not_committed_until_the_ime_sends_a_commit() {
        let mut fx = HostFixture::echo_default();
        fx.terminal().lock().update_search(view::SearchAction::Open);

        fx.ime_preedit("界", Some((3, 3)));
        let preedit = fx
            .host
            .render
            .input_state
            .lock()
            .overlays()
            .preedit
            .unwrap();
        assert_eq!(preedit.field, renderer41::PreeditField::Find);
        assert_eq!(preedit.text, "界");
        assert_eq!(preedit.cursor, Some((3, 3)));
        assert!(fx.terminal().lock().search().query().is_empty());

        fx.ime_commit("界");
        assert!(
            fx.host
                .render
                .input_state
                .lock()
                .overlays()
                .preedit
                .is_none()
        );
        assert_eq!(fx.terminal().lock().search().query(), "界");
        assert_eq!(fx.capture_pty(), b"|");
    }

    #[test]
    fn pending_new_tab_drops_keyboard_and_ime_input_until_ready() {
        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let original = ViewId(1);
        let new = ViewId(2);
        let timeout = Duration::from_secs(5);
        let (t1, mut original_reader) = ready_echo_pty(original, TestTerm::new_80x24().inner);
        let original_tab = crate::window_host::TabId(10);
        host.install_test_tabs_with_ids(vec![(original_tab, t1)]);
        host.input.active_tab = Some(original);

        // Start a composition on the original tab before opening a new tab.
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
        open_input_tab(&mut host);
        let (_, focus_request, target) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected a tab launch");
        assert!(host.input.active_tab.is_none());

        // Keyboard and IME input while the new tab PTY is not ready must drop.
        press_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("dropped".into())), false);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("pending".into(), Some((1, 3)))),
            false,
        );
        assert!(host.render.input_state.lock().overlays().preedit.is_none());

        let (t2, mut new_reader) = ready_echo_pty(new, TestTerm::new_80x24().inner);
        install_ready_tab(&mut host, t2, focus_request, target);
        assert_eq!(host.input.active_tab, Some(new));

        // A late commit for the composition started before the PTY was ready
        // must still be dropped, while fresh input reaches the new PTY.
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit(String::new(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("pending".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("ready".into())), false);
        press_test_key(
            &mut host,
            Key::Character("!".into()),
            KeyCode::Digit1,
            false,
        );

        let w1 = &mut host.input.endpoints.get_mut(&original).unwrap().writer;
        assert_eq!(capture_pty_input(w1, &mut original_reader, timeout), b"|");
        let w2 = &mut host.input.endpoints.get_mut(&new).unwrap().writer;
        assert_eq!(capture_pty_input(w2, &mut new_reader, timeout), b"ready!|");
    }

    #[test]
    fn pending_split_pane_drops_keyboard_and_ime_input_until_ready() {
        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let original = ViewId(1);
        let split = ViewId(2);
        let timeout = Duration::from_secs(5);
        let (t1, mut original_reader) = ready_echo_pty(original, TestTerm::new_80x24().inner);
        host.install_test_tabs_with_ids(vec![(crate::window_host::TabId(10), t1)]);
        host.input.active_tab = Some(original);

        request_split_pane(&mut host, original, term41::split::SplitAxis::Horizontal);
        let (_, focus_request, target) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected a split launch");
        assert!(host.input.active_tab.is_none());

        press_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("dropped".into())), false);

        let (t2, mut split_reader) = ready_echo_pty(split, TestTerm::new_80x24().inner);
        install_ready_tab(&mut host, t2, focus_request, target);
        assert_eq!(host.input.active_tab, Some(split));

        press_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
        let w1 = &mut host.input.endpoints.get_mut(&original).unwrap().writer;
        assert_eq!(capture_pty_input(w1, &mut original_reader, timeout), b"|");
        let w2 = &mut host.input.endpoints.get_mut(&split).unwrap().writer;
        assert_eq!(capture_pty_input(w2, &mut split_reader, timeout), b"y|");
    }

    #[test]
    fn focus_loss_cancels_active_tab_composition_without_ime_disabled() {
        for delayed_commit in [false, true] {
            let mut fx = HostFixture::echo_default();

            fx.focused(true);
            fx.ime_preedit("stale", None);
            assert!(fx.host.render.input_state.lock().preedit.is_some());

            fx.focused(false);
            assert!(fx.host.render.input_state.lock().preedit.is_none());
            fx.focused(true);
            if delayed_commit {
                fx.ime_preedit("", None);
                fx.ime_commit("stale");
            }
            fx.ime_preedit("fresh", None);
            assert!(fx.host.render.input_state.lock().preedit.is_some());
            fx.ime_commit("fresh");
            assert_eq!(fx.capture_pty(), b"fresh|");
        }
    }

    #[test]
    fn selecting_an_existing_tab_during_launch_cancels_pending_ime_without_toast() {
        let mut fx = HostFixture::new();
        fx.host.session.tab_launches.pause_spawns = true;
        let original_tab = crate::window_host::TabId(10);
        let (t1, reader) = ready_echo_pty(fx.tab, TestTerm::new_80x24().inner);
        fx.reader = Some(reader);
        fx.host.install_test_tabs_with_ids(vec![(original_tab, t1)]);
        fx.host.input.active_tab = Some(fx.tab);

        open_input_tab(&mut fx.host);
        fx.ime_commit("dropped");
        fx.ime_preedit("stale", None);
        select_input_tab(&mut fx.host, original_tab);
        assert!(fx.toast_text().is_none());
        fx.ime_commit("stale");
        fx.ime_commit("fresh");
        assert_eq!(fx.read_pty_until(b"fresh"), b"fresh");
    }
}

#[cfg(all(test, unix))]
#[test]
fn removing_a_tab_dismisses_only_its_menu_and_window_picker() {
    use terminal41::test_support::TestTerm;

    use crate::window_host::test_support::test_pty;

    let (mut host, _) = crate::window_host::headless_host();
    let tab_bar_id = crate::window_host::TabId(10);
    let other_bar_id = crate::window_host::TabId(20);
    let tab_id = ViewId(1);
    let other_id = ViewId(2);
    let (tab, _tab_reader) = test_pty(tab_id, TestTerm::new_80x24().inner, "exec cat");
    let (other, _other_reader) = test_pty(other_id, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(tab_id, tab);
    host.input.endpoints.insert(other_id, other);
    host.session.splits.add_single_tab(tab_bar_id, tab_id, None);
    host.session
        .splits
        .add_single_tab(other_bar_id, other_id, None);
    crate::window_host::window_picker::open_window_picker(&mut host, tab_bar_id, Vec::new());
    host.render.input_state.lock().tab_context_menu = Some(renderer41::TabContextMenu {
        tab_id: tab_bar_id,
        x: 0.0,
        hovered_item: None,
    });

    host.take_input_endpoint(other_id, None);
    {
        let state = host.render.input_state.lock();
        assert!(state.modals.window_picker().is_some());
        assert!(state.tab_context_menu.is_some());
    }
    host.take_input_endpoint(tab_id, Some(tab_bar_id));
    let state = host.render.input_state.lock();
    assert!(state.modals.window_picker().is_none());
    assert!(state.tab_context_menu.is_none());
}
