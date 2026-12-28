use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::cell::Cell;
use std::sync::Arc;

struct ThreadCountingAllocator;

thread_local! {
    static THREAD_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for ThreadCountingAllocator {
    unsafe fn alloc(
        &self,
        layout: Layout,
    ) -> *mut u8 {
        THREAD_ALLOCATIONS.with(|count| count.set(count.get().saturating_add(1)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(
        &self,
        ptr: *mut u8,
        layout: Layout,
    ) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: Layout,
        new_size: usize,
    ) -> *mut u8 {
        THREAD_ALLOCATIONS.with(|count| count.set(count.get().saturating_add(1)));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: ThreadCountingAllocator = ThreadCountingAllocator;

fn allocations_during<T>(action: impl FnOnce() -> T) -> (T, usize) {
    let before = THREAD_ALLOCATIONS.with(Cell::get);
    let value = action();
    let after = THREAD_ALLOCATIONS.with(Cell::get);
    (value, after.saturating_sub(before))
}

use clip41::Clipboard;
use config41::ColorPalette;
use config41::FeaturePermissions;
use config41::ProgramAllowlist;
use config41::StatusLineMode;
use config41::TerminalLimits;
use terminal41::DecModifierKey;
use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::HostMouseRowMap;
use terminal41::InputMirror;
use terminal41::KittyFlags;
use terminal41::LocalFunctionKeyControl;
use terminal41::LocatorFilterMirror;
use terminal41::ModifierKeyControl;
use terminal41::MouseButton;
use terminal41::MouseEncoding;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::MouseTracking;
use terminal41::PaneCore;
use terminal41::PaneSession;
use terminal41::ShellIntegrationPhase;
use terminal41::Terminal;
use terminal41::TerminalProcessor;
use terminal41::apply_host_input;
use terminal41::selection::Selection;
use terminal41::selection::SelectionMode;
use terminal41::selection::SelectionPoint;
use terminal41::snapshot_terminal;
use terminal41::view::SearchAction;

fn new_terminal(permissions: FeaturePermissions) -> Terminal {
    Terminal::with_clipboard(
        80,
        24,
        100,
        StatusLineMode::Off,
        permissions,
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    )
}

#[test]
fn keyboard_modes_and_flags_mirror_and_signal_input_context_changed() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();

    let initial = term.input_mirror();
    assert!(!initial.keyboard_locked);
    assert!(initial.decarm);
    assert!(!initial.local_echo);
    assert_eq!(initial.keyboard_modes.kitty, KittyFlags::empty());
    assert!(!initial.keyboard_modes.app_cursor_keys);
    assert!(!initial.keyboard_modes.app_keypad);
    assert!(!initial.keyboard_modes.newline);

    // Keyboard lock (KAM: CSI 2 h), DECARM off (CSI ? 8 l), local echo on
    // (SRM: CSI 12 l), modifyOtherKeys=2 (CSI > 4 ; 2 m), Kitty keyboard
    // flags=5 (CSI > 5 u), app cursor keys (CSI ? 1 h), app keypad (ESC =),
    // newline mode (CSI 20 h).
    for (seq, check) in [
        (
            b"\x1b[2h".as_slice(),
            (|m: &InputMirror| m.keyboard_locked) as fn(&InputMirror) -> bool,
        ),
        (b"\x1b[?8l", |m| !m.decarm),
        (b"\x1b[12l", |m| m.local_echo),
        (b"\x1b[>4;2m", |m| {
            m.keyboard_modes.legacy.modify_other_keys == terminal41::ModifyOtherKeys::All
        }),
        (b"\x1b[>5u", |m| {
            m.keyboard_modes.kitty == KittyFlags::from_bits_truncate(5)
        }),
        (b"\x1b[?1h", |m| m.keyboard_modes.app_cursor_keys),
        (b"\x1b=", |m| m.keyboard_modes.app_keypad),
        (b"\x1b[20h", |m| m.keyboard_modes.newline),
    ] {
        let effects = processor.process_bytes(&mut term, seq);
        assert!(
            effects.input_context_changed,
            "expected input_context_changed for {seq:?}"
        );
        let mirror = term.input_mirror();
        assert!(check(&mirror), "mirror did not reflect {seq:?}");
        assert_eq!(mirror.keyboard_modes, term.keyboard_modes());

        // Re-applying the same mode must not fire a redundant change.
        let repeat_effects = processor.process_bytes(&mut term, seq);
        if seq != b"\x1b[>5u" {
            assert!(
                !repeat_effects.input_context_changed,
                "unexpected input_context_changed on no-op repeat of {seq:?}"
            );
        }
    }

    // Alt-screen switch has its own Kitty keyboard stack and clears active
    // flags until pushed on the alt screen.
    let effects = processor.process_bytes(&mut term, b"\x1b[?1049h");
    assert!(effects.input_context_changed);
    let alt_mirror = term.input_mirror();
    assert!(alt_mirror.on_alt_screen);
    assert_eq!(alt_mirror.keyboard_modes.kitty, KittyFlags::empty());

    let effects = processor.process_bytes(&mut term, b"\x1b[?1049l");
    assert!(effects.input_context_changed);
    let main_mirror = term.input_mirror();
    assert!(!main_mirror.on_alt_screen);
    assert_eq!(
        main_mirror.keyboard_modes.kitty,
        KittyFlags::from_bits_truncate(5)
    );
}

#[test]
fn udk_mirror_matches_pane_controls_and_signals_dcs_and_csi_changes() {
    let mut disabled = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();
    let effects = processor.process_bytes(&mut disabled, b"\x1bP0;1|17/4142\x1b\\");
    assert!(!effects.input_context_changed);
    let mirror = disabled.input_mirror();
    assert!(!mirror.udk.enabled);
    assert_eq!(mirror.user_defined_key(17), None);
    assert_eq!(mirror.local_function_key_control(1), None);
    assert_eq!(
        mirror.modifier_key_control(DecModifierKey::LeftShift),
        ModifierKeyControl::Modifier
    );
    assert_eq!(
        mirror.dec_modifier_key_report(DecModifierKey::LeftShift, true),
        None
    );

    let permissions = FeaturePermissions {
        udks: ProgramAllowlist::AllowAll,
        ..FeaturePermissions::default()
    };
    let mut term = new_terminal(permissions);

    // Program UDK selector 17 = "AB" via DCS DECUDK (unlocked).
    let effects = processor.process_bytes(&mut term, b"\x1bP0;1|17/4142\x1b\\");
    assert!(effects.input_context_changed);
    let mirror = term.input_mirror();
    assert!(mirror.udk.enabled);
    assert!(!mirror.udk.locked);
    assert_eq!(mirror.user_defined_key(17), Some(b"AB".as_slice()));

    // Sending an identical clear-and-redefine DECUDK load must not fire a
    // redundant input_context_changed notification.
    let repeat_effects = processor.process_bytes(&mut term, b"\x1bP0;1|17/4142\x1b\\");
    assert!(!repeat_effects.input_context_changed);
    assert_eq!(term.input_mirror(), mirror);

    // An incremental load that modifies selector 17 and restores its original
    // value within the same DCS string must also avoid a redundant signal.
    let noop_incremental = processor.process_bytes(&mut term, b"\x1bP1;1|17/43;17/4142\x1b\\");
    assert!(!noop_incremental.input_context_changed);
    assert_eq!(term.input_mirror(), mirror);

    // Disable F1 via DECSLFK (CSI 1 ; 3 * }) and enable LeftShift reporting via
    // DECSMK (CSI 1 ; 2 + r).
    let effects = processor.process_bytes(&mut term, b"\x1b[1;3*}");
    assert!(effects.input_context_changed);
    assert_eq!(
        term.input_mirror().local_function_key_control(1),
        Some(LocalFunctionKeyControl::Disabled)
    );
    assert_eq!(
        term.input_mirror().local_function_key_control(2),
        Some(LocalFunctionKeyControl::SendSequence)
    );

    // Repeating a reset-all + override DECSLFK sequence (CSI 0;2;1;3 * }) that
    // leaves the final table unchanged must not fire input_context_changed.
    let repeat_controls = processor.process_bytes(&mut term, b"\x1b[0;2;1;3*}");
    assert!(!repeat_controls.input_context_changed);

    // Changing DECSLF local-function controls (CSI 1;2+q), which are not
    // mirrored into UdkMirror, must not fire input_mirror_changed().
    let before_local_fn = term.input_mirror();
    let local_fn_effects = processor.process_bytes(&mut term, b"\x1b[1;2+q");
    assert!(!local_fn_effects.input_mirror_changed());
    assert_eq!(term.input_mirror(), before_local_fn);

    let effects = processor.process_bytes(&mut term, b"\x1b[1;2+r");
    assert!(effects.input_context_changed);
    let mirror = term.input_mirror();
    assert_eq!(
        mirror.modifier_key_control(DecModifierKey::LeftShift),
        ModifierKeyControl::Report
    );
    assert_eq!(
        mirror.dec_modifier_key_report(DecModifierKey::LeftShift, true),
        term.dec_modifier_key_report(DecModifierKey::LeftShift, true)
    );
    assert_eq!(
        mirror.dec_modifier_key_report(DecModifierKey::LeftShift, false),
        term.dec_modifier_key_report(DecModifierKey::LeftShift, false)
    );

    // Lock UDKs and add selector 18 = "C".
    let effects = processor.process_bytes(&mut term, b"\x1bP1;0|18/43\x1b\\");
    assert!(effects.input_context_changed);
    let mirror = term.input_mirror();
    assert!(mirror.udk.locked);
    assert_eq!(mirror.user_defined_key(17), Some(b"AB".as_slice()));
    assert_eq!(mirror.user_defined_key(18), Some(b"C".as_slice()));
}

#[test]
fn mouse_focus_pointer_and_paste_modes_mirror_and_signal_changes() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();

    for (seq, check) in [
        (
            b"\x1b[?1002h".as_slice(),
            (|m: &InputMirror| m.mouse_tracking == MouseTracking::ButtonEvent)
                as fn(&InputMirror) -> bool,
        ),
        (b"\x1b[?1006h", |m| m.mouse_encoding == MouseEncoding::Sgr),
        (b"\x1b[?1007l", |m| !m.alternate_scroll),
        (b"\x1b[?1007h", |m| m.alternate_scroll),
        (b"\x1b[?1004h", |m| m.focus_reporting),
        (b"\x1b[?2004h", |m| m.bracketed_paste),
        (b"\x1b[?5522h", |m| m.paste_events),
        (b"\x1b]22;pointer\x07", |m| {
            m.pointer == cursor_icon::CursorIcon::Pointer
        }),
    ] {
        let effects = processor.process_bytes(&mut term, seq);
        assert!(
            effects.input_context_changed,
            "expected input_context_changed for {seq:?}"
        );
        assert!(check(&term.input_mirror()), "mirror missed {seq:?}");
    }

    // With Kitty paste events active, clipboard read policy Ask vs Allow
    // produces distinct effective paste scopes so frontends can capture text
    // vs all MIME formats from the mirror alone.
    let mut ask_permissions = FeaturePermissions::default();
    ask_permissions.clipboard.read = config41::PermissionPolicy::Ask;
    let mut ask_term = new_terminal(ask_permissions);
    assert_eq!(
        ask_term.input_mirror().paste_scope,
        clip41::mime::PasteScope::Text
    );
    let effects = processor.process_bytes(&mut ask_term, b"\x1b[?5522h");
    assert!(effects.pane_input_mirror_changed);
    assert!(ask_term.input_mirror().paste_events);
    assert_eq!(
        ask_term.input_mirror().paste_scope,
        clip41::mime::PasteScope::Text
    );

    let mut allow_permissions = FeaturePermissions::default();
    allow_permissions.clipboard.read = config41::PermissionPolicy::Allow;
    let mut allow_term = new_terminal(allow_permissions);
    assert_eq!(
        allow_term.input_mirror().paste_scope,
        clip41::mime::PasteScope::All
    );
    let effects = processor.process_bytes(&mut allow_term, b"\x1b[?5522h");
    assert!(effects.pane_input_mirror_changed);
    assert!(allow_term.input_mirror().paste_events);
    assert_eq!(
        allow_term.input_mirror().paste_scope,
        clip41::mime::PasteScope::All
    );
    let effects = processor.process_bytes(&mut allow_term, b"\x1b[?5522l");
    assert!(effects.pane_input_mirror_changed);
    assert!(!allow_term.input_mirror().paste_events);
    assert_eq!(
        allow_term.input_mirror().paste_scope,
        clip41::mime::PasteScope::All
    );
}

#[test]
fn multi_view_input_mirrors_isolate_view_state_and_reject_foreign_panes() {
    let mut session_a = PaneSession::new(PaneCore::with_clipboard(
        20,
        4,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    ));
    let session_b = PaneSession::new(PaneCore::with_clipboard(
        20,
        4,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    ));
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(
        &mut session_a,
        b"l0\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5\x1b[?2004h",
    );

    let v1 = session_a.attach_view();
    let v2 = session_a.attach_view();
    assert_eq!(session_a.scroll_viewport_up(v1, 2), Some(2));
    assert!(session_a.update_search(v1, SearchAction::Open));
    assert!(session_a.set_selection(
        v1,
        Some(Selection {
            anchor: SelectionPoint { row: 0, col: 0 },
            head: SelectionPoint { row: 0, col: 1 },
            mode: SelectionMode::Char,
            origin: SelectionPoint { row: 0, col: 0 },
        })
    ));

    let m1 = session_a.input_mirror(v1).unwrap();
    let m2 = session_a.input_mirror(v2).unwrap();
    assert!(m1.bracketed_paste && m2.bracketed_paste);
    assert!(m1.search_active && !m2.search_active);
    assert!(m1.has_selection && !m2.has_selection);
    assert_eq!(m1.viewport_offset, 2);
    assert_eq!(m2.viewport_offset, 0);
    assert_eq!(m1.viewport_cols, 20);
    assert_eq!(m1.viewport_rows, 4);
    assert_eq!(m1.total_rows, 4);

    // Capturing a view against a foreign pane must return None.
    assert!(InputMirror::capture(session_b.pane(), session_a.view(v1).unwrap()).is_none());
}

#[test]
fn prompt_mirror_tracks_trust_fish_abbreviations_history_and_command_cell_overwrites() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();
    term.set_shell_prompt_token(Some("local"));

    // Untrusted prompt must not expose command-editor trust or abbreviations.
    processor.process_bytes(
        &mut term,
        b"\x1b]133;A;term41=wrong;fish=1;abbreviations=list:ll\x07$ \x1b]133;B\x07",
    );
    let untrusted = term.input_mirror();
    assert!(!untrusted.prompt.trusted);
    assert_eq!(untrusted.prompt.prompt_id, None);
    assert!(!untrusted.prompt.fish_abbreviation_may_match("ll"));
    assert_eq!(untrusted.prompt.phase, ShellIntegrationPhase::Command);

    // Authenticated Fish prompt with abbreviation list and command range.
    let effects = processor.process_bytes(
        &mut term,
        b"\x1b]133;A;term41=local;fish=2;abbreviations=list:ll,g\x07$ \x1b]133;B;term41=local\x07",
    );
    assert!(effects.input_context_changed);
    let trusted = term.input_mirror();
    assert!(trusted.prompt.trusted);
    assert!(trusted.prompt.has_seen_authenticated_prompt);
    let prompt_id = trusted.prompt.prompt_id.expect("authenticated prompt id");
    assert!(trusted.prompt.prompt_is_empty);
    assert!(trusted.prompt.fish_abbreviation_may_match("ll"));
    assert!(!trusted.prompt.fish_abbreviation_may_match("echo hi"));
    assert!(!trusted.prompt.command_cells_overwritten);

    // Printing user command text makes prompt non-empty.
    let effects = processor.process_bytes(&mut term, b"echo hi");
    assert!(effects.input_context_changed);
    assert!(!term.input_mirror().prompt.prompt_is_empty);

    // Executing and overwriting cells inside the previous command range marks
    // command_cells_overwritten and signals input_context_changed.
    processor.process_bytes(
        &mut term,
        b"\x1b]133;C;term41=local;fish-history-pending\x07out\r\n",
    );
    let running = term.input_mirror();
    assert_eq!(running.prompt.phase, ShellIntegrationPhase::Output);
    assert_eq!(running.prompt.prompt_awaiting_execution, Some(prompt_id));
    assert_eq!(running.prompt.fish_prompt_awaiting_history, Some(prompt_id));

    let effects = processor.process_bytes(&mut term, b"\x1b]133;D;0;term41=local;fish-history\x07");
    assert!(effects.input_context_changed);
    let finished = term.input_mirror();
    assert_eq!(finished.prompt.last_executed_prompt, Some(prompt_id));
    assert!(finished.prompt.shell_prompt_allows_history(prompt_id));
    assert!(
        finished
            .prompt
            .shell_prompt_history_matches(prompt_id, "echo hi")
    );

    // Move back up to overwrite the command cells on the active prompt row.
    let effects = processor.process_bytes(
        &mut term,
        b"\x1b]133;A;term41=local;bash=1;multiline-replay=1\x07$ \x1b]133;B;term41=local\x07ls\x1b]133;C;term41=local;bash-history=ls\x07",
    );
    assert!(effects.input_context_changed);
    let before_overwrite = term.input_mirror();
    assert!(!before_overwrite.prompt.command_cells_overwritten);
    let bash_prompt = before_overwrite.prompt.last_executed_prompt.unwrap();
    assert!(
        before_overwrite
            .prompt
            .shell_prompt_history_matches(bash_prompt, "ls")
    );
    assert!(
        !before_overwrite
            .prompt
            .shell_prompt_history_matches(bash_prompt, "pwd")
    );

    // Overwrite the command cells ("ls") at the prompt row.
    let effects = processor.process_bytes(&mut term, b"\r\x1b[2CX");
    assert!(effects.input_context_changed);
    assert!(term.input_mirror().prompt.command_cells_overwritten);
}

#[test]
fn new_prompt_clears_both_directory_and_disabled_history_and_redacts_history_text() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();
    term.set_shell_prompt_token(Some("local"));

    #[cfg(not(windows))]
    let dir_uri = "file://localhost/tmp/work";
    #[cfg(windows)]
    let dir_uri = "file://localhost/C:/work";

    // First authenticated prompt reports BOTH a directory and disabled history.
    processor.process_bytes(
        &mut term,
        format!(
            "\x1b]133;A;term41=local;bash=1\x07\x1b]133;P;term41=local;{dir_uri}\x07\x1b]133;H;\
             term41=local;disabled\x07$ \x1b]133;B;term41=local\x07"
        )
        .as_bytes(),
    );
    let first = term.input_mirror();
    assert!(first.prompt.shell_prompt_directory().is_some());
    assert_eq!(
        first.prompt.shell_prompt_history_file(),
        Some(&terminal41::ShellHistoryFile::Disabled)
    );

    // Executing a command when history is disabled must omit the command text
    // from the input mirror (even if an ordinary OSC 133;C precedes the
    // authenticated C marker carrying bash-history=...).
    processor.process_bytes(
        &mut term,
        b"secret-cmd\x1b]133;C\x07\x1b]133;C;term41=local;bash-history=secret-cmd\x07\
          \x1b]133;D;0;term41=local\x07",
    );
    let after_disabled_exec = term.input_mirror();
    assert!(!after_disabled_exec.prompt.executed_prompt_allows_history);
    assert_eq!(after_disabled_exec.prompt.accepted_history_text, None);
    assert!(!format!("{after_disabled_exec:?}").contains("secret-cmd"));

    // A new prompt without a history report must clear BOTH directory and
    // disabled history rather than inheriting ShellHistoryFile::Disabled.
    processor.process_bytes(
        &mut term,
        b"\x1b]133;A;term41=local;bash=2\x07$ \x1b]133;B;term41=local\x07",
    );
    let second = term.input_mirror();
    assert_eq!(second.prompt.shell_prompt_directory(), None);
    assert_eq!(second.prompt.shell_prompt_history_file(), None);

    // When history IS allowed, accepted_history_text is populated for matching
    // but remains redacted in Debug output.
    processor.process_bytes(
        &mut term,
        b"echo ok\x1b]133;C;term41=local;bash-history=echo%20ok\x07",
    );
    let allowed = term.input_mirror();
    assert!(allowed.prompt.executed_prompt_allows_history);
    assert_eq!(
        allowed.prompt.accepted_history_text.as_deref(),
        Some("echo ok")
    );
    assert!(!format!("{allowed:?}").contains("echo ok"));
}

#[test]
fn view_invalidation_during_pty_batch_signals_view_input_context_changed() {
    let mut session = PaneSession::new(PaneCore::with_clipboard(
        20,
        4,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    ));
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"hello\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5");

    let v1 = session.attach_view();
    let v2 = session.attach_view();

    // Select text on the live bottom row (row 5) in v1, then overwrite it.
    assert!(session.set_selection(
        v1,
        Some(Selection {
            anchor: SelectionPoint { row: 5, col: 0 },
            head: SelectionPoint { row: 5, col: 1 },
            mode: SelectionMode::Char,
            origin: SelectionPoint { row: 5, col: 0 },
        })
    ));
    assert!(session.input_mirror(v1).unwrap().has_selection);
    let effects = processor.process_bytes_into_session(&mut session, b"\rXX");
    assert!(!session.input_mirror(v1).unwrap().has_selection);
    assert!(!effects.input_context_changed);
    assert!(!effects.pane_input_mirror_changed);
    assert!(effects.view_input_mirror_changed);
    assert!(effects.input_mirror_changed());

    // Scroll v2 up into history, then append a new line so v2's viewport_offset
    // grows to keep its reading anchor pinned.
    assert_eq!(session.scroll_viewport_up(v2, 2), Some(2));
    assert_eq!(session.input_mirror(v2).unwrap().viewport_offset, 2);
    let effects = processor.process_bytes_into_session(&mut session, b"\r\nl6");
    assert_eq!(session.input_mirror(v2).unwrap().viewport_offset, 3);
    assert!(!effects.input_context_changed);
    assert!(!effects.pane_input_mirror_changed);
    assert!(effects.view_input_mirror_changed);
    assert!(effects.input_mirror_changed());

    // A VT status-line resize that clears a selection during batch finalization
    // must also report view_input_mirror_changed.
    assert!(session.set_selection(
        v1,
        Some(Selection {
            anchor: SelectionPoint { row: 6, col: 0 },
            head: SelectionPoint { row: 6, col: 1 },
            mode: SelectionMode::Char,
            origin: SelectionPoint { row: 6, col: 0 },
        })
    ));
    assert!(session.input_mirror(v1).unwrap().has_selection);
    let effects = processor.process_bytes_into_session(&mut session, b"\x1b[1$~\r\nl7");
    if !session.input_mirror(v1).unwrap().has_selection {
        assert!(effects.view_input_mirror_changed);
    }
    assert!(effects.pane_input_mirror_changed);
    assert!(effects.input_mirror_changed());
}

