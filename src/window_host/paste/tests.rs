#[cfg(unix)]
use terminal41::test_support::TestTerm;
#[cfg(unix)]
use terminal41::view::SearchAction;
#[cfg(unix)]
use winit::event::MouseButton;
#[cfg(unix)]
use winit::keyboard::KeyCode;
#[cfg(unix)]
use winit::keyboard::KeyLocation;
#[cfg(unix)]
use winit::keyboard::NamedKey;
#[cfg(unix)]
use winit::keyboard::PhysicalKey;

#[cfg(unix)]
use super::search::MAX_FIND_PASTE_QUERY_BYTES;
#[cfg(unix)]
use super::submit_guard::RejectedPasteSubmit;
#[cfg(unix)]
use super::terminal::MAX_RAW_PASTE_REVIEW_BYTES;
use super::terminal::RAW_PASTE_REVIEW_IDLE;
use super::terminal::RAW_PASTE_REVIEW_LIFETIME;
use super::*;
#[cfg(unix)]
use crate::app_events::AppEvent;
#[cfg(unix)]
use crate::window_host::PermissionDecision;
use crate::window_host::command_runtime::MAX_EDITOR_PASTE_BYTES;
use crate::window_host::events::expire_local_pastes;
#[cfg(unix)]
use crate::window_host::input::handle_ime_commit;
#[cfg(unix)]
use crate::window_host::input::handle_key_press;
#[cfg(unix)]
use crate::window_host::input::handle_modifiers_changed;
#[cfg(unix)]
use crate::window_host::keyboard::handle_key_release;
#[cfg(unix)]
use crate::window_host::permission_dispatch::settle_permission_modal;
#[cfg(unix)]
use crate::window_host::test_support::HostFixture;
#[cfg(unix)]
use crate::window_host::test_support::PTY_MARKER;
#[cfg(unix)]
use crate::window_host::test_support::headless_host;
#[cfg(unix)]
use crate::window_host::test_support::press_ctrl_c;
#[cfg(unix)]
use crate::window_host::test_support::press_test_key;
#[cfg(unix)]
use crate::window_host::test_support::read_pty_until;
#[cfg(unix)]
use crate::window_host::test_support::ready_echo_pty;
#[cfg(unix)]
use crate::window_host::test_support::reserve_remaining_input;
#[cfg(unix)]
use crate::window_host::test_support::test_pty;
#[cfg(unix)]
use crate::window_host::test_support::write_pty_marker;

#[cfg(unix)]
#[test]
fn rejected_terminal_paste_preserves_pending_shell_history() {
    use crate::window_host::shell_editing::tests::assert_submitted_command_recalled;
    use crate::window_host::shell_editing::tests::endpoint_with_pending_submission;

    let mut endpoint = endpoint_with_pending_submission(ViewId(1), TestTerm::new_80x24());
    let target = endpoint.paste_target(&endpoint.terminal.lock());
    let stale = {
        let mut terminal = endpoint.terminal.lock();
        terminal.with_pane_mut(|pane| pane.modes.bracketed_paste = !target.bracketed());
        let stale = endpoint.paste_target(&terminal);
        terminal.with_pane_mut(|pane| pane.modes.bracketed_paste = target.bracketed());
        stale
    };
    assert_eq!(
        finish_terminal_paste(&mut endpoint, stale, b"later".to_vec(), None),
        Err("Paste canceled because the terminal state changed")
    );
    assert_eq!(
        finish_terminal_paste(&mut endpoint, target, Vec::new(), None),
        Err("Clipboard paste contained no usable text")
    );
    endpoint.writer.begin_deferred_write().unwrap();
    let reservations = reserve_remaining_input(&mut endpoint.writer);
    assert_eq!(
        finish_terminal_paste(&mut endpoint, target, b"later".to_vec(), None),
        Err("Could not paste: terminal input is full or closed; queued input canceled")
    );
    drop(reservations);
    assert_submitted_command_recalled(&mut endpoint);
}

#[test]
fn raw_paste_review_cannot_extend_at_expiry_or_beyond_the_lifetime() {
    let request = Instant::now();
    let mut review = RawPasteReview::new(request);
    review.advance(request + RAW_PASTE_REVIEW_IDLE, 1);
    assert_eq!(review.deadline, request + RAW_PASTE_REVIEW_IDLE);

    let lifetime = request + RAW_PASTE_REVIEW_LIFETIME;
    let mut now = request + RAW_PASTE_REVIEW_IDLE / 2;
    let mut bytes = 0;
    while now < lifetime {
        bytes += 1;
        review.advance(now, bytes);
        assert_eq!(review.deadline, (now + RAW_PASTE_REVIEW_IDLE).min(lifetime));
        now += RAW_PASTE_REVIEW_IDLE / 2;
    }
    review.advance(lifetime, bytes + 1);
    assert_eq!(review.deadline, lifetime);
}
#[cfg(unix)]
#[test]
fn raw_paste_commits_before_enter_or_cancels_the_enter() {
    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();

    for (clipboard, expire, expected) in [
        ("", false, b"|".as_slice()),
        ("arg", true, b"|"),
        ("arg", false, b"arg\r|"),
        ("a\t\u{100}", false, "a\t\u{100}\r|".as_bytes()),
    ] {
        fx.begin_paste(clipboard, LocalPasteDestination::Terminal);
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
        if expire {
            expire_local_pastes(&mut fx.host, Instant::now() + LOCAL_PASTE_TIMEOUT);
        }
        fx.deliver_local_paste_reply();
        if expected == b"|" {
            fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, true);
        }
        fx.release_key(KeyCode::Enter);
        assert_eq!(fx.capture_pty(), expected);
    }
    fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
    assert_eq!(fx.read_pty_until(b"\r"), b"\r");
}

#[cfg(unix)]
#[test]
fn a_paste_with_only_an_end_marker_cancels_queued_enter() {
    for mode in [b"\x1b F", b"\x1b G"] {
        let mut fx = HostFixture::echo_bytes(b"\x1b[?2004h").with_in_memory_clipboard();
        fx.process_terminal_bytes(mode);

        for text in ["\x1b[201~", "\u{009b}201~"] {
            fx.begin_paste(text, LocalPasteDestination::Terminal);
            fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
            fx.deliver_local_paste_reply();
            fx.release_key(KeyCode::Enter);
            assert_eq!(fx.capture_pty(), b"|");
        }
    }
}

