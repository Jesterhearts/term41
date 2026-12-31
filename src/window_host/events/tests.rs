use std::time::Duration;

use config41::keybindings::Action;
use renderer41::PreeditField;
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
    use crate::window_host::test_pty;

    let (mut host, _) = crate::window_host::headless_host();
    let tab = ViewId(1);
    let other = ViewId(2);
    let mut term = TestTerm::new_80x24();
    term.process(b"echo draft");
    let selection = start_document_selection(term.active(), 0, 0, SelectionMode::Line).unwrap();
    term.set_selection(Some(selection));
    let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    host.handle_window_event(
        WindowEvent::Ime(Ime::Preedit("unfinished".into(), None)),
        false,
    );
    crate::window_host::recording::show_recording_start_popup(&mut host, tab, "recording".into());
    host.render.input_state.lock().gutter_popup = Some(renderer41::GutterPopup {
        view_id: tab,
        text: Default::default(),
        anchor_x: 0.0,
        anchor_y: 50.0,
        duration_text: None,
        hovered_item: None,
    });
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
    host.keyboard.local_keys.extend([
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
        matches!(host.keyboard.ime_owner, Some(ImeOwner::Tab { tab: owner, .. }) if owner == tab)
    );
    assert!(matches!(
        host.modals.recording,
        RecordingModalState::PendingStart { .. }
    ));
    assert!(host.render.input_state.lock().preedit.is_some());

    host.take_input_endpoint(ViewId(3), None);
    assert!(host.render.input_state.lock().gutter_popup.is_some());
    assert!(host.render.input_state.lock().preedit.is_some());
    assert!(host.render.input_state.lock().modals.recording.is_some());
    assert!(host.input.endpoints[&tab].terminal.lock().has_selection());

    let endpoint = host.take_input_endpoint(tab, None).unwrap();

    assert!(!endpoint.terminal.lock().has_selection());
    assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
    assert!(host.render.input_state.lock().modals.recording.is_none());
    let state = host.render.input_state.lock();
    assert!(state.gutter_popup.is_none());
    assert!(state.preedit.is_none());
    assert!(state.modals.recording.is_none());
    assert_eq!(
        host.keyboard.local_keys,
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
        state.gutter_popup = Some(GutterPopup {
            view_id,
            text: Default::default(),
            anchor_x: 0.0,
            anchor_y: 50.0,
            duration_text: None,
            hovered_item: Some(0),
        });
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
fn a_failed_tab_launch_reports_the_discarded_input() {
    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    open_input_tab(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    let focus_request = host.input.pending_tab_focus.unwrap();
    host.report_tab_launch_failure(
        focus_request,
        crate::session::LaunchFailure::NotStarted("test launch error".into()),
    );
    assert!(host.input.pending_tab_focus.is_none());
    assert!(host.input.new_tab_input.is_none());
    assert_eq!(
        host.render.input_state.lock().toast.as_ref().unwrap().text,
        "Could not open tab: test launch error. Queued actions canceled.",
    );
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
    use crate::window_host::LocalKeyOwner;
    use crate::window_host::command_palette::close_command_palette;
    use crate::window_host::command_palette::open_command_palette;
    use crate::window_host::headless_host;
    use crate::window_host::history_deletion_view;
    use crate::window_host::input::handle_key_press;
    use crate::window_host::test_support::attach_echo_pty;
    use crate::window_host::test_support::capture_pty_input;
    use crate::window_host::test_support::read_pty_until;
    use crate::window_host::test_support::ready_echo_pty;

    #[test]
    fn close_confirmation_cancels_queued_input_but_keeps_tab_launches() {
        use crate::renderer::test_support::tab_from_pty;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;
        use crate::window_host::consent_geometry;
        use crate::window_host::test_support::press_test_key;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let (t1, e1, _r1) = test_tab_pty(ViewId(1), "exec cat");
        let (t2, e2, _r2) = test_tab_pty(ViewId(2), "exec cat");
        host.input.endpoints.insert(ViewId(1), e1);
        host.input.endpoints.insert(ViewId(2), e2);
        host.install_test_tabs(vec![t1, t2]);
        let tab = ViewId(3);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        open_input_tab(&mut host);
        assert!(host.should_buffer_tab_key(
            PhysicalKey::Code(KeyCode::Enter),
            ElementState::Pressed,
            false,
            false,
        ));
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("pending".into(), None)),
            false,
        );
        open_input_tab(&mut host);

        let (_, first_focus_request, first_target) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected initial tab launch");
        host.handle_window_event(WindowEvent::CloseRequested, false);
        let input = host.input.new_tab_input.as_ref().unwrap();
        assert!(matches!(
            input.events.as_slice(),
            [NewTabEvent::OpenFromActiveTab]
        ));
        assert!(input.preedit.is_none());
        {
            let state = host.render.input_state.lock();
            let geometry = consent_geometry(&state, host.metrics.window_size);
            let modal = state.modals.confirmation.as_ref().unwrap();
            modal.acknowledge_if_readable(geometry, Instant::now());
            assert!(modal.was_presented_at(geometry));
        }

        let (endpoint, pty, mut reader) = ready_echo_pty(tab, TestTerm::new_80x24().inner);
        let session_tab = tab_from_pty(tab, &endpoint, pty, Default::default());
        host.install_new_tab(
            crate::session::Session {
                tab: session_tab,
                endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            first_focus_request,
            first_target,
        );
        let (_, next_focus_request, _) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected queued tab launch");
        assert_ne!(next_focus_request, first_focus_request);
        assert!(host.render.input_state.lock().modals.confirmation.is_some());
        assert_eq!(
            capture_pty_input(
                &mut host.input.endpoints.get_mut(&tab).unwrap().writer,
                &mut reader,
                Duration::from_secs(5),
            ),
            b"|"
        );
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        // The third tab opened after the confirmation was shown, so the window
        // re-prompts with all 3 live tabs instead of closing immediately.
        assert!(matches!(
            host.modals.confirmation,
            Some(crate::window_host::state::Confirmation::CloseWindow(ref tabs)) if tabs.len() == 3
        ));
        {
            let state = host.render.input_state.lock();
            let geometry = consent_geometry(&state, host.metrics.window_size);
            state
                .modals
                .confirmation
                .as_ref()
                .unwrap()
                .acknowledge_if_readable(geometry, Instant::now());
        }
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        assert!(host.session.should_exit);
        let _ = (
            NewTabPlacement::End,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
    }

    #[test]
    fn pending_tab_input_replays_when_an_existing_tabs_menu_is_open() {
        use winit::dpi::PhysicalPosition;
        use winit::event::DeviceId;
        use winit::event::MouseButton;

        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let original_tab = crate::window_host::TabId(10);
        let original = ViewId(1);
        let launched = ViewId(2);
        let spawn = |tab| ready_echo_pty(tab, TestTerm::new_80x24().inner);
        let (original_endpoint, original_pty, mut original_reader) = spawn(original);
        let (launched_endpoint, launched_pty, mut launched_reader) = spawn(launched);
        let t1 = tab_from_pty(
            original,
            &original_endpoint,
            original_pty,
            Default::default(),
        );
        host.input.endpoints.insert(original, original_endpoint);
        host.install_test_tabs_with_ids(vec![(original_tab, t1)]);
        host.input.active_tab = Some(original);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.last_presented_tab = Some(original);
        }

        open_input_tab(&mut host);
        let focus_request = host.input.pending_tab_focus.unwrap();
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        assert!(matches!(
            host.input.new_tab_input.as_ref().unwrap().events.as_slice(),
            [NewTabEvent::ImeCommit(text)] if text == "queued"
        ));
        let device_id = DeviceId::dummy();
        host.handle_window_event(
            WindowEvent::CursorMoved {
                device_id,
                position: PhysicalPosition::new(10.0, 8.0),
            },
            false,
        );
        for state in [ElementState::Pressed, ElementState::Released] {
            host.handle_window_event(
                WindowEvent::MouseInput {
                    device_id,
                    state,
                    button: MouseButton::Right,
                },
                false,
            );
        }
        assert_eq!(
            host.render
                .input_state
                .lock()
                .tab_context_menu
                .as_ref()
                .map(|menu| menu.tab_id),
            Some(original_tab)
        );

        let t2 = tab_from_pty(
            launched,
            &launched_endpoint,
            launched_pty,
            Default::default(),
        );
        host.install_new_tab(
            crate::session::Session {
                tab: t2,
                endpoint: launched_endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );

        assert!(host.render.input_state.lock().tab_context_menu.is_none());
        for (tab, reader, expected) in [
            (original, &mut original_reader, b"|".as_slice()),
            (launched, &mut launched_reader, b"queued|".as_slice()),
        ] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                expected
            );
        }
    }

    #[test]
    fn ime_composition_does_not_move_from_a_dismissed_palette_to_the_child() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);

        open_command_palette(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
        close_command_palette(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh|".into())), false);
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"fresh|");
    }

    #[test]
    fn ime_composition_waits_for_editor_paste_and_does_not_cross_prompts() {
        use crate::app_events::AppEvent;
        use crate::window_host::paste::request_editor_paste;

        let (mut host, replies) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "paste ");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        let timeout = Duration::from_secs(5);
        let preedit = |host: &mut WindowHost, text: &str| {
            host.handle_window_event(WindowEvent::Ime(Ime::Preedit(text.into(), None)), false);
        };
        let commit = |host: &mut WindowHost, text: &str| {
            host.handle_window_event(WindowEvent::Ime(Ime::Commit(text.into())), false);
        };
        let deliver_paste_reply = |host: &mut WindowHost| loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        };
        let mut capture_input = |host: &mut WindowHost| {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            capture_pty_input(writer, &mut reader, timeout)
        };

        preedit(&mut host, "composing");
        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        handle_key_press(
            &mut host,
            Key::Character("c".into()),
            winit::keyboard::KeyLocation::Standard,
            winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyC),
            false,
            Key::Character("c".into()),
            Some("c".into()),
        );
        commit(&mut host, "composed");
        assert_eq!(capture_input(&mut host), b"|");
        deliver_paste_reply(&mut host);
        assert_eq!(capture_input(&mut host), b"paste composed|");

        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        preedit(&mut host, "old prompt");
        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07",
        );
        deliver_paste_reply(&mut host);
        commit(&mut host, "stale");
        preedit(&mut host, "new prompt");
        commit(&mut host, "fresh");
        assert_eq!(capture_input(&mut host), b"fresh|");
    }

    #[test]
    fn ime_commits_only_to_the_active_modal_query() {
        use renderer41::Dialog;
        use renderer41::PreeditField;
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(view::SearchAction::Open);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        host.modals
            .history_deletion
            .open(history_deletion_view(Vec::new()));
        crate::window_host::history_actions::publish_history_deletion(&mut host);

        let preedit = || WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3))));
        let commit = || WindowEvent::Ime(Ime::Commit("界".into()));
        open_command_palette(&mut host);
        host.handle_window_event(preedit(), false);
        {
            let state = host.render.input_state.lock();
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
        host.handle_window_event(commit(), false);
        assert_eq!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .unwrap()
                .query,
            "界"
        );
        close_command_palette(&mut host);

        host.handle_window_event(preedit(), false);
        {
            let overlays = host.render.input_state.lock().overlays();
            assert_eq!(overlays.preedit.unwrap().field, PreeditField::HistoryFilter);
            assert!(matches!(
                overlays.dialog,
                Some(Dialog::HistoryDeletion(view)) if view.query().is_empty()
            ));
        }
        host.modals.confirmation = Some(crate::window_host::state::Confirmation::CloseWindow(
            Vec::new(),
        ));
        host.set_history_confirmation_view(Some(renderer41::HistoryConfirmationModal::new(
            "Review".into(),
            "Confirm".into(),
        )));
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        host.handle_window_event(commit(), false);
        host.modals.confirmation = None;
        host.set_history_confirmation_view(None);
        assert!(
            host.modals
                .history_deletion
                .state()
                .unwrap()
                .query()
                .is_empty()
        );
        host.handle_window_event(preedit(), false);
        host.handle_window_event(commit(), false);
        let overlays = host.render.input_state.lock().overlays();
        assert!(overlays.preedit.is_none());
        assert!(matches!(
            overlays.dialog,
            Some(Dialog::HistoryDeletion(view)) if view.query() == "界"
        ));
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search()
                .query()
                .is_empty()
        );
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }

    #[test]
    fn find_ime_preedit_is_not_committed_until_the_ime_sends_a_commit() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(view::SearchAction::Open);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3)))),
            false,
        );
        let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
        assert_eq!(preedit.field, renderer41::PreeditField::Find);
        assert_eq!(preedit.text, "界");
        assert_eq!(preedit.cursor, Some((3, 3)));
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search()
                .query()
                .is_empty()
        );

        host.handle_window_event(WindowEvent::Ime(Ime::Commit("界".into())), false);
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            "界"
        );
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }

    #[test]
    fn pending_new_tab_holds_ime_input_for_its_own_endpoint() {
        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let original = ViewId(1);
        let new = ViewId(2);
        let spawn = |id| ready_echo_pty(id, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);
        let (endpoint, original_pty, mut original_reader) = spawn(original);
        let original_tab = crate::window_host::TabId(10);
        let t1 = tab_from_pty(original, &endpoint, original_pty, Default::default());
        host.input.endpoints.insert(original, endpoint);
        host.install_test_tabs_with_ids(vec![(original_tab, t1)]);
        host.input.active_tab = Some(original);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
        open_input_tab(&mut host);
        let (_, focus_request, target) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected a tab launch");
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("n".into(), None)), false);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("next".into(), Some((1, 3)))),
            false,
        );
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        let writer = &mut host.input.endpoints.get_mut(&original).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut original_reader, timeout),
            b"|"
        );

        let (endpoint, new_pty, mut new_reader) = spawn(new);
        let t2 = tab_from_pty(new, &endpoint, new_pty, Default::default());
        host.install_new_tab(
            crate::session::Session {
                tab: t2,
                endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            target,
        );
        assert_eq!(host.input.active_tab, Some(new));
        assert_eq!(
            read_pty_until(&mut new_reader, b"queued", timeout),
            b"queued"
        );
        assert!(host.keyboard.ime_preedit_active);
        let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
        assert_eq!(preedit.field, PreeditField::Terminal);
        assert_eq!(preedit.text, "next");
        assert_eq!(preedit.cursor, Some((1, 3)));
        assert_eq!(
            host.keyboard.ime_owner,
            Some(ImeOwner::Tab {
                tab: new,
                owner: LocalKeyOwner::Terminal(new),
                editor_prompt: None,
            })
        );
        select_input_tab(&mut host, original_tab);
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("next".into())), false);
        for (id, reader) in [(original, &mut original_reader), (new, &mut new_reader)] {
            let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
            assert_eq!(capture_pty_input(writer, reader, timeout), b"|");
        }
        let _ = (
            NewTabPlacement::End,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
    }

    #[test]
    fn pending_tab_overflow_discards_preedit_and_its_late_commit() {
        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let [first, second] = [ViewId(1), ViewId(2)];
        let (first_endpoint, first_pty, mut first_reader) =
            ready_echo_pty(first, TestTerm::new_80x24().inner);
        let (second_endpoint, second_pty, mut second_reader) =
            ready_echo_pty(second, TestTerm::new_80x24().inner);

        open_input_tab(&mut host);
        for _ in 0..128 {
            host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        }
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        assert!(host.input.new_tab_input.as_ref().unwrap().preedit.is_some());

        open_input_tab(&mut host);
        let pending = host.input.new_tab_input.as_ref().unwrap();
        assert!(pending.overflowed);
        assert!(pending.preedit.is_none());
        assert!(matches!(
            pending.events.as_slice(),
            [NewTabEvent::OpenFromActiveTab]
        ));
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("updated".into(), None)),
            false,
        );
        assert!(host.input.new_tab_input.as_ref().unwrap().preedit.is_none());

        for (tab_id, endpoint, pty) in [
            (first, first_endpoint, first_pty),
            (second, second_endpoint, second_pty),
        ] {
            let tab = tab_from_pty(tab_id, &endpoint, pty, Default::default());
            let focus_request = host.input.pending_tab_focus.unwrap();
            host.install_new_tab(
                crate::session::Session {
                    tab,
                    endpoint,
                    start_terminal: crate::session::PendingTerminalWorker::for_test(
                        crate::session::TestTerminalStart::Ready,
                    ),
                },
                focus_request,
                TabLaunchTarget::NewTab(NewTabPlacement::End),
            );
        }
        assert_eq!(host.input.active_tab, Some(second));
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
        assert!(host.render.input_state.lock().preedit.is_none());
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit(String::new(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("updated".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("fresh".into(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

        for (tab, reader, expected) in [
            (first, &mut first_reader, b"|".as_slice()),
            (second, &mut second_reader, b"fresh|".as_slice()),
        ] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                expected
            );
        }
    }

    #[test]
    fn replayed_ime_commit_follows_queued_previous_tab_action() {
        use config41::keybindings::Keybindings;
        use winit::keyboard::ModifiersState;

        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::test_support::press_test_key;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let original_tab = crate::window_host::TabId(10);
        let launched_tab = crate::window_host::TabId(20);
        let original = ViewId(1);
        let launched = ViewId(2);
        let spawn = |id| ready_echo_pty(id, TestTerm::new_80x24().inner);
        let (endpoint, original_pty, mut original_reader) = spawn(original);
        let t1 = tab_from_pty(original, &endpoint, original_pty, Default::default());
        host.input.endpoints.insert(original, endpoint);
        host.install_test_tabs_with_ids(vec![(original_tab, t1)]);
        host.input.active_tab = Some(original);
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("next".into(), None)), false);

        let (endpoint, launched_pty, mut launched_reader) = spawn(launched);
        let t2 = tab_from_pty(launched, &endpoint, launched_pty, Default::default());
        host.session.tabs.push(t2);
        host.session
            .splits
            .add_single_tab(launched_tab, launched, None);
        host.session.active_tab_id = launched;
        host.sync_input_state();
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        host.input.endpoints.insert(launched, endpoint);
        let focus_request = host.input.pending_tab_focus.unwrap();
        let input = host
            .finish_tab_focus(focus_request, Some(launched))
            .unwrap();
        let replay_ime = host.input.active_tab == Some(launched);
        host.keyboard.modifiers = ModifiersState::CONTROL;
        // Winit's KeyEvent cannot be constructed outside winit. Dispatch the
        // buffered key at the same keyboard entry point as replay.
        press_test_key(
            &mut host,
            Key::Named(NamedKey::PageUp),
            KeyCode::PageUp,
            false,
        );
        assert_eq!(host.input.active_tab, Some(original));
        host.replay_pending_tab_events(input.events, replay_ime, Some(launched));
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::PendingTab));
        assert!(host.keyboard.ime_preedit_active);

        let timeout = Duration::from_secs(5);
        let writer = &mut host.input.endpoints.get_mut(&original).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut original_reader, timeout),
            b"queued|"
        );
        let writer = &mut host.input.endpoints.get_mut(&launched).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut launched_reader, timeout),
            b"|"
        );
    }

    #[test]
    fn pending_composition_follows_queued_tab_actions_to_find() {
        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let first = ViewId(1);
        let second = ViewId(2);
        let (first_endpoint, first_pty, mut first_reader) =
            ready_echo_pty(first, TestTerm::new_80x24().inner);
        let (second_endpoint, second_pty, mut second_reader) =
            ready_echo_pty(second, TestTerm::new_80x24().inner);
        let second_terminal = second_endpoint.terminal.clone();

        open_input_tab(&mut host);
        open_input_tab(&mut host);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3)))),
            false,
        );
        let first_focus = host.input.pending_tab_focus.unwrap();
        let t1 = tab_from_pty(first, &first_endpoint, first_pty, Default::default());
        host.install_new_tab(
            crate::session::Session {
                tab: t1,
                endpoint: first_endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            first_focus,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::PendingTab));
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        let second_focus = host.input.pending_tab_focus.unwrap();
        let t2 = tab_from_pty(second, &second_endpoint, second_pty, Default::default());
        host.install_new_tab(
            crate::session::Session {
                tab: t2,
                endpoint: second_endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::OpenSearch(second_terminal),
                ),
            },
            second_focus,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
        let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
        assert_eq!(preedit.field, PreeditField::Find);
        assert_eq!(preedit.text, "界");
        assert_eq!(preedit.cursor, Some((3, 3)));
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("界".into())), false);
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        assert_eq!(
            host.input.endpoints[&second]
                .terminal
                .lock()
                .search()
                .query(),
            "界"
        );
        for (tab, reader) in [(first, &mut first_reader), (second, &mut second_reader)] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                b"|"
            );
        }
    }

    #[test]
    fn a_failed_terminal_worker_retries_queued_opens_but_not_terminal_input() {
        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let failed = ViewId(1);
        let (endpoint, pty, mut reader) = ready_echo_pty(failed, TestTerm::new_80x24().inner);

        open_input_tab(&mut host);
        let (_, focus_request, target) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected the initial launch");
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        queue_input_tab(
            &mut host,
            crate::session::SessionLaunch {
                umask: Some(0o077),
                ..Default::default()
            },
            NewTabPlacement::End,
        );

        let failed_tab = tab_from_pty(failed, &endpoint, pty, Default::default());
        host.install_new_tab(
            crate::session::Session {
                tab: failed_tab,
                endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Unavailable,
                ),
            },
            focus_request,
            target,
        );

        let (launch, next, _) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected the queued tab launch");
        assert!(host.session.tabs.is_empty());
        assert_eq!(launch.umask, Some(0o077));
        assert_ne!(focus_request, next);
        assert_eq!(host.input.pending_tab_focus, Some(next));
        assert!(host.input.new_tab_input.as_ref().unwrap().events.is_empty());
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            concat!(
                "Could not start terminal: The requested process may have run. ",
                "Check its effects before retrying: worker unavailable. Queued actions canceled."
            )
        );
        assert_eq!(
            read_pty_until(&mut reader, b"", Duration::from_secs(5)),
            b""
        );
        let _ = TabLaunchTarget::NewTab(NewTabPlacement::End);
    }

    #[test]
    fn focus_loss_cancels_active_tab_composition_without_ime_disabled() {
        for delayed_commit in [false, true] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);

            host.handle_window_event(WindowEvent::Focused(true), false);
            host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
            assert!(host.render.input_state.lock().preedit.is_some());

            host.handle_window_event(WindowEvent::Focused(false), false);
            assert!(host.render.input_state.lock().preedit.is_none());
            host.handle_window_event(WindowEvent::Focused(true), false);
            if delayed_commit {
                host.handle_window_event(
                    WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                    false,
                );
                host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
            }
            host.handle_window_event(WindowEvent::Ime(Ime::Preedit("fresh".into(), None)), false);
            assert!(host.render.input_state.lock().preedit.is_some());
            host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
                b"fresh|"
            );
        }
    }

    #[test]
    fn focus_loss_cancels_composition_while_a_tab_is_opening() {
        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::NewTabPlacement;
        use crate::window_host::TabLaunchTarget;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let tab_id = ViewId(1);
        let (endpoint, pty, mut reader) = ready_echo_pty(tab_id, TestTerm::new_80x24().inner);

        host.handle_window_event(WindowEvent::Focused(true), false);
        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        host.handle_window_event(WindowEvent::Focused(false), false);
        let focus_request = host.input.pending_tab_focus.unwrap();
        let tab = tab_from_pty(tab_id, &endpoint, pty, Default::default());
        host.install_new_tab(
            crate::session::Session {
                tab,
                endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
        host.handle_window_event(WindowEvent::Focused(true), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit(String::new(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("fresh".into(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

        let writer = &mut host.input.endpoints.get_mut(&tab_id).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"fresh|"
        );
    }

    #[test]
    fn selecting_an_existing_tab_cancels_ime_composition_from_a_pending_tab() {
        use crate::renderer::test_support::tab_from_pty;

        let (mut host, _) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let original = ViewId(1);
        let original_tab = crate::window_host::TabId(10);
        let (endpoint, pty, mut reader) = ready_echo_pty(original, TestTerm::new_80x24().inner);
        let t1 = tab_from_pty(original, &endpoint, pty, Default::default());
        host.input.endpoints.insert(original, endpoint);
        host.install_test_tabs_with_ids(vec![(original_tab, t1)]);
        host.input.active_tab = Some(original);
        let timeout = Duration::from_secs(5);

        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        select_input_tab(&mut host, original_tab);
        assert!(
            host.render
                .input_state
                .lock()
                .toast
                .as_ref()
                .is_some_and(|toast| toast.text == "Queued actions canceled when switching tabs")
        );
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
        assert_eq!(read_pty_until(&mut reader, b"fresh", timeout), b"fresh");
    }
}

#[cfg(test)]
#[test]
fn a_queued_new_tab_shortcut_does_not_open_a_tab_over_the_palette() {
    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    crate::window_host::command_palette::open_command_palette(&mut host);

    host.replay_pending_tab_events(vec![NewTabEvent::OpenFromShortcut], true, None);

    assert!(host.input.pending_tab_focus.is_none());
    assert!(host.session.tab_launches.take_queued_launch().is_none());
    assert!(
        host.render
            .input_state
            .lock()
            .modals
            .command_palette()
            .is_some()
    );

    host.replay_pending_tab_events(vec![NewTabEvent::OpenFromActiveTab], true, None);
    assert!(host.session.tab_launches.take_queued_launch().is_some());
}

#[cfg(all(test, unix))]
#[test]
fn a_queued_key_bound_to_new_tab_can_edit_find_after_launch() {
    use config41::keybindings::KeySpec;
    use config41::keybindings::Keybinding;
    use config41::keybindings::Keybindings;
    use terminal41::test_support::TestTerm;
    use winit::keyboard::KeyCode;
    use winit::keyboard::ModifiersState;
    use winit::keyboard::NamedKey;

    use crate::window_host::input::is_dedicated_new_tab_shortcut;
    use crate::window_host::test_support::press_test_key;
    use crate::window_host::test_support::test_pty;

    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    let tab = ViewId(1);
    let (endpoint, _pty, _reader) = test_pty(tab, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(tab, endpoint);
    host.render.input_state.lock().keybindings = Keybindings::from_config(vec![
        Keybinding {
            key: KeySpec::Char('t'),
            mods: ModifiersState::empty().into(),
            action: Some(Action::NewTab),
        },
        Keybinding {
            key: KeySpec::Char('t'),
            mods: ModifiersState::CONTROL.into(),
            action: Some(Action::NewTab),
        },
        Keybinding {
            key: KeySpec::Char('f'),
            mods: ModifiersState::CONTROL.into(),
            action: Some(Action::OpenSearch),
        },
    ]);
    open_input_tab(&mut host);
    let (_, focus_request, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected the initial tab launch");
    let key = Key::Character("t".into());
    let physical = PhysicalKey::Code(KeyCode::KeyT);
    assert!(!is_dedicated_new_tab_shortcut(
        &host,
        &key,
        &key,
        physical,
        ModifiersState::empty()
    ));
    assert!(is_dedicated_new_tab_shortcut(
        &host,
        &key,
        &key,
        physical,
        ModifiersState::CONTROL
    ));

    assert!(host.finish_tab_focus(focus_request, Some(tab)).is_some());
    // Winit does not expose a KeyEvent constructor. Dispatch the queued
    // keyboard events at the same input entry point as replay.
    host.keyboard.modifiers = ModifiersState::CONTROL;
    press_test_key(&mut host, Key::Character("f".into()), KeyCode::KeyF, false);
    host.keyboard.modifiers = ModifiersState::empty();
    press_test_key(&mut host, key.clone(), KeyCode::KeyT, false);
    assert_eq!(
        host.input.endpoints[&tab].terminal.lock().search().query(),
        "t"
    );
    assert!(host.session.tab_launches.take_queued_launch().is_none());

    press_test_key(
        &mut host,
        Key::Named(NamedKey::Escape),
        KeyCode::Escape,
        false,
    );
    press_test_key(&mut host, key, KeyCode::KeyT, false);
    assert!(host.session.tab_launches.take_queued_launch().is_some());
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
    let (tab, _tab_pty, _tab_reader) = test_pty(tab_id, TestTerm::new_80x24().inner, "exec cat");
    let (other, _other_pty, _other_reader) =
        test_pty(other_id, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(tab_id, tab);
    host.input.endpoints.insert(other_id, other);
    {
        let mut state = host.render.input_state.lock();
        state.splits.add_single_tab(tab_bar_id, tab_id, None);
        state.splits.add_single_tab(other_bar_id, other_id, None);
    }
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

#[cfg(test)]
#[test]
fn recording_close_keys_bypass_pending_tab_input() {
    use winit::keyboard::KeyCode;

    use crate::window_host::LocalKeyOwner;
    use crate::window_host::ModalInput;
    use crate::window_host::headless_host;

    let (mut host, _messages) = headless_host();
    host.session.tab_launches.pause_spawns = true;
    queue_input_tab(
        &mut host,
        Default::default(),
        crate::window_host::NewTabPlacement::End,
    );
    assert!(host.input.pending_tab_focus.is_some());

    for code in [KeyCode::Enter, KeyCode::Escape] {
        let physical = PhysicalKey::Code(code);
        assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));

        crate::window_host::recording::set_test_recording_close_prompt(&mut host, vec![ViewId(1)]);
        assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));

        host.keyboard
            .local_keys
            .insert(physical, LocalKeyOwner::Modal(ModalInput::Recording));
        crate::window_host::recording::dismiss_recording_popup(&mut host);
        assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, true, false));
        assert!(!host.should_buffer_tab_key(physical, ElementState::Released, false, false));
        handle_key_release(&mut host, physical);
        assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));
    }
}

#[cfg(test)]
#[test]
fn tab_context_menu_keys_bypass_pending_tab_input() {
    use winit::keyboard::KeyCode;

    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    open_input_tab(&mut host);
    let physical = PhysicalKey::Code(KeyCode::KeyA);
    assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));

    host.render.input_state.lock().tab_context_menu = Some(renderer41::TabContextMenu {
        tab_id: crate::window_host::TabId(1),
        x: 0.0,
        hovered_item: None,
    });
    assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));
    assert!(!host.should_buffer_tab_key(physical, ElementState::Released, false, false));
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("blocked".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);

    host.render.input_state.lock().tab_context_menu = None;
    assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, true, false));
    assert!(!host.should_buffer_tab_key(physical, ElementState::Released, false, false));
    assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
    let queued = &host.input.new_tab_input.as_ref().unwrap().events;
    assert!(matches!(queued.as_slice(), [NewTabEvent::ImeCommit(text)] if text == "fresh"));
}

