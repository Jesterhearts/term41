#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use pty_pipe41::ExitStatus;
use pty_pipe41::LaunchCommand;
use pty_pipe41::Pty;
use pty_pipe41::PtyGeometry;
use pty_pipe41::PtyLaunchOptions;
use pty_pipe41::PtyReader;
use pty_pipe41::PtyWriter;
use pty_pipe41::test_support::TEST_GEOMETRY;
use selftest41::DemoId;
use selftest41::LiveId;
use selftest41::catalog;
use support::advance_to_demo;
use support::demo_index;
use support::open_demo;

#[test]
fn the_menu_receives_a_key_sent_with_the_startup_da1_reply() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(b"\x1b[?63;4;7cq").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn reprobe_preserves_the_order_of_end_and_home_across_the_da1_query() {
    // Home must follow End even though Home arrives during the reply read.
    let keys = advance_to_demo(demo_index(DemoId::LineAttrs));
    assert_reprobe_keys_open_line_attributes(
        b"\x1b[?63;4;7cr\x1b[F",
        &[b"\x1b[H\x1b[?63;4;7c".as_slice(), &keys].concat(),
    );
}

#[test]
fn reprobe_keeps_an_end_key_split_before_the_da1_reply() {
    // After End, x has no binding and the first j wraps.
    let keys = advance_to_demo(demo_index(DemoId::LineAttrs) + 1);
    assert_reprobe_keys_open_line_attributes(
        b"\x1b[?63;4;7cr\x1b[",
        &[b"F\x1b[?63;4;7cx".as_slice(), &keys].concat(),
    );
}

#[test]
fn reprobe_keeps_an_end_key_split_around_the_da1_reply() {
    let keys = advance_to_demo(demo_index(DemoId::LineAttrs) + 1);
    assert_reprobe_keys_open_line_attributes(
        b"\x1b[?63;4;7cr\x1b[",
        &[b"\x1b[?63;4;7cFx".as_slice(), &keys].concat(),
    );
}