#[cfg(unix)]
#[test]
fn oversized_unbracketed_multiline_paste_cancels_queued_enter() {
    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();
    let text = "x".repeat(MAX_RAW_PASTE_REVIEW_BYTES) + "\n";
    fx.begin_paste(&text, LocalPasteDestination::Terminal);
    fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
    fx.deliver_local_paste_reply();
    fx.release_key(KeyCode::Enter);
    assert!(fx.endpoint().pending_local_paste.is_none());
    assert_eq!(fx.capture_pty(), b"|");
}

#[cfg(unix)]
#[test]
fn authorized_paste_keeps_the_original_binary_representation() {
    let timeout = Duration::from_secs(5);
    let mut term = TestTerm::new_80x24();
    term.with_pane_mut(|pane| {
        pane.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Allow;
    });
    term.process(b"\x1b[?5522h");
    let mut fx = HostFixture::echo(term.inner).with_in_memory_clipboard();
    let kind = ClipboardKind::Clipboard;
    let parts = vec![("application/test".into(), [0, 255].as_slice().into())];
    assert!(fx.terminal().lock().pane().clipboard.submit_formats(
        kind,
        clip41::mime::Operation::Write(parts),
        Instant::now() + timeout,
        |_| {}
    ));
    let tab = fx.tab;
    request_local_paste(&mut fx.host, tab, kind, LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();
    let event = fx.capture_pty();
    let password = std::str::from_utf8(&event)
        .unwrap()
        .split_once(":pw=")
        .unwrap()
        .1
        .split_once('\x1b')
        .unwrap()
        .0;
    let query = format!("\x1b]5522;type=read:name=YQ==:pw={password};YXBwbGljYXRpb24vdGVzdA==\x07");
    fx.set_clipboard(kind, "later");
    let mut effects = terminal41::TerminalProcessor::new()
        .process_bytes(&mut fx.terminal().lock(), query.as_bytes());
    effects
        .clipboard_replies
        .pop()
        .unwrap()
        .enqueue_reply(&fx.endpoint().writer.reply_writer())
        .unwrap();
    assert_eq!(fx.capture_pty(), b"\x1b]5522;type=read:status=OK\x1b\\\x1b]5522;type=read:status=DATA:mime=YXBwbGljYXRpb24vdGVzdA==;AP8=\x1b\\\x1b]5522;type=read:status=DONE\x1b\\|");
}

#[cfg(unix)]
#[test]
fn kitty_paste_password_reads_only_the_original_text_once() {
    let mut term = TestTerm::new_80x24();
    term.apply_settings((&config41::Config::default()).into());
    term.process(b"\x1b[?2004;5522h");
    let mut fx = HostFixture::echo(term.inner).with_in_memory_clipboard();
    fx.begin_paste("private text", LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();
    let event = fx.capture_pty();
    let password = std::str::from_utf8(&event)
        .unwrap()
        .strip_prefix("\x1b]5522;type=read:status=OK:pw=")
        .unwrap()
        .strip_suffix(concat!(
            "\x1b\\",
            "\x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbg==\x1b\\",
            "\x1b]5522;type=read:status=DONE\x1b\\|"
        ))
        .unwrap();
    assert_eq!(password.len(), 44);
    let query = format!(
        "\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw={password};\
         dGV4dC9wbGFpbiB0ZXh0L3BsYWluO2NoYXJzZXQ9dXRmLTg=\x07"
    );
    let mut processor = terminal41::TerminalProcessor::new();
    fx.set_clipboard(ClipboardKind::Clipboard, "later");
    {
        let terminal = fx.terminal();
        let mut terminal = terminal.lock();
        let mut effects = processor.process_bytes(&mut terminal, query.as_bytes());
        assert!(effects.clipboard_requests.is_empty());
        effects
            .clipboard_replies
            .pop()
            .unwrap()
            .enqueue_reply(&fx.endpoint().writer.reply_writer())
            .unwrap();
        assert_eq!(
            processor
                .process_bytes(&mut terminal, query.as_bytes())
                .clipboard_requests
                .len(),
            1
        );
    }
    assert_eq!(
        fx.capture_pty(),
        concat!(
            "\x1b]5522;type=read:status=OK\x1b\\",
            "\x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;cHJpdmF0ZSB0ZXh0\x1b\\",
            "\x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbjtjaGFyc2V0PXV0Zi04;\
             cHJpdmF0ZSB0ZXh0\x1b\\",
            "\x1b]5522;type=read:status=DONE\x1b\\|"
        )
        .as_bytes()
    );
}

#[cfg(unix)]
#[test]
fn prepared_bracketed_paste_rechecks_c1_mode_before_releasing_enter() {
    let mut fx = HostFixture::echo_bytes(b"\x1b[?2004h").with_in_memory_clipboard();

    for (mode, expected) in [
        (b"\x1b G", b"|".as_slice()),
        (b"\x1b G", b"\x9b200~ab\x9b201~\r|"),
    ] {
        fx.begin_paste("a\x1b[201~b", LocalPasteDestination::Terminal);
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
        fx.process_terminal_bytes(mode);
        fx.deliver_local_paste_reply();
        fx.release_key(KeyCode::Enter);
        assert_eq!(fx.capture_pty(), expected);
    }
}

#[cfg(unix)]
#[test]
fn terminal_paste_rechecks_the_foreground_group_before_writing() {
    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();
    let (other, _other_reader) = ready_echo_pty(ViewId(2), TestTerm::new_80x24().inner);
    let tab_group = fx.endpoint().foreground.process_group().unwrap();
    let other_group = other.foreground.process_group().unwrap();
    assert_ne!(tab_group, other_group);
    for (mode, text) in [(b"\x1b[?2004l", "arg"), (b"\x1b[?2004h", "one\ntwo")] {
        fx.process_terminal_bytes(mode);
        fx.begin_paste(text, LocalPasteDestination::Terminal);
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);

        // The program can return control to the shell without changing the
        // terminal modes or prompt.
        let foreground =
            std::mem::replace(&mut fx.endpoint_mut().foreground, other.foreground.clone());
        fx.deliver_local_paste_reply();
        assert!(fx.host.modals.permissions.active().is_none());
        assert_eq!(
            fx.toast_text().as_deref(),
            Some("Paste canceled because the terminal state changed; queued input canceled")
        );
        assert_eq!(fx.capture_pty(), b"|");
        fx.endpoint_mut().foreground = foreground;
    }
}

#[cfg(unix)]
#[test]
fn raw_paste_with_controls_requires_review_and_defaults_to_deny() {
    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();
    let timeout = Duration::from_secs(5);

    fx.host.input.window_focused = true;
    fx.set_cell_metrics(1, None);

    for (text, decision, expected) in [
        ("one\rtwo", Some(NamedKey::Enter), b"|".as_slice()),
        ("one\ntwo", Some(NamedKey::Escape), b"|"),
        ("one\r\ntwo\n", None, b"one\r\ntwo\nx|"),
        ("a\x1bb", Some(NamedKey::Enter), b"|"),
        ("\x18\x05", Some(NamedKey::Escape), b"|"),
        ("\x15", Some(NamedKey::Escape), b"|"),
        ("\x17", Some(NamedKey::Escape), b"|"),
        ("\x7f", Some(NamedKey::Escape), b"|"),
        ("a\u{9b}b", None, "a\u{9b}bx|".as_bytes()),
    ] {
        fx.begin_paste(text, LocalPasteDestination::Terminal);
        fx.tap_key(Key::Character("x".into()), KeyCode::KeyX);
        fx.deliver_local_paste_reply();
        assert!(
            fx.endpoint()
                .pending_local_paste
                .as_ref()
                .unwrap()
                .review()
                .is_some()
        );
        let modal = fx
            .host
            .render
            .input_state
            .lock()
            .modals
            .permission
            .clone()
            .unwrap();
        assert!(
            modal
                .feature()
                .starts_with("Tab 1: Paste control characters")
        );
        assert!(modal.feature().contains("may edit or submit commands"));
        assert!(
            modal
                .feature()
                .contains(&text.escape_debug().to_string().replace("\\n", "\\n\n"))
        );
        fx.tap_key(Key::Character("y".into()), KeyCode::KeyY);
        fx.endpoint_mut().writer.write_reply(PTY_MARKER).unwrap();
        assert_eq!(fx.read_pty_until(PTY_MARKER), b"|");

        if let Some(decision) = decision {
            let code = if decision == NamedKey::Enter {
                KeyCode::Enter
            } else {
                KeyCode::Escape
            };
            fx.tap_key(Key::Named(decision), code);
        } else {
            let geometry = fx.host.consent_geometry();
            modal.acknowledge_if_readable(geometry, Instant::now() - timeout);
            fx.tap_key(Key::Character("y".into()), KeyCode::KeyY);
        }
        assert!(fx.host.modals.permissions.active().is_none());
        assert!(fx.endpoint().pending_local_paste.is_none());
        assert_eq!(fx.capture_pty(), expected);
    }

    fx.process_terminal_bytes(b"\x1b[?2004h");
    fx.begin_paste("one\ntwo", LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();
    assert!(fx.host.modals.permissions.active().is_none());
    assert_eq!(fx.capture_pty(), b"\x1b[200~one\ntwo\x1b[201~|");
}

#[cfg(unix)]
#[test]
fn raw_paste_review_grants_more_time_only_for_new_pages() {
    use crate::window_host::permission_dispatch::navigate_permission_modal_at;

    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();
    fx.host.input.window_focused = true;
    fx.host.set_test_cell_metrics(8, 16, 0);
    let text = format!("{}end|", "line\n".repeat(55));
    fx.begin_paste(&text, LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();

    let now = Instant::now();
    let requested_at = now - RAW_PASTE_REVIEW_IDLE - Duration::from_secs(5);
    let initial_deadline = requested_at + RAW_PASTE_REVIEW_IDLE;
    let pending = fx.endpoint_mut().pending_local_paste.as_mut().unwrap();
    let PendingPasteInput::Terminal(_, TerminalPastePhase::Reviewing(review)) = &mut pending.input
    else {
        panic!("expected an active paste review");
    };
    *review = RawPasteReview::new(requested_at);

    let present = |host: &WindowHost, at| {
        let geometry = host.consent_geometry();
        let state = host.render.input_state.lock();
        let view = state.modals.permission.as_ref().unwrap();
        view.acknowledge_if_readable(geometry, at);
        view.layout(geometry).page.unwrap()
    };
    let first_progress = initial_deadline - Duration::from_secs(1);
    navigate_permission_modal_at(&mut fx.host, true, first_progress);
    assert_eq!(
        expire_local_pastes(&mut fx.host, first_progress),
        Some(initial_deadline)
    );
    assert_eq!(present(&fx.host, first_progress).0, 0);
    navigate_permission_modal_at(&mut fx.host, true, first_progress);
    let renewed_deadline = first_progress + RAW_PASTE_REVIEW_IDLE;
    assert_eq!(
        expire_local_pastes(&mut fx.host, now),
        Some(renewed_deadline)
    );
    let (page, pages) = present(&fx.host, now);
    assert!(pages > 2);
    assert_eq!(page, 1);
    fx.press_key(Key::Named(NamedKey::PageDown), KeyCode::PageDown, true);
    fx.press_key(Key::Character("y".into()), KeyCode::KeyY, false);
    assert!(fx.host.modals.permissions.active().is_some());
    assert_eq!(present(&fx.host, now).0, 1);

    fx.process_terminal_bytes(b"\x1b[?2004h");
    navigate_permission_modal_at(&mut fx.host, true, now);
    assert_eq!(present(&fx.host, now).0, 2);
    assert_eq!(
        expire_local_pastes(&mut fx.host, now),
        Some(renewed_deadline)
    );
    fx.process_terminal_bytes(b"\x1b[?2004l");
    navigate_permission_modal_at(&mut fx.host, false, now);

    navigate_permission_modal_at(&mut fx.host, false, now);
    assert_eq!(present(&fx.host, now).0, 0);
    navigate_permission_modal_at(&mut fx.host, true, now);
    assert_eq!(
        expire_local_pastes(&mut fx.host, now),
        Some(renewed_deadline)
    );

    fx.host
        .handle_resize(winit::dpi::PhysicalSize::new(400, 240));
    assert_eq!(present(&fx.host, now).0, 0);
    navigate_permission_modal_at(&mut fx.host, true, now);
    assert_eq!(
        expire_local_pastes(&mut fx.host, now),
        Some(renewed_deadline)
    );

    let (_, pages) = present(&fx.host, now);
    for expected_page in 1..pages {
        assert_eq!(
            present(&fx.host, now - Duration::from_secs(1)).0,
            expected_page
        );
        if expected_page + 1 < pages {
            navigate_permission_modal_at(&mut fx.host, true, now);
        }
    }
    assert_eq!(
        expire_local_pastes(&mut fx.host, now),
        Some(now + RAW_PASTE_REVIEW_IDLE)
    );
    fx.press_key(Key::Character("y".into()), KeyCode::KeyY, false);
    assert!(fx.host.modals.permissions.active().is_none());
    assert!(fx.endpoint().pending_local_paste.is_none());
    assert_eq!(fx.read_pty_until(b"|"), text.as_bytes());
}

#[cfg(unix)]
#[test]
fn raw_multiline_paste_does_not_survive_target_change_or_expiry() {
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("paste-test"));
    term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
    let mut fx = HostFixture::echo(term.inner).with_in_memory_clipboard();
    let tab = fx.tab;

    for scenario in 0..5 {
        fx.begin_paste("one\ntwo", LocalPasteDestination::Terminal);
        let requested_at = fx
            .endpoint()
            .pending_local_paste
            .as_ref()
            .unwrap()
            .requested_at;
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);
        fx.deliver_local_paste_reply();
        assert!(
            fx.endpoint()
                .pending_local_paste
                .as_ref()
                .unwrap()
                .review()
                .is_some()
        );
        match scenario {
            0 => {
                let original = fx.terminal().lock().shell_prompt_id();
                fx.process_terminal_bytes(
                    b"\x1b]133;C;term41=paste-test\x07\x1b]133;D;0;term41=paste-test\x07\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07",
                );
                assert_ne!(fx.terminal().lock().shell_prompt_id(), original);
                settle_permission_modal(&mut fx.host, PermissionDecision::Allow);
            }
            1 => {
                fx.process_terminal_bytes(b"\x1b[?2004h");
                settle_permission_modal(&mut fx.host, PermissionDecision::Allow);
                fx.process_terminal_bytes(b"\x1b[?2004l");
            }
            2 => {
                crate::window_host::events::activate_input_tab(&mut fx.host, None);
                crate::window_host::events::activate_input_tab(&mut fx.host, Some(tab));
            }
            3 => {
                let endpoint = fx.host.take_input_endpoint(tab, None).unwrap();
                assert!(endpoint.pending_local_paste.is_none());
                fx.host.input.endpoints.insert(tab, endpoint);
            }
            _ => {
                let deadline = requested_at + RAW_PASTE_REVIEW_IDLE;
                assert_eq!(
                    expire_local_pastes(&mut fx.host, requested_at + LOCAL_PASTE_TIMEOUT),
                    Some(deadline)
                );
                assert_eq!(expire_local_pastes(&mut fx.host, deadline), None);
            }
        }
        assert!(fx.host.modals.permissions.active().is_none());
        assert!(fx.endpoint().pending_local_paste.is_none());
        assert_eq!(fx.capture_pty(), b"|");
    }
}

#[cfg(unix)]
#[test]
fn a_stale_raw_paste_decision_cannot_settle_a_later_review() {
    let mut fx = HostFixture::echo_default();
    let tab = fx.tab;

    fx.begin_paste("first\npaste", LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();
    let PermissionRequest::RawPaste { id, target, text } =
        &fx.host.modals.permissions.active().unwrap().request
    else {
        panic!("expected a raw paste review");
    };
    let (old_id, old_target, old_text) = (*id, *target, text.clone());
    settle_permission_modal(&mut fx.host, PermissionDecision::Deny);

    fx.begin_paste("second\npaste", LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();
    resolve_raw_paste(
        &mut fx.host,
        tab,
        old_id,
        old_target,
        old_text,
        PermissionDecision::Allow,
    );
    assert!(fx.host.modals.permissions.active().is_some());
    settle_permission_modal(&mut fx.host, PermissionDecision::Allow);
    assert_eq!(fx.capture_pty(), b"second\npaste|");
}

#[cfg(unix)]
#[test]
fn a_rejected_second_paste_cannot_submit_the_first_paste() {
    let mut fx = HostFixture::echo_bytes(b"\x1b[>10u").with_in_memory_clipboard();
    fx.set_clipboard(ClipboardKind::Clipboard, "first");
    let tab = fx.tab;

    for deliver_first_before_enter in [false, true] {
        for _ in 0..2 {
            request_local_paste(
                &mut fx.host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
        }
        let reply = loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) = fx.next_event() {
                break (id, reply);
            }
        };
        let mut reply = Some(reply);
        if deliver_first_before_enter {
            let (id, message) = reply.take().unwrap();
            fx.host.handle_tab_message(id, message);
        }
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, true);
        fx.release_key(KeyCode::Enter);
        if let Some((id, message)) = reply {
            fx.host.handle_tab_message(id, message);
        }
        assert_eq!(fx.capture_pty(), b"first|");
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);
        assert_eq!(
            fx.read_pty_until(b"\x1b[13;1:3u"),
            b"\x1b[13;1:1u\x1b[13;1:3u"
        );
    }
}

