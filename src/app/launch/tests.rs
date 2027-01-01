use super::super::quit;
use super::super::tests::add_quit_test_window;
use super::sizing::CONFIGURE_SETTLE_TIME;
use super::*;

#[test]
fn initial_launch_failures_write_one_diagnostic_without_tracing() {
    for (failure, expected) in [
        (
            LaunchFailure::NotStarted("Window creation failed".into()),
            "term41: failed to open initial window: Window creation failed\n",
        ),
        (
            LaunchFailure::PossiblyStarted("Timed out during session setup".into()),
            "term41: failed to open initial window: The requested process may have run. Check its \
             effects before retrying: Timed out during session setup\n",
        ),
    ] {
        let mut diagnostic = Vec::new();
        report_initial_launch_failure(&mut diagnostic, failure);
        assert_eq!(diagnostic, expected.as_bytes());
    }
}

#[test]
fn closing_the_last_window_preserves_an_on_time_local_launch() {
    let (events, _) = mpsc::channel();
    let now = Instant::now();
    let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
    let source = add_quit_test_window(&mut app, 1);
    let requester = app.window_table.windows[&source.id]
        .render
        .event_proxy
        .clone();
    let task = PreparationDeadline::new(now + LOCAL_PREPARATION_TIMEOUT);
    let cancellation = task.cancellation.clone();
    app.launch
        .preparing_local_windows
        .insert(0, LocalWindowPreparation { requester, task });

    app.close_window(source.id, Ok(()));
    app.advance_quit();
    app.expire_local_window_preparations(now);
    assert!(!app.windows_finished());
    assert!(!cancellation.canceled.load(Ordering::Acquire));
    assert!(matches!(
        app.finish_local_preparation(0, now),
        Some(WindowRequester::Local(proxy)) if proxy.address == source
    ));
    assert!(app.finish_local_preparation(0, now).is_none());
}

#[test]
fn an_expired_local_launch_releases_shutdown_and_discards_queued_results() {
    let (events, replies) = mpsc::channel();
    let now = Instant::now();
    let mut app = AppHost::new(WindowEventSender::Headless(events.clone()), None, None, now);
    let source = add_quit_test_window(&mut app, 1);
    let requester = app.window_table.windows[&source.id]
        .render
        .event_proxy
        .clone();
    let task = PreparationDeadline::new(now);
    let cancellation = task.cancellation.clone();
    app.launch
        .preparing_local_windows
        .insert(0, LocalWindowPreparation { requester, task });
    app.close_window(source.id, Ok(()));
    assert!(!app.windows_finished());

    app.expire_local_window_preparations(now);
    assert!(app.windows_finished());
    assert!(cancellation.canceled.load(Ordering::Acquire));
    assert!(app.finish_local_preparation(0, now).is_none());
    assert_eq!(app.exit_status, ExitCode::FAILURE);
    assert!(replies.try_recv().is_err());
}