#[test]
fn shell_revision_only_update_signals_input_context_changed() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();

    processor.process_bytes(&mut term, b"\x1b]633;A\x07$ \x1b]633;B\x07");
    let before = term.input_mirror();

    // OSC 633;E updates the command-line metadata and advances shell_revision
    // without changing phase.
    let effects = processor.process_bytes(&mut term, b"\x1b]633;E;echo hi\x07");
    let after = term.input_mirror();
    assert!(after.prompt.shell_revision > before.prompt.shell_revision);
    assert!(effects.input_context_changed);
    assert!(effects.input_mirror_changed());
}

#[test]
fn repeated_input_mirror_captures_share_unchanged_owned_allocations() {
    let permissions = FeaturePermissions {
        udks: ProgramAllowlist::AllowAll,
        ..FeaturePermissions::default()
    };
    let mut term = new_terminal(permissions);
    let mut processor = TerminalProcessor::new();
    term.set_shell_prompt_token(Some("local"));

    #[cfg(not(windows))]
    let (uri, hist_uri) = (
        "file://localhost/tmp/project",
        "bash;file://localhost/tmp/bash_history",
    );
    #[cfg(windows)]
    let (uri, hist_uri) = (
        "file://localhost/C:/project",
        "bash;file://localhost/C:/bash_history",
    );

    // Populate UDK definitions, local URI directory, prompt directory,
    // history file, and Fish abbreviations.
    processor.process_bytes(
        &mut term,
        format!(
            "\x1bP0;1|17/4142\x1b\\\x1b]7;{uri}\x07\x1b]133;A;term41=local;fish=1;\
             abbreviations=list:ll,gst\x07\x1b]133;P;term41=local;{uri}\x07\x1b]133;H;\
             term41=local;{hist_uri}\x07$ \x1b]133;B;term41=local\x07"
        )
        .as_bytes(),
    );
    let first = term.input_mirror();
    let second = term.input_mirror();
    assert!(Arc::ptr_eq(&first.udk.definitions, &second.udk.definitions));
    assert!(Arc::ptr_eq(
        first.prompt.local_reported_directory.as_ref().unwrap(),
        second.prompt.local_reported_directory.as_ref().unwrap(),
    ));
    assert!(Arc::ptr_eq(
        first.prompt.prompt_directory.as_ref().unwrap(),
        second.prompt.prompt_directory.as_ref().unwrap(),
    ));
    assert!(Arc::ptr_eq(
        first.prompt.history_file.as_ref().unwrap(),
        second.prompt.history_file.as_ref().unwrap(),
    ));
    assert!(Arc::ptr_eq(
        first.prompt.fish_abbreviations.as_ref().unwrap(),
        second.prompt.fish_abbreviations.as_ref().unwrap(),
    ));

    // Also verify large accepted_history_text is shared across captures.
    let large_cmd = "x".repeat(8192);
    processor.process_bytes(
        &mut term,
        format!(
            "\x1b]133;A;term41=local;bash=2\x07$ \
             \x1b]133;B;term41=local\x07\x1b]133;C;term41=local;bash-history={large_cmd}\x07"
        )
        .as_bytes(),
    );
    let hist_a = term.input_mirror();
    let hist_b = term.input_mirror();
    assert_eq!(
        hist_a.prompt.accepted_history_text.as_deref(),
        Some(large_cmd.as_str())
    );
    assert!(Arc::ptr_eq(
        hist_a.prompt.accepted_history_text.as_ref().unwrap(),
        hist_b.prompt.accepted_history_text.as_ref().unwrap(),
    ));
}