#[cfg(unix)]
#[test]
fn rejected_paste_blocks_super_enter_only_when_it_sends_a_legacy_return() {
    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();

    for (modes, expected) in [
        (b"".as_slice(), b"|".as_slice()),
        (b"\x1b[>1u", b"\x1b[13;9u|"),
    ] {
        fx.process_terminal_bytes(modes);
        fx.begin_paste("", LocalPasteDestination::Terminal);
        fx.deliver_local_paste_reply();

        fx.set_modifiers(ModifiersState::SUPER);
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);
        fx.set_modifiers(ModifiersState::empty());
        assert_eq!(fx.capture_pty(), expected);
    }
}

#[cfg(unix)]
#[test]
fn an_empty_paste_reply_blocks_only_an_immediate_uninterrupted_submit() {
    let mut fx = HostFixture::echo_default().with_in_memory_clipboard();
    let tab = fx.tab;

    let reject = |fx: &mut HostFixture| {
        request_local_paste(
            &mut fx.host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        );
        fx.deliver_local_paste_reply();
    };
    let enter = |fx: &mut HostFixture| fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);

    reject(&mut fx);
    fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::NumpadEnter);
    assert!(fx.toast_text().unwrap().contains("submission canceled"));
    enter(&mut fx);
    fx.press_key(Key::Character("|".into()), KeyCode::Backslash, false);
    assert_eq!(fx.read_pty_until(b"|"), b"\r|");

    reject(&mut fx);
    fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
    enter(&mut fx);
    assert_eq!(fx.read_pty_until(b"\r"), b"a\r");

    request_local_paste(
        &mut fx.host,
        tab,
        ClipboardKind::Clipboard,
        LocalPasteDestination::Terminal,
    );
    fx.press_key(Key::Character("x".into()), KeyCode::KeyX, false);
    fx.deliver_local_paste_reply();
    enter(&mut fx);
    fx.press_key(Key::Character("|".into()), KeyCode::Backslash, false);
    assert_eq!(fx.read_pty_until(b"|"), b"|");

    reject(&mut fx);
    fx.host.keyboard.rejected_paste_submit = Some(RejectedPasteSubmit {
        tab_id: tab,
        deadline: Instant::now(),
    });
    enter(&mut fx);
    assert_eq!(fx.read_pty_until(b"\r"), b"\r");

    reject(&mut fx);
    fx.focused(false);
    fx.focused(true);
    enter(&mut fx);
    assert_eq!(fx.read_pty_until(b"\r"), b"\r");

    reject(&mut fx);
    crate::window_host::events::activate_input_tab(&mut fx.host, None);
    crate::window_host::events::activate_input_tab(&mut fx.host, Some(tab));
    enter(&mut fx);
    assert_eq!(fx.read_pty_until(b"\r"), b"\r");
}