#[test]
fn the_menu_accepts_input_after_a_resize_during_reprobe() {
    let (pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(b"\x1b[?63;4;7cr").unwrap();
    wait_for_output(&mut reader, b"\x1b[c");
    pty.resize_to(PtyGeometry {
        cols: 100,
        rows: 30,
        ..TEST_GEOMETRY
    })
    .unwrap();
    writer.write(b"\x1b[?63;4;7c").unwrap();
    // The status is drawn by the menu after the reprobe returns.
    wait_for_output(&mut reader, b"Reprobed terminal capabilities.");
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn reprobe_works_after_leaving_the_paste_and_focus_demo() {
    assert_reprobe_after_demo(
        DemoId::PasteFocus,
        b"\x1b[?1004;2004s\x1b[?1004h\x1b[?2004h",
        b"\x1b[200~q\x1b[201~",
        br"\x1b[200~q\x1b[201~",
        b"\x1b[?1004;2004r",
    );
}

#[test]
fn reprobe_works_after_leaving_the_mouse_reporting_demo() {
    assert_reprobe_after_demo(
        DemoId::MouseReporting,
        b"\x1b[?1003;1006;2004s\x1b[?1003h\x1b[?1006h\x1b[?2004h",
        b"\x1b[<0;2;3M",
        br"\x1b[<0;2;3M",
        b"\x1b[?1003;1006;2004r",
    );
}

#[test]
fn kitty_keyboard_displays_input_and_pops_flags_before_reprobe() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(b"\x1b[?64;4;7c").unwrap();
    wait_for_output(&mut reader, b"Feature");
    let kitty_keyboard = catalog()
        .into_iter()
        .map(|demo| demo.id)
        .find(|id| matches!(id, DemoId::Live(live) if live.id == LiveId::KittyKeyboard))
        .unwrap();
    writer.write(&open_demo(kitty_keyboard)).unwrap();
    wait_for_output(&mut reader, b"\x1b[?u");
    writer.write(b"\x1b[?31u\x1b[97;1:1;97u").unwrap();
    wait_for_output(&mut reader, b"97;1:1;97u");
    writer.write(b"\x1b[113;129:1;113ur").unwrap();
    wait_for_output_after(&mut reader, b"\x1b[<u", b"\x1b[c");
    writer.write(b"\x1b[?64;4;7cq").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn disposable_demos_do_not_change_modes_without_opt_in() {
    let dec_user_keys = catalog()
        .into_iter()
        .find_map(|demo| match demo.id {
            DemoId::Live(live) if live.id == LiveId::DecUserKeys => Some(demo.id),
            _ => None,
        })
        .unwrap();
    for (id, setup) in [
        (DemoId::ShellMarks, b"\x1b[22;0t".as_slice()),
        (dec_user_keys, b"\x1bP1;1|"),
    ] {
        let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
        answer_da1(&mut writer, &mut reader);
        wait_for_output(&mut reader, b"Feature");
        writer.write(&open_demo(id)).unwrap();
        let mut output = wait_for_output_after(
            &mut reader,
            b"Run selftest41 --disposable-terminal",
            b"Press any key to return.",
        );
        writer.write(b"x").unwrap();
        output.extend(wait_for_output(&mut reader, b"Feature"));
        for sequence in [setup, b"\x1bc", b"\x1b[?1049l", b"\x1b[?1049h"] {
            assert!(
                !output
                    .windows(sequence.len())
                    .any(|bytes| bytes == sequence)
            );
        }
        writer.write(b"q").unwrap();
        wait_for_successful_exit(&status);
    }
}

#[test]
fn shell_marks_restores_the_title_and_primary_screen_before_returning_to_the_menu() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
    answer_da1(&mut writer, &mut reader);
    wait_for_output(&mut reader, b"Feature");
    writer.write(&open_demo(DemoId::ShellMarks)).unwrap();
    let output = wait_for_output_after(
        &mut reader,
        b"\x1b[?1049l",
        b"Press any key to return to selftest41.",
    );
    assert!(output.windows(7).any(|bytes| bytes == b"\x1b[22;0t"));

    writer.write(b"x").unwrap();
    wait_for_output_after(
        &mut reader,
        b"\x1b]1337;SetUserVar=selftest41\x07\x1b]1337;CurrentDir=\x07\x1b[23;0t\x1bc\x1b[?1049h",
        b"Feature",
    );
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn c1_bracketed_paste_keeps_pasted_keys_out_of_the_menu() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    wait_for_output_after(&mut reader, b"\x1b[?2004h", b"\x1b[c");
    writer.write(b"\x1b[?63;4;7c").unwrap();
    wait_for_output(&mut reader, b"Feature");
    writer.write(b"\x9b200~q\xc3").unwrap();
    writer.write(b"\x9b201~q\x9b20").unwrap();
    writer.write(b"1~r").unwrap();
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(b"\x1b[?63;4;7cq").unwrap();
    wait_for_output(&mut reader, b"\x1b[?2004l");
    wait_for_successful_exit(&status);
}

#[test]
fn hyperlink_lifecycle_ignores_pasted_menu_commands_after_ris() {
    assert_lifecycle_demo_ignores_paste(DemoId::HyperlinkLifecycle, b"EL 2 should clear");
}

#[test]
fn sixel_lifecycle_ignores_pasted_menu_commands_after_ris() {
    assert_lifecycle_demo_ignores_paste(DemoId::SixelLifecycle, b"ED 2 should clear");
}

#[test]
fn reset_reports_restores_bracketed_paste_after_both_resets() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
    answer_da1(&mut writer, &mut reader);
    writer.write(&open_demo(DemoId::ResetReports)).unwrap();

    let mut output = wait_for_output(&mut reader, b"\x1b[41+p\x1b[?2004h");
    writer.write(b"\x1b[41*q").unwrap();
    output.extend(wait_for_output_after(
        &mut reader,
        b"\x1b[4;1y\x1b[?2004h",
        b"Press any key to return to selftest41.",
    ));
    assert!(
        String::from_utf8_lossy(&output)
            .contains(r"DECSR reply (reset state was not verified): \x1b[41*q")
    );

    assert_pasted_keys_do_not_dismiss_demo(&mut writer, &mut reader);
    wait_for_successful_exit(&status);
}

fn assert_lifecycle_demo_ignores_paste(
    id: DemoId,
    clear_step: &[u8],
) {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
    answer_da1(&mut writer, &mut reader);
    wait_for_output(&mut reader, b"Feature");

    writer.write(&open_demo(id)).unwrap();
    wait_for_output(&mut reader, b"Switching to the alternate screen.");
    wait_for_output(&mut reader, clear_step);
    let prompt = b"Press any key to return to selftest41.";
    let output = wait_for_output_after(&mut reader, b"\x1bc", prompt);
    let reset_end = output
        .windows(2)
        .position(|bytes| bytes == b"\x1bc")
        .unwrap()
        + 2;
    assert!(output[reset_end..].starts_with(b"\x1b[?2004h"));

    assert_pasted_keys_do_not_dismiss_demo(&mut writer, &mut reader);
    wait_for_successful_exit(&status);
}