#[test]
fn prompt_metadata_refresh_preserves_exact_path_spelling() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();
    term.set_shell_prompt_token(Some("local"));

    #[cfg(not(windows))]
    let (hist_with_slash, hist_plain, expected_hist, dir_with_slash, dir_plain, expected_dir) = (
        "bash;file://localhost/tmp/history/",
        "bash;file://localhost/tmp/history",
        "/tmp/history",
        "file://localhost/tmp/work/",
        "file://localhost/tmp/work",
        "/tmp/work",
    );
    #[cfg(windows)]
    let (hist_with_slash, hist_plain, expected_hist, dir_with_slash, dir_plain, expected_dir) = (
        "bash;file://localhost/C:/history/",
        "bash;file://localhost/C:/history",
        "C:/history",
        "file://localhost/C:/work/",
        "file://localhost/C:/work",
        "C:/work",
    );

    let first_prompt = format!(
        "\x1b]7;{dir_with_slash}\x07\x1b]133;A;term41=local;bash=1\x07\x1b]133;P;term41=local;\
         {dir_with_slash}\x07\x1b]133;H;term41=local;{hist_with_slash}\x07$ \
         \x1b]133;B;term41=local\x07"
    );
    processor.process_bytes(&mut term, first_prompt.as_bytes());
    let before = term.input_mirror();

    // Changing only the OSC 7 trailing separator at an authenticated prompt
    // must invalidate the mirror and compare unequal to the previous mirror.
    let osc7_refresh = format!("\x1b]7;{dir_plain}\x07");
    let osc7_effects = processor.process_bytes(&mut term, osc7_refresh.as_bytes());
    assert!(osc7_effects.input_context_changed);
    assert!(osc7_effects.input_mirror_changed());
    let after_osc7 = term.input_mirror();
    assert_ne!(before, after_osc7);
    assert_eq!(
        after_osc7
            .prompt
            .local_reported_directory()
            .unwrap()
            .as_os_str(),
        expected_dir
    );
    assert!(!Arc::ptr_eq(
        before.prompt.local_reported_directory.as_ref().unwrap(),
        after_osc7.prompt.local_reported_directory.as_ref().unwrap(),
    ));

    // Refreshing the same prompt with exact path spelling changes (removing the
    // trailing separator) must replace the shared Arc, compare unequal, and
    // signal a change.
    let refreshed_prompt = format!(
        "\x1b]133;P;term41=local;{dir_plain}\x07\x1b]133;H;term41=local;{hist_plain}\x07\x1b]133;\
         B;term41=local\x07"
    );
    let effects = processor.process_bytes(&mut term, refreshed_prompt.as_bytes());
    assert!(effects.input_context_changed);
    let after = term.input_mirror();
    assert_ne!(after_osc7, after);
    assert_eq!(
        after
            .prompt
            .shell_prompt_history_path()
            .unwrap()
            .as_os_str(),
        expected_hist
    );
    assert_eq!(
        after.prompt.shell_prompt_directory().unwrap().1.as_os_str(),
        expected_dir
    );
    assert!(!Arc::ptr_eq(
        before.prompt.history_file.as_ref().unwrap(),
        after.prompt.history_file.as_ref().unwrap(),
    ));
    assert!(!Arc::ptr_eq(
        before.prompt.prompt_directory.as_ref().unwrap(),
        after.prompt.prompt_directory.as_ref().unwrap(),
    ));

    // Mutating `metadata.current_directory` directly through
    // `Terminal::with_pane_mut` and `PaneSession::with_pane_mut` must
    // synchronize the shared Arc at the mutation boundary so even the first
    // `input_mirror()` capture performs zero allocations and consecutive
    // captures reuse one allocation. Verify the allocation counter observes
    // real allocations before asserting zero allocations during mirror capture.
    let (_, probe_allocs) = allocations_during(|| vec![1u8, 2, 3]);
    assert!(probe_allocs > 0);

    let updated_term_path: Arc<std::path::Path> = std::path::PathBuf::from(expected_dir)
        .join("term-sub")
        .into();
    term.with_pane_mut(|pane| {
        pane.metadata.current_directory = Some(Arc::clone(&updated_term_path));
    });
    let (first_term_direct, first_term_allocs) = allocations_during(|| term.input_mirror());
    let (second_term_direct, second_term_allocs) = allocations_during(|| term.input_mirror());
    assert_eq!(first_term_allocs, 0);
    assert_eq!(second_term_allocs, 0);
    assert_eq!(
        first_term_direct.prompt.local_reported_directory(),
        Some(updated_term_path.as_ref())
    );
    assert!(Arc::ptr_eq(
        first_term_direct
            .prompt
            .local_reported_directory
            .as_ref()
            .unwrap(),
        second_term_direct
            .prompt
            .local_reported_directory
            .as_ref()
            .unwrap(),
    ));
    term.with_pane_mut(|pane| {
        pane.metadata.current_directory = None;
    });
    let (cleared_term, cleared_allocs) = allocations_during(|| term.input_mirror());
    assert_eq!(cleared_allocs, 0);
    assert_eq!(cleared_term.prompt.local_reported_directory(), None);

    let mut pane = PaneCore::with_clipboard(
        80,
        24,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let initial_path: Arc<std::path::Path> = std::path::PathBuf::from(expected_dir)
        .join("initial")
        .into();
    pane.metadata.current_directory = Some(initial_path);
    let mut session = PaneSession::new(pane);
    let view_id = session.attach_view();
    session.set_shell_prompt_token(Some("local"));
    let mut session_proc = TerminalProcessor::new();
    let prompt_with_osc7 =
        format!("\x1b]133;A\x07$ \x1b]133;B;term41=local\x07\x1b]7;{dir_plain}\x07");
    session_proc.process_bytes_into_session(&mut session, prompt_with_osc7.as_bytes());
    let (_, osc7_allocs) = allocations_during(|| session.input_mirror(view_id).unwrap());
    assert_eq!(osc7_allocs, 0);

    let updated_path: Arc<std::path::Path> =
        std::path::PathBuf::from(expected_dir).join("sub").into();
    session.with_pane_mut(|pane| {
        pane.metadata.current_directory = Some(Arc::clone(&updated_path));
    });
    let (first_direct, first_direct_allocs) =
        allocations_during(|| session.input_mirror(view_id).unwrap());
    let (second_direct, second_direct_allocs) =
        allocations_during(|| session.input_mirror(view_id).unwrap());
    assert_eq!(first_direct_allocs, 0);
    assert_eq!(second_direct_allocs, 0);
    assert_eq!(
        first_direct.prompt.local_reported_directory(),
        Some(updated_path.as_ref())
    );
    assert!(Arc::ptr_eq(
        first_direct
            .prompt
            .local_reported_directory
            .as_ref()
            .unwrap(),
        second_direct
            .prompt
            .local_reported_directory
            .as_ref()
            .unwrap(),
    ));
}