#[cfg(unix)]
#[test]
fn hooked_fish_clipboard_paste_uses_native_brackets_when_enabled() {
    for (shell, bracketed, native, expected) in [
        (
            hooks41::Shell::Fish,
            true,
            true,
            b"\x1b[200~one\n\ttwo\x1b[201~|".as_slice(),
        ),
        (hooks41::Shell::Fish, false, false, b"|".as_slice()),
        (
            hooks41::Shell::Bash,
            true,
            false,
            b"\x1b[200~one\n\ttwo\x1b[201~|".as_slice(),
        ),
    ] {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        if bracketed {
            term.process(b"\x1b[?2004h");
        }
        let mut fx = HostFixture::echo(term.inner)
            .with_in_memory_clipboard()
            .with_command_editor();
        fx.set_clipboard(ClipboardKind::Clipboard, "one\n\ttwo");
        fx.endpoint_mut().shell_editor.shell = Some(shell);
        let tab = fx.tab;

        assert!(request_editor_paste(
            &mut fx.host,
            tab,
            ClipboardKind::Clipboard
        ));
        assert_eq!(
            fx.pending_paste_destination() == Some(LocalPasteDestination::Terminal),
            native
        );
        if native {
            write_pty_marker(&mut fx.endpoint_mut().writer);
        }
        fx.deliver_local_paste_reply();
        assert!(fx.endpoint().pending_local_paste.is_none());
        assert_eq!(
            crate::window_host::shell_editing::shell_editing_active(fx.endpoint()),
            !native
        );
        if !native {
            write_pty_marker(&mut fx.endpoint_mut().writer);
        }
        assert_eq!(fx.read_pty_until(PTY_MARKER), expected);
    }
}