fn assert_pasted_keys_do_not_dismiss_demo(
    writer: &mut PtyWriter,
    reader: &mut PtyReader,
) {
    // The pasted q and r must do nothing. The following real r dismisses the
    // demo; if the paste dismissed it first, r would query capabilities.
    writer.write(b"\x1b[200~qr\x1b[201~r").unwrap();
    let mut output = wait_for_output_after(reader, b"\x1bc", b"Feature");
    writer.write(b"q").unwrap();
    output.extend(wait_for_output(reader, b"\x1b[?2004l"));
    assert!(!output.windows(3).any(|bytes| bytes == b"\x1b[c"));
}

#[test]
fn the_rectangle_demo_copies_the_drawn_box_to_its_right() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    answer_da1(&mut writer, &mut reader);
    writer.write(&open_demo(DemoId::Rectangles)).unwrap();
    let output = wait_for_output_after(
        &mut reader,
        b"\x1b[2*x",
        b"Press any key to return to selftest41.",
    );
    let expected = b"\x1b[5;5;14;30;1;5;32;1$v\x1b[1*x\x1b[5;32;14;57;1$r";
    assert!(
        output
            .windows(expected.len())
            .any(|bytes| bytes == expected)
    );
    writer.write(b"xq").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn a_late_private_mode_reply_does_not_block_later_keys() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    answer_da1(&mut writer, &mut reader);
    writer.write(&open_demo(DemoId::ModeMatrix)).unwrap();
    // Let the first query time out, then answer it during the second query.
    wait_for_output(&mut reader, b"\x1b[?3$p");
    writer.write(b"\x1b[?1;2$y\x1b[?3;2$y").unwrap();
    for mode in [6, 7, 25, 42, 66, 69, 1004, 1049, 2004, 2026] {
        wait_for_output(&mut reader, format!("\x1b[?{mode}$p").as_bytes());
        writer
            .write(format!("\x1b[?{mode};2$y").as_bytes())
            .unwrap();
    }
    wait_for_output(&mut reader, b"Press any key to return to selftest41.");
    writer.write(b"x").unwrap();
    wait_for_output(&mut reader, b"Feature");
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn clipboard_cancellation_discards_the_late_reply_before_accepting_keys() {
    for (before_cancel, first_chunk, late_reply) in [
        (b"".as_slice(), b"".as_slice(), b"\x1b]52;c;qqqq".as_slice()),
        (b"", b"\x1b", b"]52;c;qqqq"),
        (b"", b"\x1b]", b"52;c;qqqq"),
        (b"", b"\x1b]52", b";c;qqqq"),
        (b"\x1b]52", b"", b";c;qqqq"),
        (b"\x1b]52;c;dGVz", b"", b"qqqq"),
    ] {
        let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
        cancel_clipboard_query(&mut writer, &mut reader, before_cancel);

        if !first_chunk.is_empty() {
            writer.write(first_chunk).unwrap();
            // Exceed the normal Escape and Alt timeouts.
            thread::sleep(Duration::from_millis(150));
        }
        // The reply's ST arrives after cancellation and is split across
        // writes. Only the real x may dismiss the demo.
        writer.write(late_reply).unwrap();
        writer.write(b"\x1b").unwrap();
        writer.write(b"\\x").unwrap();
        let output = wait_for_output_after(&mut reader, b"\x1bc", b"Feature");
        assert_eq!(
            output.windows(2).filter(|bytes| *bytes == b"\x1bc").count(),
            1
        );
        writer.write(b"r").unwrap();
        wait_for_output(&mut reader, b"\x1b[c");
        writer.write(b"\x1b[?63;4;7cq").unwrap();
        wait_for_successful_exit(&status);
    }
}