#[test]
fn alt_screen_cursor_movement_and_untrusted_osc7_do_not_trigger_mirror_changes() {
    let mut term = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();

    // Untrusted OSC 7 does not appear in InputMirror, so input_mirror_changed()
    // stays false even while input_context_changed preserves existing host
    // notifications.
    #[cfg(not(windows))]
    let untrusted_uri = b"\x1b]7;file://localhost/tmp\x07".as_slice();
    #[cfg(windows)]
    let untrusted_uri = b"\x1b]7;file://localhost/C:/tmp\x07".as_slice();
    let before_osc7 = term.input_mirror();
    let osc7_effects = processor.process_bytes(&mut term, untrusted_uri);
    assert!(osc7_effects.input_context_changed);
    assert!(!osc7_effects.input_mirror_changed());
    assert_eq!(term.input_mirror(), before_osc7);

    // Start an authenticated prompt at row 1, col 3 (1-based), execute a
    // command, and enter the alternate screen. Moving the alternate-screen
    // cursor onto (1, 3) and away must not toggle prompt_is_empty or fire
    // input_context_changed / input_mirror_changed().
    term.set_shell_prompt_token(Some("local"));
    processor.process_bytes(
        &mut term,
        b"\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07\
          \x1b]133;C;term41=local;bash-history=vim\x07\x1b[?1049h",
    );
    let alt_before = term.input_mirror();
    assert!(alt_before.on_alt_screen);
    assert!(!alt_before.prompt.prompt_is_empty);

    let move_on = processor.process_bytes(&mut term, b"\x1b[1;3H");
    assert!(!move_on.input_context_changed);
    assert!(!move_on.input_mirror_changed());
    assert!(!term.input_mirror().prompt.prompt_is_empty);

    let move_off = processor.process_bytes(&mut term, b"\x1b[2;1H");
    assert!(!move_off.input_context_changed);
    assert!(!move_off.input_mirror_changed());
    assert_eq!(term.input_mirror(), alt_before);
}