#[cfg(unix)]
#[test]
fn hooked_fish_shift_enter_inserts_a_newline_only_with_bracketed_paste() {
    for (bracketed, draft, expected) in [
        (true, "'\n'", b"'\x1b[200~\n\x1b[201~'\r".as_slice()),
        (false, "''", b"''\r".as_slice()),
    ] {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A;term41=test-token;fish=1\x07$ \x1b]133;B;term41=test-token\x07");
        if bracketed {
            term.process(b"\x1b[?2004h");
        }
        let mut fx = HostFixture::echo(term.inner).with_command_editor();
        fx.endpoint_mut().shell_editor.shell = Some(hooks41::Shell::Fish);

        fx.tap_key(Key::Character("'".into()), KeyCode::Quote);
        fx.set_modifiers(ModifiersState::SHIFT);
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);
        fx.set_modifiers(ModifiersState::empty());
        fx.tap_key(Key::Character("'".into()), KeyCode::Quote);
        assert!(crate::window_host::shell_editing::shell_editing_active(
            fx.endpoint()
        ));
        assert_eq!(
            fx.endpoint()
                .shell_editor
                .editor
                .view(&Default::default())
                .text,
            draft
        );
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);
        assert_eq!(fx.read_pty_until(b"\r"), expected);
    }
}

#[cfg(unix)]
#[test]
fn ctrl_c_cancels_raw_paste_and_preserves_terminal_key_encoding() {
    for (kitty, clipboard, interrupt) in [
        (false, "", b"\x03".as_slice()),
        (true, "stale", b"\x1b[99;5:1u\x1b[99;5:3u"),
    ] {
        let mut fx = HostFixture::echo_bytes(if kitty { b"\x1b[>11u" } else { b"" })
            .with_in_memory_clipboard();

        fx.begin_paste(clipboard, LocalPasteDestination::Terminal);
        handle_ime_commit(&mut fx.host, "discarded");
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
        fx.press_ctrl_c();
        assert!(fx.endpoint().pending_local_paste.is_none());
        fx.release_key(KeyCode::Enter);
        assert_eq!(fx.read_pty_until(interrupt), interrupt);

        fx.begin_paste("fresh", LocalPasteDestination::Terminal);
        fx.deliver_local_paste_reply();
        assert!(fx.endpoint().pending_local_paste.is_some());
        fx.deliver_local_paste_reply();
        assert_eq!(fx.read_pty_until(b"fresh"), b"fresh");
    }
}

#[cfg(unix)]
#[test]
fn ctrl_c_cuts_off_an_accepted_clipboard_paste() {
    let gate = tempfile::tempdir().unwrap();
    for (bracketed, kitty, first, interrupt) in [
        (false, false, b"ppaused".as_slice(), b"\x03".as_slice()),
        (true, false, b"\x1bpaused", b"\x03"),
        (
            true,
            true,
            b"\x1b[97;1:1u\x1bpaused",
            b"\x1b[99;5:1u\x1b[99;5:3u",
        ),
    ] {
        let read = gate.path().join("read");
        let count = first.len() - b"paused".len();
        let script = format!(
            "stty raw -echo; printf ready; dd bs=1 count={count} 2>/dev/null; printf paused; \
             while [ ! -f '{}' ]; do sleep 0.01; done; exec cat",
            read.display(),
        );
        let (mut host, replies) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        if bracketed {
            term.process(b"\x1b[?2004h");
        }
        if kitty {
            let config = config41::Config {
                feature_permissions: config41::FeaturePermissions {
                    udks: config41::ProgramAllowlist::AllowAll,
                    ..Default::default()
                },
                ..Default::default()
            };
            term.apply_settings((&config).into());
            term.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[>11u\x1b[4;2+r");
        }
        let text = "p".repeat(1024 * 1024);
        term.pane().clipboard.set(ClipboardKind::Clipboard, &text);
        let (endpoint, mut reader) = test_pty(tab, term.inner, &script);
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = |host: &mut WindowHost, text: &str, code, repeat| {
            press_test_key(host, Key::Character(text.into()), code, repeat);
        };
        if kitty {
            host.set_test_cell_metrics(8, 16, 0);
            host.session
                .splits
                .add_single_tab(crate::window_host::TabId(1), tab, None);
            host.metrics.window_size = (640, 408);
            host.mouse.pos = (12.0, 40.0);
            key(&mut host, "a", KeyCode::KeyA, false);
        }
        request_local_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        );
        if kitty {
            key(&mut host, "b", KeyCode::KeyB, false);
            crate::window_host::mouse::handle_mouse_input(
                &mut host,
                true,
                MouseButton::Left,
                false,
            );
            assert!(host.mouse.reported_presses.contains_key(&MouseButton::Left));
            handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
            assert!(host.keyboard.dec_modifier_owners[1].is_some());
        }
        loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
        assert_eq!(read_pty_until(&mut reader, b"paused", timeout), first);
        if kitty {
            key(&mut host, "b", KeyCode::KeyB, true);
        }
        press_ctrl_c(&mut host);
        let mut suffix = interrupt.to_vec();
        if kitty {
            host.keyboard.modifiers = ModifiersState::CONTROL;
            handle_modifiers_changed(&mut host, ModifiersState::empty());
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyB));
            crate::window_host::mouse::handle_mouse_input(
                &mut host,
                false,
                MouseButton::Left,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
            suffix.extend_from_slice(b"\x1b[97;1:3u");
        }
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        write_pty_marker(writer);
        suffix.push(b'|');
        std::fs::write(&read, b"").unwrap();
        let output = read_pty_until(&mut reader, PTY_MARKER, timeout);
        let prefix = output.strip_suffix(suffix.as_slice()).unwrap();
        let body = if bracketed {
            prefix
                .strip_prefix(b"[200~")
                .unwrap()
                .strip_suffix(b"\x1b[201~")
                .unwrap()
        } else {
            prefix
        };
        assert!(body.len() < text.len());
        assert!(body.iter().all(|&byte| byte == b'p'));
        std::fs::remove_file(&read).unwrap();
    }
}