#[test]
fn an_expired_broker_preparation_keeps_its_worker_slot_until_it_exits() {
    let now = Instant::now();
    let (events, _) = mpsc::channel();
    let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
    let workers = app.launch.broker_preparation_workers.clone();
    let limit = MAX_BROKER_PREPARATION_WORKERS;
    let _other_workers: Vec<_> = (1..limit)
        .map(|_| workers.try_acquire_owned().unwrap())
        .collect();
    let lifetime = workers.try_acquire_owned().unwrap();
    let deadline = now + LOCAL_PREPARATION_TIMEOUT;
    let id = LaunchId::with_deadline(deadline);
    let task = PreparationDeadline::new(deadline);
    let (events, replies) = mpsc::channel();
    let (started, running) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    start_window_preparation(
        WindowPreparationRequest::Broker {
            id,
            launch: ShellLaunch {
                cwd: None,
                environment: Vec::new(),
                umask: None,
            },
        },
        now,
        task.cancellation.clone(),
        lifetime,
        WindowEventSender::Headless(events),
        Some(PreparationPause {
            started,
            release: blocked,
        }),
    )
    .unwrap();
    app.launch.preparing_launches.insert(id, task);
    running.recv_timeout(timeout).unwrap();

    app.launch
        .expire_forwarded_windows(app.server.as_ref(), deadline);
    assert!(app.launch.preparing_launches.is_empty());
    assert_eq!(app.launch.next_deadline(), None);
    assert!(workers.try_acquire_owned().is_none());

    release.send(()).unwrap();
    assert!(matches!(
        replies.recv_timeout(timeout),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(workers.try_acquire_owned().is_some());
}

#[test]
fn local_failure_diagnostic_survives_reuse_of_the_requesting_window_id() {
    let (events, _) = mpsc::channel();
    let now = Instant::now();
    let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
    let source = add_quit_test_window(&mut app, 1);
    let address = WindowAddress {
        generation: 2,
        ..source
    };
    app.window_table
        .get_mut(source)
        .unwrap()
        .render
        .event_proxy
        .address = address;
    let mut diagnostic = Vec::new();

    app.report_local_window_failure(
        source,
        "Could not open window: test error".into(),
        &mut diagnostic,
    );

    assert_eq!(diagnostic, b"term41: Could not open window: test error\n");
    assert_eq!(app.exit_status, ExitCode::FAILURE);
    assert!(
        app.window_table.windows[&address.id]
            .render
            .input_state
            .lock()
            .toast
            .is_none()
    );
}

#[test]
fn buffered_focus_cannot_override_newer_native_focus() {
    let (events, _) = mpsc::channel();
    let mut app = AppHost::new(
        WindowEventSender::Headless(events),
        None,
        None,
        Instant::now(),
    );
    let pending = WindowId::from(1);
    let active = WindowId::from(2);
    app.window_table.focus_serial = 2;
    app.window_table.last_focused = Some(active);
    let mut buffered = StartupInput::default();
    for focused in [true, false] {
        buffered.record(
            CapturedWindowEvent::capture(WindowEvent::Focused(focused), |_| None),
            true,
        );
    }

    assert!(
        !app.window_table
            .reconcile_startup_focus(pending, 1, false, &buffered)
    );
    assert_eq!(app.window_table.last_focused, Some(active));

    assert!(
        !app.window_table
            .reconcile_startup_focus(pending, 2, false, &buffered)
    );
    assert_eq!(app.window_table.last_focused, Some(pending));
}

#[test]
fn buffered_input_replays_each_lock_key_snapshot() {
    use terminal41::KittyKeys;
    #[cfg(test)]
    use winit::event::Ime;

    let (mut host, _) = crate::window_host::headless_host();
    let buffered = [
        CapturedWindowEvent::capture(WindowEvent::Focused(true), |_| Some(KittyKeys::CAPS_LOCK)),
        CapturedWindowEvent::capture(WindowEvent::Ime(Ime::Enabled), |_| {
            Some(KittyKeys::NUM_LOCK)
        }),
        CapturedWindowEvent::capture(WindowEvent::ModifiersChanged(Default::default()), |_| {
            panic!("modifier events do not sample native locks")
        }),
        CapturedWindowEvent::capture(
            WindowEvent::Ime(Ime::Disabled),
            |_| Some(KittyKeys::empty()),
        ),
    ];
    host.set_lock_keys(KittyKeys::CAPS_LOCK | KittyKeys::NUM_LOCK);
    let expected = [
        KittyKeys::CAPS_LOCK,
        KittyKeys::NUM_LOCK,
        KittyKeys::NUM_LOCK,
        KittyKeys::empty(),
    ];
    for (event, keys) in buffered.into_iter().zip(expected) {
        event.deliver(&mut host, false);
        assert_eq!(host.lock_keys(), keys);
    }
}

#[test]
fn startup_keeps_latest_window_state_and_drops_user_input() {
    use winit::dpi::PhysicalPosition;
    use winit::event::DeviceId;
    use winit::event::ElementState;
    use winit::event::MouseButton;
    use winit::event::MouseScrollDelta;
    use winit::event::TouchPhase;
    use winit::keyboard::ModifiersState;

    let device_id = DeviceId::dummy();
    let mut input = StartupInput::default();
    let record = |input: &mut StartupInput, event, track_layout| {
        input.record(CapturedWindowEvent::capture(event, |_| None), track_layout);
    };

    record(&mut input, WindowEvent::Focused(true), false);
    record(
        &mut input,
        WindowEvent::Resized(PhysicalSize::new(640, 480)),
        false,
    );
    record(
        &mut input,
        WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(10.0, 20.0),
        },
        false,
    );
    record(
        &mut input,
        WindowEvent::ModifiersChanged(ModifiersState::CONTROL.into()),
        true,
    );
    record(
        &mut input,
        WindowEvent::MouseInput {
            device_id,
            state: ElementState::Pressed,
            button: MouseButton::Left,
        },
        true,
    );
    record(
        &mut input,
        WindowEvent::MouseWheel {
            device_id,
            delta: MouseScrollDelta::LineDelta(0.0, 1.0),
            phase: TouchPhase::Moved,
        },
        true,
    );
    record(
        &mut input,
        WindowEvent::Ime(Ime::Preedit("nihon".into(), None)),
        true,
    );
    assert_eq!(input.canceled_preedit_active, Some(true));
    record(
        &mut input,
        WindowEvent::Ime(Ime::Preedit(String::new(), None)),
        true,
    );
    assert_eq!(input.canceled_preedit_active, Some(false));
    record(&mut input, WindowEvent::Ime(Ime::Commit("x".into())), true);
    assert_eq!(input.canceled_preedit_active, None);
    record(
        &mut input,
        WindowEvent::Ime(Ime::Preedit("open".into(), None)),
        true,
    );
    assert_eq!(input.canceled_preedit_active, Some(true));
    record(&mut input, WindowEvent::Focused(false), true);
    let latest_size = PhysicalSize::new(960, 720);
    record(&mut input, WindowEvent::Resized(latest_size), true);
    record(
        &mut input,
        WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(30.0, 40.0),
        },
        true,
    );

    assert!(input.received_focus);
    // Focused(false) clears any previously cached ModifiersChanged so a later
    // Focused(true) cannot resurrect stale modifiers.
    assert_eq!(input.events.len(), 3);
    assert!(matches!(input.events[0].event, WindowEvent::Focused(false)));
    assert!(matches!(
        input.events[1].event,
        WindowEvent::Resized(size) if size == latest_size
    ));
    assert!(matches!(
        input.events[2].event,
        WindowEvent::CursorMoved { position, .. } if position == PhysicalPosition::new(30.0, 40.0)
    ));
    record(&mut input, WindowEvent::Focused(true), true);
    assert!(
        !input
            .events
            .iter()
            .any(|event| matches!(event.event, WindowEvent::ModifiersChanged(_)))
    );
}

#[test]
fn startup_click_cannot_activate_the_newly_visible_close_button() {
    use winit::dpi::PhysicalPosition;
    use winit::event::DeviceId;
    use winit::event::ElementState;
    use winit::event::MouseButton;

    let (mut host, _) = crate::window_host::headless_host();
    host.startup.launch_presented = false;
    host.set_test_cell_metrics(8, 16, 0);
    host.session.splits.add_single_tab(
        crate::window_host::TabId(1),
        crate::window_host::ViewId(1),
        None,
    );
    let layout = renderer41::build_tab_bar_layout(1, host.metrics.window_size.0 as f32, 8.0);
    let close = layout.buttons[2];
    let position = PhysicalPosition::new(f64::from(close.x + close.width / 2.0), 8.0);
    let device_id = DeviceId::dummy();
    let click = |state| WindowEvent::MouseInput {
        device_id,
        state,
        button: MouseButton::Left,
    };

    for event in [
        WindowEvent::CursorMoved {
            device_id,
            position,
        },
        click(ElementState::Pressed),
        click(ElementState::Released),
    ] {
        CapturedWindowEvent::capture(event, |_| None).deliver(&mut host, false);
    }
    assert!(host.mouse.position_known);
    assert_eq!(host.mouse_pos(), (position.x, position.y));
    assert!(!host.session.should_exit);

    host.mark_launch_presented();
    CapturedWindowEvent::capture(click(ElementState::Pressed), |_| None).deliver(&mut host, false);
    assert!(host.session.should_exit);
}