#[test]
fn snapshot_host_mouse_row_mapping_tracks_growth_scrolling_images_and_double_width() {
    let mut term = Terminal::with_clipboard(
        10,
        4,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let mut processor = TerminalProcessor::new();

    processor.process_bytes(&mut term, b"\x1b[?1000h");
    let one_line = snapshot_terminal(&mut term);
    assert_eq!(one_line.host_mouse_row_at_viewport_row(2), None);
    assert_eq!(one_line.host_mouse_row_at_viewport_row(3), Some(0));
    for row in 0..4 {
        assert_eq!(
            one_line.host_mouse_row_at_viewport_row(row),
            term.host_mouse_row_at_viewport_row(row)
        );
    }

    // Appending a second line shifts the bottom-aligned live block up by one
    // viewport row; the frame snapshot reflects the new mapping while
    // InputMirror stays decoupled from rendered row layout.
    let mirror_before = term.input_mirror();
    let effects = processor.process_bytes(&mut term, b"\r\nsecond");
    assert!(!effects.view_input_mirror_changed);
    assert!(!effects.input_mirror_changed());
    assert_eq!(term.input_mirror(), mirror_before);

    let two_lines = snapshot_terminal(&mut term);
    assert_ne!(one_line.host_mouse_rows, two_lines.host_mouse_rows);
    assert_eq!(two_lines.host_mouse_row_at_viewport_row(1), None);
    assert_eq!(two_lines.host_mouse_row_at_viewport_row(2), Some(0));
    assert_eq!(two_lines.host_mouse_row_at_viewport_row(3), Some(1));
    for row in 0..4 {
        assert_eq!(
            two_lines.host_mouse_row_at_viewport_row(row),
            term.host_mouse_row_at_viewport_row(row)
        );
    }

    // Fill past the viewport and scroll into history; snapshot matches live
    // map.
    processor.process_bytes(&mut term, b"\r\nl3\r\nl4\r\nl5\r\nl6");
    assert_eq!(term.scroll_viewport_up(2), 2);
    let scrolled = snapshot_terminal(&mut term);
    assert_eq!(scrolled.host_mouse_row_at_viewport_row(0), None);
    assert_eq!(scrolled.host_mouse_row_at_viewport_row(1), None);
    assert_eq!(scrolled.host_mouse_row_at_viewport_row(2), Some(0));
    assert_eq!(scrolled.host_mouse_row_at_viewport_row(3), Some(1));
    for row in 0..4 {
        assert_eq!(
            scrolled.host_mouse_row_at_viewport_row(row),
            term.host_mouse_row_at_viewport_row(row)
        );
    }

    // Physical images and DECDWL double-width lines affect snapshot layout and
    // host_mouse_rows automatically via RenderedLayout.
    let mut dw_term = Terminal::with_clipboard(
        8,
        6,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    processor.process_bytes(
        &mut dw_term,
        b"\x1b[?1000h\x1b[1;6H\x1b_Ga=T,f=32,s=1,v=1,r=4,i=2,p=1,C=1,q=2;/wAA/w==\x1b\\",
    );
    let before_dw = snapshot_terminal(&mut dw_term);
    assert_eq!(before_dw.host_mouse_rows.len, 4);

    processor.process_bytes(&mut dw_term, b"\x1b#6");
    let after_dw = snapshot_terminal(&mut dw_term);
    assert_eq!(after_dw.host_mouse_rows.len, 1);
    assert_ne!(before_dw.host_mouse_rows, after_dw.host_mouse_rows);

    // An OSC 10 foreground palette change that alters an archived virtual
    // placeholder's resolved color ID updates the snapshot's host_mouse_rows.
    let mut pal_term = Terminal::with_clipboard(
        10,
        8,
        100,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    processor.process_bytes(
        &mut pal_term,
        concat!(
            "\x1b[?1000h",
            "\x1b]10;#00002a\x07",
            "\x1b_Ga=T,f=32,s=1,v=1,i=42,p=1,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\",
            "\x1b_Ga=p,i=42,p=2,P=42,Q=1,H=0,V=3,r=2,q=2\x1b\\",
            "\x1b[58;5;1m\u{10EEEE}\u{0305}\u{0305}\x1b[0m\x1b]133;A\x07"
        )
        .as_bytes(),
    );
    let before_pal = snapshot_terminal(&mut pal_term);
    assert_eq!(
        before_pal.host_mouse_rows,
        HostMouseRowMap {
            viewport_start: 5,
            host_start: 0,
            len: 1,
        }
    );
    processor.process_bytes(&mut pal_term, b"\x1b]10;#00002b\x07");
    let after_pal = snapshot_terminal(&mut pal_term);
    assert_eq!(
        after_pal.host_mouse_rows,
        HostMouseRowMap {
            viewport_start: 7,
            host_start: 0,
            len: 1,
        }
    );
}

#[test]
fn dec_locator_subscriptions_filters_and_one_shot_host_input_mirror_updates() {
    let mut term_a = new_terminal(FeaturePermissions::default());
    let mut term_b = new_terminal(FeaturePermissions::default());
    let mut processor = TerminalProcessor::new();

    // Enable one-shot DEC locator mode on both terminals.
    let effects_a = processor.process_bytes(&mut term_a, b"\x1b[2;2'z");
    let effects_b = processor.process_bytes(&mut term_b, b"\x1b[2;2'z");
    assert!(effects_a.input_mirror_changed() && effects_b.input_mirror_changed());
    assert_eq!(term_a.input_mirror(), term_b.input_mirror());

    // Subscribe to button-down events on term_b only (CSI 1 ' {).
    let sub_effects = processor.process_bytes(&mut term_b, b"\x1b[1'{");
    assert!(sub_effects.pane_input_mirror_changed);
    assert!(sub_effects.input_context_changed);
    assert!(sub_effects.input_mirror_changed());
    let mirror_a = term_a.input_mirror();
    let mirror_b = term_b.input_mirror();
    assert_ne!(mirror_a, mirror_b);
    assert!(!mirror_a.locator.report_press);
    assert!(mirror_b.locator.report_press);
    assert!(!mirror_b.locator.report_release);

    // Enable an on-entry filter rectangle on term_b (CSI 0;0;0;0 ' w).
    let filter_effects = processor.process_bytes(&mut term_b, b"\x1b[0;0;0;0'w");
    assert!(filter_effects.pane_input_mirror_changed);
    assert!(filter_effects.input_mirror_changed());
    assert_eq!(
        term_b.input_mirror().locator.filter,
        Some(LocatorFilterMirror::OnEntry)
    );

    // Clicking on term_a (unsubscribed, no filter) produces no report and
    // leaves one-shot tracking active.
    let click = HostInput::Mouse(HostMouse {
        kind: MouseEventKind::Press,
        button: MouseButton::Left,
        col: 2,
        row: 1,
        pixel_x: 16,
        pixel_y: 16,
        mods: MouseModifiers::default(),
    });
    let host_a = apply_host_input(&mut term_a, click);
    assert!(host_a.host_bytes.is_empty());
    assert!(!host_a.input_mirror_changed);
    assert!(matches!(
        term_a.input_mirror().mouse_tracking,
        MouseTracking::Locator { one_shot: true, .. }
    ));

    // Clicking on term_b emits the locator report, disarms one-shot tracking,
    // clears the filter, and signals host_b.input_mirror_changed.
    let host_b = apply_host_input(&mut term_b, click);
    assert!(!host_b.host_bytes.is_empty());
    assert!(host_b.input_mirror_changed);
    let after_b = term_b.input_mirror();
    assert_eq!(after_b.mouse_tracking, MouseTracking::Off);
    assert_eq!(after_b.locator.filter, None);
    // DECSLE subscriptions survive one-shot completion.
    assert!(after_b.locator.report_press);
}

#[test]
fn host_mouse_row_map_overflow_bounds_return_none() {
    let map = HostMouseRowMap {
        viewport_start: 0,
        host_start: 1,
        len: 1,
    };
    assert_eq!(map.host_row(0), Some(1));
    assert_eq!(map.host_row(1), None);
    assert_eq!(map.host_row(u32::MAX), None);

    let max_host = HostMouseRowMap {
        viewport_start: 0,
        host_start: u32::MAX,
        len: 2,
    };
    assert_eq!(max_host.host_row(0), Some(u32::MAX));
    assert_eq!(max_host.host_row(1), None);
}