#[cfg(unix)]
fn editor_paste_fixture() -> HostFixture {
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("paste-test"));
    term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
    let mut fx = HostFixture::echo(term.inner)
        .with_in_memory_clipboard()
        .with_command_editor();
    fx.route_key(Key::Character("echo ".into()));
    assert_eq!(fx.capture_pty(), b"echo |");
    fx
}

#[cfg(unix)]
fn request_editor_clipboard_paste(
    fx: &mut HostFixture,
    clipboard: &str,
) {
    fx.set_clipboard(ClipboardKind::Clipboard, clipboard);
    let tab = fx.tab;
    assert!(request_editor_paste(
        &mut fx.host,
        tab,
        ClipboardKind::Clipboard
    ));
}

#[cfg(unix)]
#[test]
fn editor_paste_reaches_the_pty_before_later_text_and_enter() {
    let mut fx = editor_paste_fixture();
    request_editor_clipboard_paste(&mut fx, "one");

    // Hold the clipboard reply while the host processes later input.
    fx.route_key(Key::Named(NamedKey::Space));
    for (modifier, code, mods) in [
        (
            NamedKey::Control,
            KeyCode::ControlLeft,
            ModifiersState::CONTROL,
        ),
        (NamedKey::Shift, KeyCode::ShiftLeft, ModifiersState::SHIFT),
    ] {
        let key = Key::Named(modifier);
        fx.modifiers_changed(mods);
        handle_key_press(
            &mut fx.host,
            key.clone(),
            KeyLocation::Left,
            PhysicalKey::Code(code),
            false,
            key,
            None,
        );
        if modifier == NamedKey::Shift {
            fx.press_key_text(
                Key::Character("T".into()),
                KeyCode::KeyT,
                false,
                Key::Character("t".into()),
                Some("T"),
            );
            fx.release_key(KeyCode::KeyT);
        }
        fx.release_key(code);
        fx.modifiers_changed(ModifiersState::empty());
    }
    handle_ime_commit(&mut fx.host, "wo");
    let enter = Key::Named(NamedKey::Enter);
    fx.press_key_text(enter.clone(), KeyCode::Enter, false, enter, Some("\r"));
    fx.route_key(Key::Character("after enter".into()));
    assert!(crate::window_host::shell_editing::shell_editing_active(
        fx.endpoint()
    ));
    assert_eq!(fx.capture_pty(), PTY_MARKER);

    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Queued editor actions canceled after leaving the editor")
    );
    assert_eq!(fx.capture_pty(), b"one Two\r|");
}

#[cfg(unix)]
#[test]
fn editor_paste_cannot_grow_the_draft_past_its_byte_limit() {
    let mut fx = editor_paste_fixture();
    let oversized = "a ".repeat(MAX_EDITOR_PASTE_BYTES / 2 + 1);
    let at_limit = format!("{}é", "x".repeat(MAX_EDITOR_PASTE_BYTES - "echo é".len()));
    for (clipboard, expected_draft, expected_input, rejected) in [
        (oversized.as_str(), "echo ".to_owned(), "|".to_owned(), true),
        (
            at_limit.as_str(),
            format!("echo {at_limit}"),
            format!("{at_limit}|"),
            false,
        ),
        ("z", format!("echo {at_limit}"), "|".to_owned(), true),
    ] {
        request_editor_clipboard_paste(&mut fx, clipboard);
        if rejected {
            fx.route_key(Key::Character(" discarded".into()));
            fx.route_key(Key::Named(NamedKey::Enter));
        }
        fx.deliver_local_paste_reply();
        if rejected {
            assert_eq!(
                fx.toast_text().as_deref(),
                Some("Paste exceeds the command editor size limit; queued input canceled")
            );
        }
        assert_eq!(
            fx.host.render.input_state.lock().command_editor_views[&fx.tab].text,
            expected_draft
        );
        assert_eq!(fx.capture_pty(), expected_input.as_bytes());
    }
}

#[cfg(unix)]
#[test]
fn queued_editor_paste_keeps_its_own_target() {
    let mut fx = editor_paste_fixture();
    request_editor_clipboard_paste(&mut fx, "one");
    fx.process_terminal_bytes(b"\x1b[?2004h");
    let target = fx.endpoint().paste_target(&fx.terminal().lock());
    let tab = fx.tab;
    assert_eq!(
        crate::window_host::paste::insert_command_editor_paste(
            &mut fx.host,
            tab,
            "two".into(),
            Some(target),
        ),
        Ok(EditorPasteOutcome::Queued)
    );
    fx.route_key(Key::Named(NamedKey::Enter));
    fx.process_terminal_bytes(b"\x1b[?2004l");

    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Paste canceled because the terminal state changed; queued input canceled")
    );
    assert_eq!(fx.capture_pty(), b"one|");
    assert_eq!(
        fx.host.render.input_state.lock().command_editor_views[&tab].text,
        "echo one"
    );
}