#[cfg(test)]
#[test]
fn confirmation_ime_commits_do_not_enter_the_pending_tab_queue() {
    let (mut host, _) = crate::window_host::headless_host();
    host.session.tab_launches.pause_spawns = true;
    open_input_tab(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("before".into(), None)), false);
    host.modals.confirmation = Some(crate::window_host::state::Confirmation::CloseWindow(
        Vec::new(),
    ));
    host.set_history_confirmation_view(Some(renderer41::HistoryConfirmationModal::new(
        "Review".into(),
        "Confirm".into(),
    )));
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("before".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("direct".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("during".into(), None)), false);
    host.modals.confirmation = None;
    host.set_history_confirmation_view(None);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("during".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

    let queued = &host.input.new_tab_input.as_ref().unwrap().events;
    assert!(matches!(queued.as_slice(), [NewTabEvent::ImeCommit(text)] if text == "fresh"));
}

#[cfg(test)]
#[test]
fn a_timed_out_tab_launch_retries_queued_opens_but_not_terminal_input() {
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
    let (_, stalled, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected the initial launch");
    let input = host.input.new_tab_input.as_mut().unwrap();
    input.push(NewTabEvent::OpenFromShortcut);
    for _ in 0..128 {
        input.push(NewTabEvent::ImeCommit("do not replay".into()));
    }
    queue_input_tab(
        &mut host,
        crate::session::SessionLaunch {
            umask: Some(0o077),
            ..Default::default()
        },
        crate::window_host::NewTabPlacement::End,
    );
    assert!(host.input.new_tab_input.as_ref().unwrap().overflowed);
    assert!(host.session.tab_launches.take_queued_launch().is_none());

    let fail = |host: &mut WindowHost, focus_request| {
        host.report_tab_launch_failure(
            focus_request,
            crate::session::LaunchFailure::NotStarted("tab setup timed out".into()),
        );
    };
    fail(&mut host, stalled);
    let (first, next, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected a follow-up launch");
    assert_eq!(first.umask, None);
    assert_ne!(stalled, next);
    let buffered = &host.input.new_tab_input.as_ref().unwrap().events;
    assert!(matches!(
        buffered.as_slice(),
        [NewTabEvent::Open { launch, .. }] if launch.umask == Some(0o077)
    ));
    assert!(
        host.render
            .input_state
            .lock()
            .toast
            .as_ref()
            .unwrap()
            .text
            .contains("Queued actions canceled")
    );
    fail(&mut host, stalled);
    assert_eq!(host.input.pending_tab_focus, Some(next));
    fail(&mut host, next);
    let (second, last, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected the second follow-up launch");
    assert_eq!(second.umask, Some(0o077));
    fail(&mut host, last);
    assert!(host.input.pending_tab_focus.is_none());
    assert!(host.input.new_tab_input.is_none());
}

#[cfg(all(test, unix))]
#[test]
fn queued_close_tab_cancels_remaining_terminal_input_and_preserves_tab_opens() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::keyboard::KeyCode;
    use winit::keyboard::ModifiersState;

    use crate::window_host::ImeOwner;
    use crate::window_host::NewTabEvent;
    use crate::window_host::NewTabPlacement;
    use crate::window_host::TabId;
    use crate::window_host::TabLaunchTarget;
    use crate::window_host::headless_host;
    use crate::window_host::test_support::capture_pty_input;
    use crate::window_host::test_support::ready_echo_pty;

    let (mut host, _) = headless_host();
    host.session.tab_launches.pause_spawns = true;
    host.render.input_state.lock().keybindings = config41::keybindings::Keybindings::defaults();

    let (ep1, pty1, mut reader1) = ready_echo_pty(ViewId(1), TestTerm::new_80x24().inner);
    let t1 = crate::renderer::test_support::tab_from_pty(ViewId(1), &ep1, pty1, Default::default());
    host.input.endpoints.insert(ViewId(1), ep1);
    host.install_test_tabs_with_ids(vec![(TabId(10), t1)]);

    queue_input_tab(&mut host, Default::default(), NewTabPlacement::End);
    let (_, focus_request, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected initial queued tab launch");
    host.keyboard.ime_owner = Some(ImeOwner::PendingTab);

    let queued = host.input.new_tab_input.as_mut().unwrap();
    queued.push(NewTabEvent::TestKey {
        key: Key::Character("W".into()),
        code: KeyCode::KeyW,
        modifiers: ModifiersState::CONTROL | ModifiersState::SHIFT,
    });
    queued.push(NewTabEvent::TestKey {
        key: Key::Character("x".into()),
        code: KeyCode::KeyX,
        modifiers: ModifiersState::empty(),
    });
    queued.push(NewTabEvent::ImeCommit("nope".into()));
    queued.push(NewTabEvent::OpenFromActiveTab);

    let (ep2, pty2, _reader2) = ready_echo_pty(ViewId(2), TestTerm::new_80x24().inner);
    let t2 = crate::renderer::test_support::tab_from_pty(ViewId(2), &ep2, pty2, Default::default());
    host.install_new_tab(
        crate::session::Session {
            tab: t2,
            endpoint: ep2,
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        },
        focus_request,
        TabLaunchTarget::NewTab(NewTabPlacement::End),
    );

    // Tab 2 closed during replay, queued terminal input and IME were dropped
    // without touching Tab 1, and the queued tab open was preserved.
    assert!(!host.input.endpoints.contains_key(&ViewId(2)));
    assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
    assert!(host.session.tab_launches.take_queued_launch().is_some());
    let writer = &mut host.input.endpoints.get_mut(&ViewId(1)).unwrap().writer;
    assert_eq!(
        capture_pty_input(writer, &mut reader1, Duration::from_secs(5)),
        b"|"
    );
}

#[cfg(all(test, unix))]
#[test]
fn queued_close_last_tab_still_preserves_queued_tab_opens() {
    use terminal41::test_support::TestTerm;
    use winit::keyboard::KeyCode;
    use winit::keyboard::ModifiersState;

    use crate::window_host::ImeOwner;
    use crate::window_host::NewTabEvent;
    use crate::window_host::NewTabPlacement;
    use crate::window_host::TabLaunchTarget;
    use crate::window_host::headless_host;
    use crate::window_host::test_support::ready_echo_pty;

    let (mut host, _) = headless_host();
    host.session.tab_launches.pause_spawns = true;
    host.render.input_state.lock().keybindings = config41::keybindings::Keybindings::defaults();

    queue_input_tab(&mut host, Default::default(), NewTabPlacement::End);
    let (_, focus_request, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected initial queued tab launch");
    host.keyboard.ime_owner = Some(ImeOwner::PendingTab);

    let queued = host.input.new_tab_input.as_mut().unwrap();
    queued.push(NewTabEvent::TestKey {
        key: Key::Character("W".into()),
        code: KeyCode::KeyW,
        modifiers: ModifiersState::CONTROL | ModifiersState::SHIFT,
    });
    queued.push(NewTabEvent::TestKey {
        key: Key::Character("x".into()),
        code: KeyCode::KeyX,
        modifiers: ModifiersState::empty(),
    });
    queued.push(NewTabEvent::OpenFromShortcut);

    let (ep1, pty1, _reader1) = ready_echo_pty(ViewId(1), TestTerm::new_80x24().inner);
    let t1 = crate::renderer::test_support::tab_from_pty(ViewId(1), &ep1, pty1, Default::default());
    host.install_new_tab(
        crate::session::Session {
            tab: t1,
            endpoint: ep1,
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        },
        focus_request,
        TabLaunchTarget::NewTab(NewTabPlacement::End),
    );

    // Closing the sole replacement tab during replay must not exit the window
    // before the queued OpenFromShortcut launches a replacement tab.
    assert!(!host.session.should_exit);
    assert!(host.session.tabs.is_empty());
    assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
    assert!(host.session.tab_launches.take_queued_launch().is_some());
}

#[cfg(all(test, unix))]
#[test]
fn nested_tab_launch_failure_during_replay_cancels_following_text() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::keyboard::KeyCode;
    use winit::keyboard::ModifiersState;

    use crate::window_host::NewTabEvent;
    use crate::window_host::NewTabPlacement;
    use crate::window_host::TabId;
    use crate::window_host::TabLaunchTarget;
    use crate::window_host::headless_host;
    use crate::window_host::test_support::capture_pty_input;
    use crate::window_host::test_support::ready_echo_pty;

    let (mut host, _) = headless_host();
    host.session.tab_launches.pause_spawns = true;
    host.render.input_state.lock().keybindings = config41::keybindings::Keybindings::defaults();

    let (ep1, pty1, mut reader1) = ready_echo_pty(ViewId(1), TestTerm::new_80x24().inner);
    let t1 = crate::renderer::test_support::tab_from_pty(ViewId(1), &ep1, pty1, Default::default());
    host.input.endpoints.insert(ViewId(1), ep1);
    host.install_test_tabs_with_ids(vec![(TabId(10), t1)]);

    queue_input_tab(&mut host, Default::default(), NewTabPlacement::End);
    let (_, focus_request, _) = host
        .session
        .tab_launches
        .take_queued_launch()
        .expect("expected initial queued tab launch");

    // Queue a nested new-tab shortcut followed by text meant for that tab.
    let queued = host.input.new_tab_input.as_mut().unwrap();
    queued.push(NewTabEvent::OpenFromShortcut);
    queued.push(NewTabEvent::TestKey {
        key: Key::Character("x".into()),
        code: KeyCode::KeyX,
        modifiers: ModifiersState::empty(),
    });
    queued.push(NewTabEvent::ImeCommit("secret".into()));

    // Allow nested spawns to run and fail immediately (as when all worker
    // slots are occupied).
    host.session.tab_launches.pause_spawns = false;
    host.session.tab_launches.fail_spawns = true;

    let (ep2, pty2, mut reader2) = ready_echo_pty(ViewId(2), TestTerm::new_80x24().inner);
    let t2 = crate::renderer::test_support::tab_from_pty(ViewId(2), &ep2, pty2, Default::default());
    host.install_new_tab(
        crate::session::Session {
            tab: t2,
            endpoint: ep2,
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        },
        focus_request,
        TabLaunchTarget::NewTab(NewTabPlacement::End),
    );

    // Neither Tab 1 nor Tab 2 may receive the text intended for the failed
    // nested tab launch.
    let w1 = &mut host.input.endpoints.get_mut(&ViewId(1)).unwrap().writer;
    assert_eq!(
        capture_pty_input(w1, &mut reader1, Duration::from_secs(5)),
        b"|"
    );
    let w2 = &mut host.input.endpoints.get_mut(&ViewId(2)).unwrap().writer;
    assert_eq!(
        capture_pty_input(w2, &mut reader2, Duration::from_secs(5)),
        b"|"
    );
}