#[test]
fn escape_returns_from_the_demo_after_clipboard_cancellation() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
    cancel_clipboard_query(&mut writer, &mut reader, b"");

    writer.write(b"\x1b").unwrap();
    wait_for_output(&mut reader, b"Feature");
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn paste_and_focus_does_not_display_a_reply_to_a_cancelled_clipboard_query() {
    for after_recovery in [false, true] {
        let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
        cancel_clipboard_query(&mut writer, &mut reader, b"");
        writer.write(b"x").unwrap();
        writer.write(&open_demo(DemoId::PasteFocus)).unwrap();
        let mut output = wait_for_output(&mut reader, b"\x1b[?1004h\x1b[?2004h");

        if after_recovery {
            // Raw capture releases a lone Escape once the recovery window ends.
            writer.write(b"\x1b").unwrap();
            output.extend(wait_for_output(&mut reader, b"  \\x1b\r\n"));
        }

        writer.write(b"first").unwrap();
        output.extend(wait_for_output(&mut reader, b"  first\r\n"));
        writer.write(b"\x1b]52").unwrap();
        thread::sleep(Duration::from_millis(150));
        writer
            .write(b";c;Q2xpcGJvYXJkU2VudGluZWw=\x07\x1b[I")
            .unwrap();
        output.extend(wait_for_output(&mut reader, b"\\x1b[I\r\n"));

        writer.write(b"q").unwrap();
        output.extend(wait_for_output_after(
            &mut reader,
            b"\x1b[?1004;2004r",
            b"\x1b[?2004h",
        ));
        writer.write(b"q").unwrap();
        output.extend(wait_for_output(&mut reader, b"\x1b[?1049l"));
        wait_for_successful_exit(&status);

        for leaked in [
            b"\x1b]52".as_slice(),
            b"\\x1b]52",
            b";c;",
            b"Q2xpcGJvYXJkU2VudGluZWw=",
        ] {
            assert!(
                !output.windows(leaked.len()).any(|bytes| bytes == leaked),
                "clipboard reply leaked: {:?}",
                String::from_utf8_lossy(&output)
            );
        }
    }
}

#[test]
fn paste_and_focus_displays_a_lone_escape_after_clipboard_cancellation() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
    cancel_clipboard_query(&mut writer, &mut reader, b"");
    writer.write(b"x").unwrap();
    writer.write(&open_demo(DemoId::PasteFocus)).unwrap();
    wait_for_output(&mut reader, b"\x1b[?1004h\x1b[?2004h");

    writer.write(b"\x1b").unwrap();
    wait_for_output(&mut reader, b"  \\x1b\r\n");
    writer.write(b"\x1b[I").unwrap();
    wait_for_output(&mut reader, b"  \\x1b[I\r\n");

    writer.write(b"q").unwrap();
    wait_for_output_after(&mut reader, b"\x1b[?1004;2004r", b"\x1b[?2004h");
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn paste_and_focus_stops_before_displaying_an_expired_clipboard_header() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
    cancel_clipboard_query(&mut writer, &mut reader, b"");
    writer.write(b"x").unwrap();
    writer.write(&open_demo(DemoId::PasteFocus)).unwrap();
    wait_for_output(&mut reader, b"\x1b[?1004h\x1b[?2004h");

    writer.write(b"before\x1b]").unwrap();
    wait_for_output(&mut reader, b"  before\r\n");
    // The reply resumes after the two-second recovery deadline. The demo
    // must stop before either the prefix or the payload reaches its display.
    thread::sleep(Duration::from_secs(2));
    let _ = writer.write(b"52;c;lateqqqq\x07");
    let output = wait_for_output_after(
        &mut reader,
        b"\x1b[?1049l",
        b"restart selftest41 after the terminal finishes sending it",
    );
    assert!(!output.windows(5).any(|bytes| bytes == b"\\x1b]"));
    assert!(!output.windows(8).any(|bytes| bytes == b"lateqqqq"));
    wait_for_failed_exit(&status);
}

#[test]
fn paste_and_focus_bounds_its_preview_and_quits_after_a_megabyte_paste() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    answer_da1(&mut writer, &mut reader);
    writer.write(&open_demo(DemoId::PasteFocus)).unwrap();
    wait_for_output(&mut reader, b"\x1b[?1004h\x1b[?2004h");

    writer.write(b"\x1b[200~").unwrap();
    for _ in 0..256 {
        writer.write(&[b'q'; 4096]).unwrap();
    }
    writer.write(b"\x1b[201~").unwrap();
    let output = wait_for_output(&mut reader, b" bytes omitted]");
    assert!(output.len() < 64 * 1024, "redrew {} bytes", output.len());
    assert!(!output.windows(1024).any(|bytes| bytes == [b'q'; 1024]));

    // The first key exits the demo. The second must still reach the menu.
    writer.write(b"qq").unwrap();
    wait_for_output_after(&mut reader, b"\x1b[?1004;2004r", b"\x1b[?1049l");
    wait_for_successful_exit(&status);
}