#[cfg(unix)]
#[test]
fn oversized_deferred_editor_paste_cancels_the_queued_submit() {
    let mut fx = editor_paste_fixture();
    request_editor_clipboard_paste(&mut fx, "one");
    let tab = fx.tab;
    assert_eq!(
        crate::window_host::paste::insert_command_editor_text(
            &mut fx.host,
            tab,
            "a ".repeat(MAX_EDITOR_PASTE_BYTES / 2 + 1),
        ),
        Ok(EditorPasteOutcome::Queued)
    );
    fx.route_key(Key::Named(NamedKey::Enter));
    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Paste exceeds the command editor size limit; queued input canceled")
    );
    assert_eq!(fx.capture_pty(), b"one|");
    assert_eq!(
        fx.host.render.input_state.lock().command_editor_views[&tab].text,
        "echo one"
    );
}

#[cfg(unix)]
#[test]
fn bracketed_terminal_paste_can_exceed_the_editor_limit() {
    let mut fx = HostFixture::echo_bytes(b"\x1b[?2004h").with_in_memory_clipboard();
    let text = "a ".repeat(MAX_EDITOR_PASTE_BYTES / 2 + 1);
    fx.begin_paste(&text, LocalPasteDestination::Terminal);
    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.capture_pty(),
        format!("\x1b[200~{text}\x1b[201~|").as_bytes()
    );
}

#[cfg(unix)]
#[test]
fn disabling_the_editor_cancels_a_pending_paste_and_dependent_input() {
    let mut fx = editor_paste_fixture();
    request_editor_clipboard_paste(&mut fx, "one");
    crate::window_host::command_runtime::toggle_command_editor(&mut fx.host);
    fx.ime_preedit("composing", None);
    fx.route_key(Key::Named(NamedKey::Enter));
    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Paste canceled because the command editor closed; queued input canceled")
    );
    fx.ime_commit("stale");
    assert_eq!(fx.capture_pty(), PTY_MARKER);
}

#[cfg(unix)]
#[test]
fn rejected_editor_paste_suppresses_ctrl_m() {
    let mut fx = editor_paste_fixture();
    let ctrl_m = |fx: &mut HostFixture| {
        let key = Key::Character("m".into());
        fx.set_modifiers(ModifiersState::CONTROL);
        fx.press_key_text(key.clone(), KeyCode::KeyM, false, key, Some("\r"));
        fx.release_key(KeyCode::KeyM);
        fx.set_modifiers(ModifiersState::empty());
    };
    for (clipboard, enter_before_reply) in [("", true), ("", false), ("\x1b", false)] {
        request_editor_clipboard_paste(&mut fx, clipboard);
        if enter_before_reply {
            ctrl_m(&mut fx);
        }
        fx.deliver_local_paste_reply();
        if !enter_before_reply {
            ctrl_m(&mut fx);
        }
        assert_eq!(fx.capture_pty(), PTY_MARKER);
        assert!(crate::window_host::shell_editing::shell_editing_active(
            fx.endpoint()
        ));
    }
}

#[cfg(unix)]
#[test]
fn expired_editor_paste_cancels_dependent_input() {
    let mut fx = editor_paste_fixture();
    request_editor_clipboard_paste(&mut fx, "one");
    fx.route_key(Key::Character(" discarded".into()));
    fx.route_key(Key::Named(NamedKey::Enter));
    assert_eq!(
        expire_local_pastes(&mut fx.host, Instant::now() + LOCAL_PASTE_TIMEOUT),
        None
    );
    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Clipboard paste request expired; queued input canceled")
    );
    assert_eq!(fx.capture_pty(), PTY_MARKER);
}

#[cfg(unix)]
#[test]
fn terminal_state_change_cancels_editor_paste_and_dependent_input() {
    let mut fx = editor_paste_fixture();
    request_editor_clipboard_paste(&mut fx, "one");
    fx.route_key(Key::Named(NamedKey::Enter));
    fx.process_terminal_bytes(b"\x1b[?2004h");
    fx.deliver_local_paste_reply();
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Paste canceled because the terminal state changed; queued input canceled")
    );
    assert_eq!(fx.capture_pty(), PTY_MARKER);
}

#[cfg(unix)]
#[test]
fn foreground_group_change_cancels_editor_paste_and_dependent_input() {
    let mut fx = editor_paste_fixture();
    let (other, _reader) = ready_echo_pty(ViewId(2), TestTerm::new_80x24().inner);
    let original_group = fx.endpoint().foreground.process_group().unwrap();
    assert_ne!(other.foreground.process_group().unwrap(), original_group);

    request_editor_clipboard_paste(&mut fx, "one");
    fx.route_key(Key::Named(NamedKey::Enter));
    fx.endpoint_mut().foreground = other.foreground.clone();
    fx.deliver_local_paste_reply();

    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Paste canceled because the terminal state changed; queued input canceled")
    );
    assert_eq!(
        fx.host.render.input_state.lock().command_editor_views[&fx.tab].text,
        "echo "
    );
    assert_eq!(fx.capture_pty(), PTY_MARKER);
}

#[cfg(unix)]
#[test]
fn ctrl_c_cancels_editor_paste_and_the_live_command() {
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("paste-test"));
    term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[>11u");
    let mut fx = HostFixture::echo(term.inner)
        .with_in_memory_clipboard()
        .with_command_editor();
    fx.set_clipboard(ClipboardKind::Clipboard, "stale");
    let tab = fx.tab;

    fx.route_key(Key::Character("command".into()));
    assert_eq!(fx.read_pty_until(b"command"), b"command");
    assert!(request_editor_paste(
        &mut fx.host,
        tab,
        ClipboardKind::Clipboard
    ));
    fx.route_key(Key::Character(" extra".into()));
    fx.route_key(Key::Named(NamedKey::Enter));

    fx.press_ctrl_c();
    assert!(fx.endpoint().pending_local_paste.is_none());
    assert!(fx.endpoint().shell_editor.editor.is_empty());
    assert!(!crate::window_host::shell_editing::shell_editing_active(
        fx.endpoint()
    ));
    assert_eq!(fx.read_pty_until(b"\x03"), b"\x03");

    fx.deliver_local_paste_reply();
    assert_eq!(fx.capture_pty(), b"|");
}

#[cfg(unix)]
#[test]
fn ctrl_c_cuts_off_an_accepted_editor_paste() {
    check_interrupt_editor_paste(false);
}

#[cfg(unix)]
#[test]
fn ctrl_c_drops_editor_paste_replay_but_preserves_independent_writes() {
    check_interrupt_editor_paste(true);
}