#[test]
fn native_quit_releases_blocked_preparation_and_the_worker_discards_its_result() {
    let (events, replies) = mpsc::channel();
    let requester = WindowProxy::headless(events.clone());
    let now = Instant::now();
    let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
    let (release, blocked) = mpsc::channel();
    let (started, running) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    app.launch.local_preparation_pause = Some(PreparationPause {
        started,
        release: blocked,
    });
    app.prepare_local_window_launch(requester, session::SessionLaunch::default());
    running.recv_timeout(timeout).unwrap();
    let cancellation = app.launch.preparing_local_windows[&0]
        .task
        .cancellation
        .clone();
    let deadline = now + LOCAL_PREPARATION_TIMEOUT;
    app.launch.preparing_launches.insert(
        LaunchId::with_deadline(deadline),
        PreparationDeadline::new(deadline),
    );

    app.quit.request();
    app.advance_quit();
    assert!(matches!(app.quit, quit::Quit::Finishing));
    assert!(app.launch.preparing_launches.is_empty());
    assert!(app.windows_finished());
    assert!(app.launch.local_preparation_workers.has_active());
    assert!(cancellation.canceled.load(Ordering::Acquire));
    assert!(app.finish_local_preparation(0, now).is_none());
    drop(app);
    release.send(()).unwrap();
    assert!(matches!(
        replies.recv_timeout(timeout),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn a_launch_waits_for_a_first_frame_and_consumes_presentation_once() {
    let (mut window, _) = crate::window_host::headless_host();
    window.startup.launch_presented = false;
    let address = window.render.event_proxy.address;
    let now = Instant::now();
    window.startup.software_only = true;
    window.startup.present_failures = 1;
    assert_eq!(window.launch_presentation_failure(), None);
    window.startup.present_failures = crate::window_host::MAX_PRESENT_FAILURES;
    assert!(window.launch_presentation_failure().is_some());
    window.startup.launch_presented = true;
    assert_eq!(window.launch_presentation_failure(), None);

    window.startup.launch_presented = false;
    window.startup.software_only = false;
    assert_eq!(window.launch_presentation_failure(), None);
    #[cfg(feature = "hardware-accelerated")]
    {
        window.gpu = crate::window_host::gpu::GpuState::Preparing {
            startup_background: None,
        };
        assert!(
            window
                .handle_message(WindowMessage::GpuPrepared(None))
                .is_err()
        );
    }

    let mut app = AppHost::new(window.render.event_proxy.event_sender(), None, None, now);
    let source = add_quit_test_window(&mut app, 1);
    let requester = app.window_table.windows[&source.id]
        .render
        .event_proxy
        .clone();
    app.window_table.windows.insert(address.id, window);
    app.launch.pending_presentations.insert(
        address,
        PendingPresentation::Requested(WindowRequester::Local(requester)),
    );
    app.window_presented(address);
    app.window_presented(address);
    app.close_window(address.id, Ok(()));
    assert!(app.launch.pending_presentations.is_empty());
    assert!(
        app.window_table.windows[&source.id]
            .render
            .input_state
            .lock()
            .toast
            .is_none()
    );
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn software_restoration_failure_is_reported_after_the_first_frame() {
    let (mut window, _) = crate::window_host::headless_host();
    let address = window.render.event_proxy.address;
    let mut app = AppHost::new(
        window.render.event_proxy.event_sender(),
        None,
        None,
        Instant::now(),
    );
    app.launch
        .pending_presentations
        .insert(address, PendingPresentation::Initial);
    window.startup.launch_presented = true;
    app.window_presented(address);
    let commands = Arc::new(crate::renderer::hardware::GpuCommandQueue::new());
    window.gpu = crate::window_host::gpu::GpuState::test_active(
        commands,
        Arc::new(term41::RenderWake::default()),
    );
    let result = window.handle_message(WindowMessage::GpuLost(None));
    app.window_table.windows.insert(address.id, window);
    app.close_window(address.id, result);

    assert_eq!(app.exit_status, ExitCode::FAILURE);
    assert_eq!(
        app.window_failure_diagnostic,
        Some("software: cannot restore a drawing surface")
    );
}

#[test]
fn failure_before_the_first_frame_uses_the_launch_reply() {
    let (window, _) = crate::window_host::headless_host();
    let address = window.render.event_proxy.address;
    let proxy = window.render.event_proxy.clone();
    let mut app = AppHost::new(proxy.event_sender(), None, None, Instant::now());
    let source = add_quit_test_window(&mut app, 1);
    let requester = app.window_table.windows[&source.id]
        .render
        .event_proxy
        .clone();
    app.window_table.windows.insert(address.id, window);
    app.launch.pending_presentations.insert(
        address,
        PendingPresentation::Requested(WindowRequester::Local(requester)),
    );
    app.close_window(
        address.id,
        Err("software: could not present the first frame"),
    );

    assert_eq!(app.exit_status, ExitCode::FAILURE);
    assert!(app.window_failure_diagnostic.is_none());
    assert!(
        app.window_table.windows[&source.id]
            .render
            .input_state
            .lock()
            .toast
            .as_ref()
            .unwrap()
            .text
            .contains("software: could not present the first frame")
    );
}

#[test]
fn a_late_first_frame_does_not_complete_the_expired_request_or_close_the_window() {
    let (window, _) = crate::window_host::headless_host();
    let address = window.render.event_proxy.address;
    let proxy = window.render.event_proxy.event_sender();
    let before = Instant::now();
    let deadline = before + Duration::from_secs(1);
    let launch = LaunchId::with_deadline(deadline);
    let mut app = AppHost::new(proxy, None, None, before);
    app.window_table.windows.insert(address.id, window);
    app.launch.pending_presentations.insert(
        address,
        PendingPresentation::Requested(WindowRequester::Broker(launch)),
    );

    app.launch
        .expire_forwarded_windows(app.server.as_ref(), before);
    assert_eq!(app.launch.next_deadline(), Some(deadline));
    app.launch
        .expire_forwarded_windows(app.server.as_ref(), deadline);
    assert!(matches!(
        app.launch.pending_presentations.get(&address),
        Some(PendingPresentation::ExpiredBroker)
    ));
    assert_eq!(app.launch.next_deadline(), None);
    app.window_presented(address);
    assert!(app.window_table.windows.contains_key(&address.id));
    assert!(app.launch.pending_presentations.is_empty());
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn a_renderer_failure_after_forwarded_launch_expiry_uses_the_window_diagnostic() {
    let (window, _) = crate::window_host::headless_host();
    let address = window.render.event_proxy.address;
    let deadline = Instant::now();
    let mut app = AppHost::new(
        window.render.event_proxy.event_sender(),
        None,
        None,
        deadline,
    );
    app.window_table.windows.insert(address.id, window);
    app.window_table.running_gpu_presenters.insert(address);
    app.launch.pending_presentations.insert(
        address,
        PendingPresentation::Requested(WindowRequester::Broker(LaunchId::with_deadline(deadline))),
    );

    app.launch
        .expire_forwarded_windows(app.server.as_ref(), deadline);
    app.gpu_presenter_stopped(address, Err("gpu presenter stopped before its first frame"));

    assert!(app.launch.pending_presentations.is_empty());
    assert!(!app.window_table.windows.contains_key(&address.id));
    assert_eq!(app.exit_status, ExitCode::FAILURE);
    assert_eq!(
        app.window_failure_diagnostic,
        Some("gpu presenter stopped before its first frame")
    );
}

#[test]
fn dismissing_the_initial_window_during_setup_only_fails_an_explicit_command() {
    let now = Instant::now();
    let address = WindowAddress {
        id: WindowId::dummy(),
        generation: 0,
    };
    for spawning in [false, true] {
        for (command, expected) in [
            (None, ExitCode::SUCCESS),
            (
                Some(LaunchCommand::Argv(vec!["command".into()])),
                ExitCode::FAILURE,
            ),
            #[cfg(windows)]
            (
                Some(LaunchCommand::Cmd("echo dedicated".into())),
                ExitCode::FAILURE,
            ),
        ] {
            let launch = InitialLaunch {
                cwd: None,
                explicit_directory: false,
                command,
                environment: Some(vec![]),
                umask: None,
            };
            let (events, _) = mpsc::channel();
            let mut app =
                AppHost::new(WindowEventSender::Headless(events), None, Some(launch), now);
            assert!(app.launch.initial_launch.take().is_some());
            let setup = SessionSetup::new(address, None, now);
            let spawn = setup.start.spawn.clone();
            let phase = if spawning {
                WindowLaunchPhase::StartingSession(setup)
            } else {
                WindowLaunchPhase::Configuring(Box::new(test_configuration(now)))
            };
            let notice = app.launch.cancel_window_launch(None, &phase);
            app.apply_launch_notice(notice);
            assert_eq!(app.exit_status, expected);
            assert_eq!(
                spawn
                    .check_running(now + LOCAL_SESSION_SETUP_TIMEOUT)
                    .is_err(),
                spawning
            );
        }
    }
}

pub(super) fn test_configuration(now: Instant) -> WindowConfiguration {
    let prepared = prepare_window(
        None,
        WindowStart::Transfer {
            id: TabId(1),
            position: None,
        },
        None,
        None,
        wallpaper_test_events(),
    );
    WindowConfiguration::new(prepared, ConfigureWait::Ready, 1.0, now)
}

fn wallpaper_test_events() -> WindowEventSender {
    WindowEventSender::Headless(mpsc::channel().0)
}

#[test]
fn reconciling_session_config_resets_the_previous_fixed_dpi() {
    let mut prepared = test_configuration(Instant::now()).prepared.window;
    let mut config = prepared.config.clone();
    Arc::make_mut(&mut config).dpi_scale = Some(1.0);
    prepared.reconcile_window_config(config.clone(), 1.25);
    let base_pitch = (
        prepared.font_system.cell_width(),
        prepared.font_system.cell_height(),
    );

    Arc::make_mut(&mut config).dpi_scale = Some(2.0);
    prepared.reconcile_window_config(config.clone(), 1.25);
    assert_ne!(
        (
            prepared.font_system.cell_width(),
            prepared.font_system.cell_height()
        ),
        base_pitch,
    );

    Arc::make_mut(&mut config).dpi_scale = Some(1.0);
    prepared.reconcile_window_config(config, 1.25);
    assert_eq!(
        (
            prepared.font_system.cell_width(),
            prepared.font_system.cell_height()
        ),
        base_pitch,
    );
}

#[test]
fn configure_settle_time_is_capped_and_a_forwarded_deadline_can_wake_it_earlier() {
    let now = Instant::now();
    let mut config = test_configuration(now);
    config.extend_settle_time(now);
    assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);

    config.extend_settle_time(now + Duration::from_millis(25));
    assert_eq!(config.settle_at, now + Duration::from_millis(75));
    config.extend_settle_time(now + Duration::from_millis(225));
    let settle_by = now + Duration::from_millis(250);
    assert_eq!(config.settle_at, settle_by);

    let phase = WindowLaunchPhase::Configuring(Box::new(config));
    let forwarded = now + Duration::from_millis(200);
    let requester = WindowRequester::Broker(LaunchId::with_deadline(forwarded));
    assert_eq!(phase.next_deadline(None), settle_by);
    assert_eq!(phase.next_deadline(Some(&requester)), forwarded);
}

#[test]
fn session_setup_uses_a_fresh_local_deadline_and_keeps_the_forwarded_deadline() {
    let started = Instant::now();
    let prepared = started + LOCAL_PREPARATION_TIMEOUT - Duration::from_millis(1);
    let address = WindowAddress {
        id: WindowId::dummy(),
        generation: 0,
    };
    let setup = SessionSetup::new(address, None, prepared);
    assert!(!setup.expired(started + LOCAL_PREPARATION_TIMEOUT));
    assert!(setup.expired(prepared + LOCAL_SESSION_SETUP_TIMEOUT));

    let forwarded_deadline = prepared + Duration::from_millis(10);
    let forwarded = LaunchId::with_deadline(forwarded_deadline);
    let setup = SessionSetup::new(address, Some(forwarded), prepared);
    assert!(!setup.expired(prepared));
    assert!(setup.expired(forwarded_deadline));
}

#[test]
fn local_session_timeout_cancels_the_worker_and_reports_the_possible_start() {
    let (events, _) = mpsc::channel();
    let now = Instant::now();
    let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
    let source = add_quit_test_window(&mut app, 1);
    let requester = app.window_table.windows[&source.id]
        .render
        .event_proxy
        .clone();
    let setup = SessionSetup::new(requester.address, None, now);
    let deadline = setup.start.deadline;
    setup.start.spawn.begin(deadline).unwrap();
    let notice = pending::finish_expired_session(
        app.server.as_ref(),
        &setup,
        Some(&WindowRequester::Local(requester)),
        deadline,
    );
    app.apply_launch_notice(notice);
    assert!(setup.start.spawn.check_running(deadline).is_err());
    {
        let input = app.window_table.windows[&source.id]
            .render
            .input_state
            .lock();
        let message = &input.toast.as_ref().unwrap().text;
        assert!(message.contains("shell may have started"));
        assert!(message.contains("Timed out during session setup"));
    }
    assert_eq!(app.exit_status, ExitCode::SUCCESS);
    let notice = pending::finish_expired_session(app.server.as_ref(), &setup, None, deadline);
    app.apply_launch_notice(notice);
    assert_eq!(app.exit_status, ExitCode::FAILURE);
}

#[test]
fn a_session_worker_queued_past_the_setup_deadline_never_spawns() {
    let (events, replies) = mpsc::channel();
    let (spawned, entered) = mpsc::channel();
    let address = WindowAddress {
        id: WindowId::dummy(),
        generation: 0,
    };
    start_session_worker(
        &SessionSetup {
            address,
            start: SessionSpawnGuard::new(Instant::now()),
        },
        WindowEventSender::Headless(events),
        Arc::new(runtime41::BoundedSlots::new(1))
            .try_acquire_owned()
            .unwrap(),
        move |_, _| {
            spawned.send(()).unwrap();
            Err(LaunchFailure::NotStarted("test worker".into()))
        },
    )
    .unwrap();
    assert_eq!(
        entered.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn an_expired_forwarded_session_keeps_its_worker_slot_until_exit() {
    let (events, replies) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (started, running) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    let now = Instant::now();
    let launch = LaunchId::with_deadline(now + timeout);
    let mut app = AppHost::new(WindowEventSender::Headless(events.clone()), None, None, now);
    let workers = app.launch.forwarded_session_workers.clone();
    let _other_slots: Vec<_> = (1..MAX_SESSION_WORKERS_PER_ORIGIN)
        .map(|_| workers.try_acquire_owned().unwrap())
        .collect();
    let setup = SessionSetup::new(
        WindowAddress {
            id: WindowId::dummy(),
            generation: 0,
        },
        Some(launch),
        now,
    );
    start_session_worker(
        &setup,
        WindowEventSender::Headless(events),
        workers.try_acquire_owned().unwrap(),
        move |_, _| {
            started.send(()).unwrap();
            blocked.recv_timeout(timeout).unwrap();
            Err(LaunchFailure::NotStarted("late session result".into()))
        },
    )
    .unwrap();
    running.recv_timeout(timeout).unwrap();
    let notice = pending::finish_expired_session(
        app.server.as_ref(),
        &setup,
        Some(&WindowRequester::Broker(launch)),
        launch.deadline,
    );
    app.apply_launch_notice(notice);
    assert!(setup.start.spawn.check_running(launch.deadline).is_err());
    assert!(workers.try_acquire_owned().is_none());
    assert!(
        app.launch
            .begin_session_setup(app.server.as_ref(), None)
            .ok()
            .flatten()
            .is_some()
    );
    release.send(()).unwrap();
    drop(app);
    assert!(matches!(
        replies.recv_timeout(timeout),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    let deadline = Instant::now() + timeout;
    while workers.try_acquire_owned().is_none() {
        assert!(
            Instant::now() < deadline,
            "expired worker did not release its slot"
        );
        thread::yield_now();
    }
    assert!(workers.try_acquire_owned().is_some());
}

#[cfg(unix)]
#[test]
fn a_blocked_session_worker_does_not_hold_input_in_another_window() {
    use crate::window_host::headless_host;
    use crate::window_host::read_pty_until;
    use crate::window_host::test_pty;

    let (mut open_window, _) = headless_host();
    let id = crate::window_host::ViewId(1);
    let (endpoint, mut reader) = test_pty(
        id,
        terminal41::test_support::TestTerm::new_80x24().inner,
        "stty raw -echo; printf ready; exec cat",
    );
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    open_window.input.endpoints.insert(id, endpoint);
    open_window.input.active_tab = Some(id);
    let address = WindowAddress {
        generation: 1,
        ..open_window.render.event_proxy.address
    };
    let (release, blocked) = mpsc::channel();
    let (started, running) = mpsc::channel();
    let (events, replies) = mpsc::channel();
    let setup = SessionSetup::new(address, None, Instant::now());
    start_session_worker(
        &setup,
        WindowEventSender::Headless(events),
        Arc::new(runtime41::BoundedSlots::new(1))
            .try_acquire_owned()
            .unwrap(),
        move |_, _| {
            started.send(()).unwrap();
            blocked.recv_timeout(timeout).unwrap();
            Err(LaunchFailure::NotStarted("injected PTY failure".into()))
        },
    )
    .unwrap();
    running.recv_timeout(timeout).unwrap();
    crate::window_host::handle_ime_commit(&mut open_window, "x");
    assert_eq!(read_pty_until(&mut reader, b"x", timeout), b"x");
    assert!(matches!(replies.try_recv(), Err(mpsc::TryRecvError::Empty)));
    release.send(()).unwrap();
    assert!(matches!(
        replies.recv_timeout(timeout).unwrap(),
        AppEvent::SessionPrepared(result_address, Err(LaunchFailure::NotStarted(_))) if result_address == address
    ));
}

#[test]
fn software_surface_failure_reports_whether_the_child_started() {
    let fail = || Err("injected presenter failure".to_owned());
    assert!(
        matches!(check_launch_surface(fail(), false, false), Err(LaunchFailure::NotStarted(message)) if message.contains("presenter"))
    );
    assert!(
        matches!(check_launch_surface(fail(), false, true), Err(LaunchFailure::PossiblyStarted(message)) if message.contains("presenter"))
    );
    assert!(check_launch_surface(fail(), true, false).is_ok());
}

#[test]
fn initial_shell_launch_can_be_forwarded_with_its_launch_context() {
    let cwd = PathBuf::from("two words");
    let environment = vec![("LAUNCH_TEST".into(), "value".into())];
    let launch = InitialLaunch {
        cwd: Some(cwd.clone()),
        explicit_directory: false,
        command: None,
        environment: Some(environment.clone()),
        umask: Some(0o077),
    };
    let request = launch
        .broker_request()
        .expect("shell launches use election");
    assert_eq!(request.cwd, Some(cwd.as_os_str()));
    assert_eq!(request.environment, Some(environment.as_slice()));
    assert_eq!(request.umask, Some(0o077));

    let forwarded = prepare_forwarded_window(
        ShellLaunch {
            cwd: request.cwd.map(OsString::from),
            environment: request.environment.unwrap().to_vec(),
            umask: request.umask,
        },
        wallpaper_test_events(),
    );
    assert_eq!(forwarded.window.cwd.as_deref(), Some(cwd.as_path()));
    assert_eq!(forwarded.window.umask, Some(0o077));
    assert!(matches!(forwarded.start, WindowStart::Shell));

    let prepared = prepare_initial_window(launch, wallpaper_test_events());
    assert_eq!(prepared.window.cwd.as_deref(), Some(cwd.as_path()));
    assert!(matches!(prepared.start, WindowStart::Shell));
}

#[test]
fn explicit_argv_skips_election_and_preserves_empty_and_quoted_arguments() {
    let argv = ["cmd.exe", "/C", r#"type "two words""#, ""].map(OsString::from);
    let launch = InitialLaunch {
        cwd: None,
        explicit_directory: false,
        command: Some(LaunchCommand::Argv(argv.to_vec())),
        environment: Some(Vec::new()),
        umask: None,
    };
    assert!(launch.broker_request().is_none());
    let prepared = prepare_initial_window(launch, wallpaper_test_events());
    assert!(
        matches!(prepared.start, WindowStart::Command(LaunchCommand::Argv(initial)) if initial == argv)
    );
}

#[cfg(windows)]
#[test]
fn dedicated_cmd_skips_election_and_preserves_its_command_string() {
    let command = r#"".\copy file.cmd" "source file.txt""#;
    let launch = InitialLaunch {
        cwd: None,
        explicit_directory: false,
        command: Some(LaunchCommand::Cmd(command.into())),
        environment: Some(Vec::new()),
        umask: None,
    };
    assert!(launch.broker_request().is_none());
    let prepared = prepare_initial_window(launch, wallpaper_test_events());
    assert!(
        matches!(prepared.start, WindowStart::Command(LaunchCommand::Cmd(raw)) if raw == command)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn child_environment_keeps_the_wayland_display_but_not_the_inherited_socket() {
    let prepared = prepare_forwarded_window(
        ShellLaunch {
            cwd: None,
            environment: vec![
                ("WAYLAND_SOCKET".into(), "42".into()),
                ("WAYLAND_DISPLAY".into(), "wayland-2".into()),
            ],
            umask: None,
        },
        wallpaper_test_events(),
    );
    assert_eq!(
        prepared.window.environment.unwrap().as_ref(),
        &[(
            OsString::from("WAYLAND_DISPLAY"),
            OsString::from("wayland-2")
        )]
    );
}

#[cfg(unix)]
fn prepare_test_shell(dir: &std::path::Path) -> PreparedWindow {
    use std::os::unix::fs::PermissionsExt;

    let script = dir.join("test-shell");
    std::fs::write(&script, "#!/bin/sh\n: > ready\nexec /bin/cat\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    prepare_forwarded_window(
        ShellLaunch {
            cwd: Some(dir.as_os_str().to_owned()),
            environment: vec![("SHELL".into(), script.into_os_string())],
            umask: None,
        },
        wallpaper_test_events(),
    )
}

#[cfg(unix)]
#[test]
fn canceling_an_entered_session_worker_prevents_the_shell_from_creating_a_marker() {
    let dir = tempfile::tempdir().unwrap();
    let prepared = prepare_test_shell(dir.path());
    let (events, replies) = mpsc::channel();
    let (entered, running) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    let now = Instant::now();
    let setup = SessionSetup::new(
        WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        },
        None,
        now,
    );
    let events = WindowEventSender::Headless(events);
    start_session_worker(
        &setup,
        events.clone(),
        Arc::new(runtime41::BoundedSlots::new(1))
            .try_acquire_owned()
            .unwrap(),
        move |spawn, deadline| {
            entered.send(()).unwrap();
            resume.recv_timeout(timeout).unwrap();
            let result = spawn_prepared_session(
                prepared,
                PhysicalSize::new(800, 600),
                (80, 24),
                events,
                spawn,
                deadline,
            );
            finished
                .send(result.as_ref().err().map(io::Error::kind))
                .unwrap();
            result.map(Box::new).map_err(LaunchFailure::from_pty_error)
        },
    )
    .unwrap();
    let phase = WindowLaunchPhase::StartingSession(setup);
    let mut app = AppHost::new(wallpaper_test_events(), None, None, now);
    running.recv_timeout(timeout).unwrap();
    let notice = app.launch.cancel_window_launch(None, &phase);
    app.apply_launch_notice(notice);
    release.send(()).unwrap();
    assert_eq!(
        result.recv_timeout(timeout).unwrap(),
        Some(io::ErrorKind::Interrupted)
    );
    assert!(matches!(
        replies.recv_timeout(timeout),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(!dir.path().join("ready").exists());
}

#[cfg(unix)]
fn running_test_shell() -> (
    tempfile::TempDir,
    PreparedWindow,
    StartingShell,
    mpsc::Receiver<AppEvent>,
) {
    let dir = tempfile::tempdir().unwrap();
    let prepared = prepare_test_shell(dir.path());
    let (events, replies) = mpsc::channel();
    let deadline = Instant::now() + Duration::from_secs(5);
    let shell = start_shell(
        &prepared.window,
        deadline,
        WindowEventSender::Headless(events),
        Arc::new(runtime41::BoundedSlots::new(1))
            .try_acquire_owned()
            .unwrap(),
    )
    .unwrap();
    while !dir.path().join("ready").exists() {
        assert!(Instant::now() < deadline, "shell did not start");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(replies.try_recv(), Err(mpsc::TryRecvError::Empty)));
    (dir, prepared, shell, replies)
}

#[cfg(unix)]
#[test]
fn closing_a_configuring_window_releases_the_shell_without_publishing_it() {
    let (_dir, prepared, shell, replies) = running_test_shell();
    let now = Instant::now();
    let mut config = WindowConfiguration::new(prepared, ConfigureWait::Ready, 1.0, now);
    config.shell = Some(shell);
    let phase = WindowLaunchPhase::Configuring(Box::new(config));
    let (events, _) = mpsc::channel();
    let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
    let source = add_quit_test_window(&mut app, 1);
    let requester = WindowRequester::Local(
        app.window_table.windows[&source.id]
            .render
            .event_proxy
            .clone(),
    );
    let notice = app.launch.cancel_window_launch(Some(&requester), &phase);
    app.apply_launch_notice(notice);
    drop(phase);
    assert!(
        app.window_table.windows[&source.id]
            .render
            .input_state
            .lock()
            .toast
            .as_ref()
            .unwrap()
            .text
            .contains("shell may have started")
    );
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[cfg(unix)]
#[test]
fn shell_runs_before_window_settles_and_receives_the_final_grid() {
    let (_dir, prepared, shell, replies) = running_test_shell();
    let setup = SessionSetup::new(
        WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        },
        None,
        Instant::now(),
    );
    shell
        .settled
        .send(SettledWindow {
            address: setup.address,
            prepared,
            surface_size: PhysicalSize::new(800, 600),
            grid: (103, 37),
        })
        .unwrap();
    let AppEvent::SessionPrepared(address, Ok(spawned)) =
        replies.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected a shell session");
    };
    assert!(address == setup.address);
    let session = spawned.into_single_session().unwrap();
    let tab = session.pane;
    let terminal = session.start_terminal.terminal_for_test().unwrap();
    let viewport = terminal.viewport();
    assert_eq!(viewport.cols, 103);
    assert_eq!(
        terminal41::view::total_rows(terminal.active(), viewport),
        37
    );
    assert!(tab.pty.is_current_geometry(session::pty_geometry(terminal)));
}

#[cfg(unix)]
#[test]
fn shell_starts_on_the_settled_grid_when_it_is_already_available() {
    let dir = tempfile::tempdir().unwrap();
    let mut provisional = prepare_test_shell(dir.path());
    Arc::make_mut(&mut provisional.window.config).dimensions =
        config41::WindowDimensions::default();
    Arc::make_mut(&mut provisional.window.config).status_line = config41::StatusLineMode::Off;
    let mut prepared = prepare_test_shell(dir.path());
    Arc::make_mut(&mut prepared.window.config).status_line = config41::StatusLineMode::Indicator;
    let (cols, rows) = (103, 37);
    let now = Instant::now();
    let setup = SessionSetup::new(
        WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        },
        None,
        now,
    );
    let (settled, window) = mpsc::channel();
    settled
        .send(SettledWindow {
            address: setup.address,
            prepared,
            surface_size: PhysicalSize::new(800, 600),
            grid: (cols, rows),
        })
        .unwrap();
    let (events, replies) = mpsc::channel();
    start_shell_worker(
        &provisional.window,
        &setup.start,
        WindowEventSender::Headless(events),
        Arc::new(runtime41::BoundedSlots::new(1))
            .try_acquire_owned()
            .unwrap(),
        window,
    )
    .unwrap();
    let AppEvent::SessionPrepared(address, Ok(spawned)) =
        replies.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected a shell session");
    };
    assert!(address == setup.address);
    let tab = spawned.into_single_session().unwrap().pane;
    // The first snapshot records the grid at spawn.
    let snapshots = tab.snapshot_output.lock();
    let initial = snapshots.output_buffer();
    assert_eq!((initial.viewport_cols, initial.total_rows), (cols, rows));
    assert_eq!(initial.status_line_row, Some(rows - 1));
}

#[cfg(unix)]
fn wait_for_child_exit(route: &session::SessionRoute) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !route.exited.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "child did not exit");
        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

#[cfg(unix)]
fn spawn_test_session(
    prepared: PreparedWindow,
    grid: (u32, u32),
    events: WindowEventSender,
) -> io::Result<SpawnedSession> {
    spawn_prepared_session(
        prepared,
        PhysicalSize::new(800, 600),
        grid,
        events,
        &session::SessionSpawn::default(),
        Instant::now() + LOCAL_SESSION_SETUP_TIMEOUT,
    )
}

#[cfg(unix)]
fn spawn_test_command(script: &str) -> (session::Session, mpsc::Receiver<AppEvent>) {
    let prepared = prepare_window(
        None,
        WindowStart::Command(LaunchCommand::Argv(vec![
            "/bin/sh".into(),
            "-c".into(),
            script.into(),
        ])),
        None,
        None,
        wallpaper_test_events(),
    );
    prepared
        .window
        .render_thread_handle
        .set(thread::current())
        .unwrap();
    let (send, events) = mpsc::channel();
    let session = spawn_test_session(prepared, (80, 24), WindowEventSender::Headless(send))
        .unwrap()
        .into_single_session()
        .unwrap();
    (session, events)
}

#[cfg(unix)]
#[test]
fn explicit_command_completion_survives_exit_before_endpoint_registration() {
    let (session, events) = spawn_test_command("exit 7");
    let id = session.pane.id;
    wait_for_child_exit(&session.pane.route);
    assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));

    let (mut host, _) = crate::window_host::headless_host();
    host.input.endpoints.insert(id, session.pane);
    session.start_terminal.start().unwrap();

    assert!(matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        AppEvent::Tab(
            tab,
            crate::window_host::TabMessage::LaunchCommandFinished {
                exit: Some(7),
                command: Some(command),
            }
        ) if tab == id && command == r#"/bin/sh -c "exit 7""#
    ));
    assert!(events.try_recv().is_err());
}

#[cfg(unix)]
#[test]
fn explicit_command_completion_reports_signal_after_endpoint_registration() {
    let (session, events) = spawn_test_command("read -r line; kill -TERM \"$$\"");
    let id = session.pane.id;
    let route = session.pane.route.clone();
    let (mut host, _) = crate::window_host::headless_host();
    host.input.endpoints.insert(id, session.pane);
    session.start_terminal.start().unwrap();
    host.input
        .endpoints
        .get_mut(&id)
        .unwrap()
        .writer
        .write(b"\n")
        .unwrap();
    wait_for_child_exit(&route);

    assert!(matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        AppEvent::Tab(
            tab,
            crate::window_host::TabMessage::LaunchCommandFinished {
                exit: None,
                command: Some(command),
            }
        ) if tab == id && command == r#"/bin/sh -c "read -r line; kill -TERM \"$$\"" "#.trim_end()
    ));
    assert!(events.try_recv().is_err());
}

#[cfg(unix)]
#[test]
fn forwarded_sessions_create_files_with_their_requesting_launchers_mask() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    for (umask, mode) in [(0o022, 0o644), (0o077, 0o600)] {
        let command = |path: &std::path::Path| {
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf ok > \"$1\"".into(),
                "sh".into(),
                path.as_os_str().to_owned(),
            ]
        };
        let forwarded_name = format!("forwarded-{umask:o}");
        let forwarded_path = dir.path().join(&forwarded_name);
        let shell = dir.path().join("test-shell");
        std::fs::write(&shell, format!("#!/bin/sh\nprintf ok > {forwarded_name}\n")).unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
        let prepared = prepare_forwarded_window(
            ShellLaunch {
                cwd: Some(dir.path().as_os_str().to_owned()),
                environment: vec![("SHELL".into(), shell.into_os_string())],
                umask: Some(umask),
            },
            wallpaper_test_events(),
        );
        assert!(!forwarded_path.exists());
        prepared
            .window
            .render_thread_handle
            .set(thread::current())
            .unwrap();
        let (send, _events) = mpsc::channel();
        let send = WindowEventSender::Headless(send);
        let session = spawn_test_session(prepared, (80, 24), send.clone())
            .unwrap()
            .into_single_session()
            .unwrap();
        wait_for_child_exit(&session.pane.route);
        let (mut host, requests) = crate::window_host::headless_host();
        let id = session.pane.id;
        host.input.endpoints.insert(id, session.pane);
        host.input.active_tab = Some(id);
        assert!(crate::window_host::run_local_action(
            &mut host,
            config41::keybindings::Action::OpenWindow,
            id,
        ));
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(launch)) =
            requests.try_recv().unwrap()
        else {
            panic!("expected follow-up window launch");
        };
        // Use a one-shot shell to check the file mode without sending
        // interactive input.
        let follow_up_path = dir.path().join(format!("follow-up-{umask:o}"));
        let task = PreparationDeadline::new(Instant::now() + LOCAL_PREPARATION_TIMEOUT);
        let follow_up = prepare_local_window(
            launch,
            WindowStart::Command(LaunchCommand::Argv(command(&follow_up_path))),
            &task.cancellation,
            wallpaper_test_events(),
        )
        .unwrap();
        follow_up
            .window
            .render_thread_handle
            .set(thread::current())
            .unwrap();
        let follow_up = spawn_test_session(follow_up, (80, 24), send)
            .unwrap()
            .into_single_session()
            .unwrap();
        wait_for_child_exit(&follow_up.pane.route);
        for path in [forwarded_path, follow_up_path] {
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn both_window_startup_paths_use_reloaded_child_settings() {
    use std::os::unix::fs::PermissionsExt;

    const TEST_ROOT: &str = "TERM41_TEST_WINDOW_STARTUP_RELOAD_ROOT";
    let Some(root) = std::env::var_os(TEST_ROOT).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::launch::tests::both_window_startup_paths_use_reloaded_child_settings",
            ])
            .env(TEST_ROOT, root.path())
            .env("XDG_CONFIG_HOME", root.path())
            .env("TMPDIR", root.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let config_dir = root.join("term41");
    std::fs::create_dir(&config_dir).unwrap();
    let config_path = config_dir.join("config.toml");
    std::fs::write(&config_path, "[shell_integration]\nhooks = false\n").unwrap();
    let (changed, changes) = mpsc::channel();
    let (initial, _) = config41::init_config(move |change| {
        let _ = changed.send(change);
    });
    assert!(!initial.shell_integration.hooks);
    assert!(terminal41::iterm_features::term_features(&initial.feature_permissions).contains("Cw"));

    let shell = root.join("bash");
    std::fs::write(
        &shell,
        "#!/bin/sh\nprintf '%s' \"$TERM_FEATURES\" > features\n: > ready\nexec /bin/cat\n",
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let prepare = |name| {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        let prepared = prepare_forwarded_window(
            ShellLaunch {
                cwd: Some(dir.as_os_str().to_owned()),
                environment: vec![("SHELL".into(), shell.clone().into_os_string())],
                umask: None,
            },
            wallpaper_test_events(),
        );
        (dir, prepared)
    };
    let (early_dir, early) = prepare("early");
    let (settled_dir, settled) = prepare("settled");

    let staged = config_dir.join("staged.toml");
    std::fs::write(
        &staged,
        "[shell_integration]\nhooks = true\n[security.clipboard]\nwrite = \
         'deny'\n[security.features]\nmacros = 'all'\n",
    )
    .unwrap();
    std::fs::rename(staged, &config_path).unwrap();
    let reload_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = reload_deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for a settings reload");
        let change = changes.recv_timeout(remaining).unwrap();
        if change.settings_changed {
            break;
        }
    }
    let current = config41::config();
    assert!(current.shell_integration.hooks);
    let features = terminal41::iterm_features::term_features(&current.feature_permissions);
    assert!(!features.contains("Cw"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let wait_for_features = |dir: &std::path::Path| {
        while !dir.join("ready").exists() {
            assert!(Instant::now() < deadline, "shell did not start");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("features")).unwrap(),
            features
        );
    };

    let (events, replies) = mpsc::channel();
    let early_shell = start_shell(
        &early.window,
        deadline,
        WindowEventSender::Headless(events),
        Arc::new(runtime41::BoundedSlots::new(1))
            .try_acquire_owned()
            .unwrap(),
    )
    .unwrap();
    wait_for_features(&early_dir);
    early_shell
        .settled
        .send(SettledWindow {
            address: WindowAddress {
                id: WindowId::dummy(),
                generation: 1,
            },
            prepared: early,
            surface_size: PhysicalSize::new(800, 600),
            grid: (80, 24),
        })
        .unwrap();
    let AppEvent::SessionPrepared(_, Ok(early)) =
        replies.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected an early shell session");
    };
    let settled = spawn_test_session(settled, (80, 24), wallpaper_test_events()).unwrap();
    wait_for_features(&settled_dir);
    for session in [
        early.into_single_session().unwrap(),
        settled.into_single_session().unwrap(),
    ] {
        assert!(session.pane.pty.shell_prompt_token().is_some());
        assert!(
            session
                .start_terminal
                .terminal_for_test()
                .unwrap()
                .macro_feature_enabled()
        );
    }
}

#[test]
fn workspace_window_geometry_overrides_survive_config_reconciliation() {
    let saved = crate::workspace::SavedWindow {
        dimensions: Some((132, 43)),
        fullscreen: true,
        tabs: vec![crate::workspace::SavedTab {
            tree: crate::workspace::SavedSplitNode::Leaf { cwd: None },
            focused_pane: 0,
            zoomed: false,
        }],
        active_tab: 0,
    };
    let plan = crate::workspace::WorkspaceWindowPlan::from_saved(&saved).unwrap();
    let mut prepared = prepare_workspace_window(
        Box::new(plan),
        None,
        None,
        None,
        #[cfg(target_os = "linux")]
        None,
        wallpaper_test_events(),
    );

    let global = Arc::new(config41::Config {
        dimensions: config41::WindowDimensions::new(80, 24).unwrap(),
        fullscreen: false,
        ..config41::Config::default()
    });

    prepared.window.reconcile_config(global.clone());
    assert_eq!(prepared.window.config.dimensions.grid(), (132, 43));
    assert!(prepared.window.config.fullscreen);

    prepared.window.reconcile_window_config(global, 1.0);
    assert_eq!(prepared.window.config.dimensions.grid(), (132, 43));
    assert!(prepared.window.config.fullscreen);
}

#[cfg(target_os = "linux")]
#[test]
fn startup_launch_context_strips_activation_and_wayland_socket_from_environment() {
    let launch = InitialLaunch {
        cwd: Some(PathBuf::from("/work")),
        command: None,
        environment: Some(vec![
            (OsString::from("KEEP"), OsString::from("yes")),
            (OsString::from("WAYLAND_SOCKET"), OsString::from("7")),
            (
                OsString::from("XDG_ACTIVATION_TOKEN"),
                OsString::from("wl-token"),
            ),
            (
                OsString::from("DESKTOP_STARTUP_ID"),
                OsString::from("x11-token"),
            ),
        ]),
        umask: Some(0o022),
        explicit_directory: false,
    };
    let context = prepare_startup_launch_context(&launch);
    assert_eq!(context.cwd, Some(PathBuf::from("/work")));
    assert_eq!(context.umask, Some(0o022));
    assert_eq!(
        context.environment.as_deref(),
        Some([(OsString::from("KEEP"), OsString::from("yes"))].as_slice())
    );
    let activation = context.activation.unwrap();
    assert_eq!(activation.wayland.as_deref(), Some("wl-token"));
    assert_eq!(activation.x11.as_deref(), Some("x11-token"));
}