#[test]
fn an_unterminated_cancelled_clipboard_reply_exits_and_restores_the_terminal() {
    for (before_cancel, late_reply) in [
        (b"\x1b]52;c;dGVz".as_slice(), b"qqqq".as_slice()),
        (b"".as_slice(), b"\x1b]52;c;qqqq".as_slice()),
        (b"".as_slice(), b"\x1b]".as_slice()),
        (b"".as_slice(), b"\x1b]52".as_slice()),
    ] {
        let (_pty, mut writer, mut reader, status) = spawn_selftest(&["--disposable-terminal"]);
        cancel_clipboard_query(&mut writer, &mut reader, before_cancel);
        writer.write(late_reply).unwrap();

        let output = wait_for_output_after(
            &mut reader,
            b"\x1b[?1049l",
            b"restart selftest41 after the terminal finishes sending it",
        );
        let cleanup = output
            .windows(8)
            .position(|bytes| bytes == b"\x1b[?1049l")
            .unwrap();
        assert_eq!(
            output[..cleanup]
                .windows(2)
                .filter(|bytes| *bytes == b"\x1bc")
                .count(),
            1
        );
        wait_for_failed_exit(&status);
    }
}

#[test]
fn unicode_input_during_a_reprobe_is_not_taken_for_c1_replies() {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    answer_da1(&mut writer, &mut reader);
    wait_for_output(&mut reader, b"Feature");
    // The menu can read the UTF-8 lead byte in the same batch as r.
    writer.write(b"r\xc3").unwrap();
    wait_for_output(&mut reader, b"\x1b[c");
    writer
        .write(b"\x9d52;\xc3\x901$s\xc3\x9b?63;4;7c\x9b?65;4;7c")
        .unwrap();
    writer.write(&open_demo(DemoId::LineAttrs)).unwrap();
    wait_for_line_attributes(&mut reader);
    writer.write(b"q").unwrap();
    wait_for_output(&mut reader, b"Feature");
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

#[test]
fn an_unterminated_dcs_reply_exits_and_restores_the_terminal() {
    for late in [false, true] {
        let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
        answer_da1(&mut writer, &mut reader);
        writer.write(&open_demo(DemoId::Identity)).unwrap();
        for (query, reply) in [
            (b"\x1b[c".as_slice(), b"\x1b[?63;4;7c".as_slice()),
            (b"\x1b[5n", b"\x1b[0n"),
            (b"\x1b[6n", b"\x1b[6;11R"),
            (b"\x1b[?6$p", b"\x1b[?6;2$y"),
        ] {
            wait_for_output(&mut reader, query);
            writer.write(reply).unwrap();
        }
        wait_for_output(&mut reader, b"\x1bP$q\"p\x1b\\");
        if !late {
            writer.write(b"\x1bP1$r63;1\"p").unwrap();
        }
        wait_for_output(&mut reader, b"Press any key to return to selftest41.");
        if late {
            writer.write(b"\x1bP1$r63;1\"p").unwrap();
        }
        writer.write(b"qqqq").unwrap();
        wait_for_output_after(
            &mut reader,
            b"\x1b[?1049l",
            b"DCS reply did not terminate; restart selftest41",
        );
        wait_for_failed_exit(&status);
    }
}

fn assert_reprobe_keys_open_line_attributes(
    startup_reply_and_keys: &[u8],
    reprobe_reply_and_keys: &[u8],
) {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(startup_reply_and_keys).unwrap();
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(reprobe_reply_and_keys).unwrap();
    wait_for_line_attributes(&mut reader);
    writer.write(b"q").unwrap();
    wait_for_output(&mut reader, b"Feature");
    writer.write(b"q").unwrap();
    wait_for_successful_exit(&status);
}

fn wait_for_line_attributes(reader: &mut PtyReader) {
    wait_for_output_after(reader, b"\x1b#6", b"Press any key to return to selftest41.");
}

fn assert_reprobe_after_demo(
    id: DemoId,
    setup_modes: &[u8],
    input: &[u8],
    preview: &[u8],
    restore_modes: &[u8],
) {
    let (_pty, mut writer, mut reader, status) = spawn_selftest(&[]);
    answer_da1(&mut writer, &mut reader);
    wait_for_output(&mut reader, b"Feature");

    writer.write(&open_demo(id)).unwrap();
    wait_for_output(&mut reader, setup_modes);
    writer.write(input).unwrap();
    wait_for_output(&mut reader, preview);
    writer.write(b"q").unwrap();
    let output = wait_for_output_after(&mut reader, restore_modes, b"Feature");
    assert!(!output.windows(4).any(|bytes| bytes == b"\x1b[6n"));

    writer.write(b"r").unwrap();
    wait_for_output(&mut reader, b"\x1b[c");
    writer.write(b"\x1b[?63;4;7cq").unwrap();
    wait_for_successful_exit(&status);
}

#[track_caller]
fn wait_for_exit(status: &mpsc::Receiver<Option<ExitStatus>>) -> ExitStatus {
    status
        .recv_timeout(Duration::from_secs(5))
        .expect("selftest41 did not exit")
        .expect("selftest41 exit status was unavailable")
}

#[track_caller]
fn wait_for_successful_exit(status: &mpsc::Receiver<Option<ExitStatus>>) {
    let exit = wait_for_exit(status);
    assert!(exit.success(), "{exit}");
}

#[track_caller]
fn wait_for_failed_exit(status: &mpsc::Receiver<Option<ExitStatus>>) {
    let exit = wait_for_exit(status);
    assert_eq!(exit.signal(), None);
    assert_eq!(exit.exit_code(), 1);
}

fn answer_da1(
    writer: &mut PtyWriter,
    reader: &mut PtyReader,
) {
    wait_for_output(reader, b"\x1b[c");
    writer.write(b"\x1b[?63;4;7c").unwrap();
}

fn cancel_clipboard_query(
    writer: &mut PtyWriter,
    reader: &mut PtyReader,
    before_cancel: &[u8],
) {
    answer_da1(writer, reader);
    writer.write(&open_demo(DemoId::OscShell)).unwrap();
    wait_for_output(reader, b"\x1b]52;c;?\x07");
    writer.write(before_cancel).unwrap();
    writer.write(b"\x03").unwrap();
    wait_for_output_after(
        reader,
        b"OSC 52 ?: <no reply>",
        b"Press any key to return to selftest41.",
    );
}

fn spawn_selftest(
    args: &[&str]
) -> (
    Pty,
    PtyWriter,
    PtyReader,
    mpsc::Receiver<Option<ExitStatus>>,
) {
    let (completed, status) = mpsc::channel();
    let environment = [("TERM".into(), "xterm-256color".into())];
    let command = std::iter::once(env!("CARGO_BIN_EXE_selftest41"))
        .chain(args.iter().copied())
        .map(Into::into)
        .collect();
    let (pty, writer, reader) = Pty::spawn_with_options(
        1u64,
        TEST_GEOMETRY,
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(command)),
            environment: Some(&environment),
            ..PtyLaunchOptions::default()
        },
        Arc::new(OnceLock::from(thread::current())),
        move |_, exit| {
            let _ = completed.send(exit);
        },
    )
    .unwrap();
    (pty, writer, reader, status)
}

fn wait_for_output(
    reader: &mut PtyReader,
    expected: &[u8],
) -> Vec<u8> {
    wait_for_output_after(reader, b"", expected)
}

fn wait_for_output_after(
    reader: &mut PtyReader,
    prefix: &[u8],
    expected: &[u8],
) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    while Instant::now() < deadline {
        reader.clear_pending();
        let ended = reader.output_ended();
        let mut bytes = [0; 1024];
        let read = reader.read(&mut bytes);
        output.extend_from_slice(&bytes[..read]);
        let start = if prefix.is_empty() {
            Some(0)
        } else {
            output
                .windows(prefix.len())
                .position(|bytes| bytes == prefix)
                .map(|pos| pos + prefix.len())
        };
        if start.is_some_and(|start| {
            output[start..]
                .windows(expected.len())
                .any(|bytes| bytes == expected)
        }) {
            return output;
        }
        if read == 0 {
            if ended {
                break;
            }
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
    panic!(
        "expected {:?} in PTY output: {:?}",
        String::from_utf8_lossy(expected),
        String::from_utf8_lossy(&output[output.len().saturating_sub(1024)..])
    );
}