#[cfg(unix)]
fn check_interrupt_editor_paste(replay: bool) {
    let gate = tempfile::tempdir().unwrap();
    let read = gate.path().join("read");
    let script = format!(
        "stty raw -echo; printf ready; dd bs=1 count=1 2>/dev/null; printf paused; while [ ! -f \
         '{}' ]; do sleep 0.01; done; exec cat",
        read.display(),
    );
    for bracketed in [false, true] {
        let (mut host, replies) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[>11u");
        if bracketed {
            term.process(b"\x1b[?2004h");
        }
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        let text = "p".repeat(MAX_EDITOR_PASTE_BYTES);
        term.pane().clipboard.set(ClipboardKind::Clipboard, &text);
        let (endpoint, mut reader) = test_pty(tab, term.inner, &script);
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        if replay {
            handle_ime_commit(&mut host, "dependent edit");
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
        }
        loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        let endpoint = &host.input.endpoints[&tab];
        assert!(endpoint.pending_local_paste.is_none());
        assert_eq!(endpoint.shell_editor.editor.is_empty(), replay);
        assert_eq!(
            crate::window_host::shell_editing::shell_editing_active(endpoint),
            !replay
        );
        let first = if bracketed { b"\x1bpaused" } else { b"ppaused" };
        assert_eq!(read_pty_until(&mut reader, b"paused", timeout), first);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        writer.write_reply(b"reply").unwrap();
        writer.write(b"independent|").unwrap();
        press_ctrl_c(&mut host);
        let endpoint = &host.input.endpoints[&tab];
        assert!(endpoint.shell_editor.editor.is_empty());
        assert!(!crate::window_host::shell_editing::shell_editing_active(
            endpoint
        ));
        std::fs::write(&read, b"").unwrap();
        let suffix = if replay {
            b"\x1b[99;5:1uindependent|\x1b[99;5:3u".as_slice()
        } else {
            b"\x03independent|"
        };
        let output = read_pty_until(&mut reader, suffix, timeout);
        let prefix = output.strip_suffix(suffix).unwrap_or_else(|| {
            panic!(
                "unexpected paste tail: {:?}",
                &output[output.len().saturating_sub(80)..]
            );
        });
        let body = if bracketed {
            prefix
                .strip_prefix(b"[200~")
                .unwrap()
                .strip_suffix(b"\x1b[201~")
                .unwrap()
        } else {
            prefix
        };
        assert!(body.len() < text.len() - 1);
        assert!(body.iter().all(|&byte| byte == b'p'));
        std::fs::remove_file(&read).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn editor_paste_rejected_by_a_full_queue_restores_the_draft() {
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("paste-test"));
    term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[?2004h");
    let mut fx = HostFixture::echo(term.inner).with_command_editor();
    let tab = fx.tab;
    let insert = crate::window_host::paste::insert_command_editor_text;
    assert_eq!(
        insert(&mut fx.host, tab, "draft".into()),
        Ok(EditorPasteOutcome::Applied)
    );
    assert_eq!(fx.read_pty_until(b"\x1b[201~"), b"\x1b[200~draft\x1b[201~");
    let reserved = reserve_remaining_input(&mut fx.endpoint_mut().writer);
    assert_eq!(
        insert(&mut fx.host, tab, "rejected".into()),
        Err("terminal input queue is full or closed")
    );
    assert_eq!(
        fx.host.render.input_state.lock().command_editor_views[&tab].text,
        "draft"
    );
    drop(reserved);
    assert_eq!(
        insert(&mut fx.host, tab, " next".into()),
        Ok(EditorPasteOutcome::Applied)
    );
    assert_eq!(fx.read_pty_until(b"\x1b[201~"), b"\x1b[200~ next\x1b[201~");
}

#[test]
#[cfg(unix)]
fn find_rejects_paste_that_would_exceed_the_query_limit_and_replays_keys() {
    let mut fx = HostFixture::cat_default().with_in_memory_clipboard();
    fx.terminal().lock().update_search(SearchAction::Open);

    let prefix = "x".repeat(MAX_FIND_PASTE_QUERY_BYTES - "é".len());
    fx.begin_paste(&prefix, LocalPasteDestination::Search);
    fx.deliver_local_paste_reply();
    fx.begin_paste("é", LocalPasteDestination::Search);
    fx.deliver_local_paste_reply();
    assert_eq!(fx.terminal().lock().search().query(), format!("{prefix}é"));

    fx.begin_paste("z", LocalPasteDestination::Search);
    fx.route_key(Key::Named(NamedKey::Backspace));
    fx.deliver_local_paste_reply();
    assert_eq!(fx.terminal().lock().search().query(), prefix);
    assert_eq!(
        fx.toast_text().as_deref(),
        Some("Clipboard text would make the Find query too long")
    );
}

#[test]
#[cfg(unix)]
fn find_paste_never_reaches_the_child() {
    let mut fx = HostFixture::echo_default()
        .with_in_memory_clipboard()
        .with_keybindings(config41::keybindings::Keybindings::defaults());
    fx.set_clipboard(ClipboardKind::Clipboard, "needle");
    fx.terminal().lock().update_search(SearchAction::Open);
    fx.host.set_test_cell_metrics(10, 20, 0);
    fx.host
        .session
        .splits
        .add_single_tab(crate::window_host::TabId(1), fx.tab, None);
    fx.set_modifiers(ModifiersState::CONTROL | ModifiersState::SHIFT);
    fx.press_key_text(
        Key::Character("V".into()),
        KeyCode::KeyV,
        false,
        Key::Character("v".into()),
        None,
    );
    fx.deliver_local_paste_reply();
    assert_eq!(fx.terminal().lock().search().query(), "needle");

    fx.set_modifiers(ModifiersState::empty());
    let height = renderer41::layout::tab_bar_height(20) + 24 * 20 + 19;
    fx.host.metrics.window_size = (800, height);
    fx.host.mouse.pos = (80.0, f64::from(height - 2));
    fx.press_mouse(MouseButton::Right);
    fx.deliver_local_paste_reply();
    assert_eq!(fx.terminal().lock().search().query(), "needleneedle");

    let mut palette = crate::window_host::command_palette::command_palette_view();
    crate::window_host::command_palette::set_command_palette_query(&mut palette, "Paste".into());
    fx.host.modals.palette = Some(crate::window_host::state::PaletteModal::Command(palette));
    fx.host.sync_palette_view();
    fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
    fx.route_key(Key::Character("X".into()));
    fx.deliver_local_paste_reply();
    assert_eq!(fx.terminal().lock().search().query(), "needleneedleneedleX");

    fx.press_mouse(MouseButton::Right);
    fx.route_key(Key::Named(NamedKey::Escape));
    fx.terminal().lock().update_search(SearchAction::Open);
    fx.deliver_local_paste_reply();
    assert!(fx.terminal().lock().search().query().is_empty());
    assert_eq!(fx.capture_pty(), b"|");
}
