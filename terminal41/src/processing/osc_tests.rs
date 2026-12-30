use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clip41::Clipboard;
use clip41::ClipboardKind;
use config41::PermissionPolicy;

use super::PARSE_SLICE;
use super::TerminalProcessor;
use crate::CommandMeta;
use crate::Terminal;
use crate::test_support::TestTerm;

const FILE_BEGIN: &[u8] = b"\x1b]5113;id=t;ac=send;q=2\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07";
const FILE_FIRST: &[u8] = b"\x1b]5113;id=t;ac=data;fid=f;d=QQ==\x07";
const FILE_MIDDLE: &[u8] = b"\x1b]5113;id=t;ac=data;fid=f;d=Qg==\x1b\\";
const FILE_FINAL: &[u8] = b"\x1b]5113;id=t;ac=end_data;fid=f;d=Qw==\x07";
const SIBLING_BEGIN: &[u8] = b"\x1b]5113;id=t;ac=file;fid=g;n=Yg==\x07\
    \x1b]5113;id=t;ac=data;fid=g;d=WA==\x07";
const SIBLING_FINAL: &[u8] = b"\x1b]5113;id=t;ac=end_data;fid=g;d=WVo=\x07";
const WRITE_BEGIN: &[u8] = b"\x1b]5522;type=write:id=w\x07";
const WRITE_FIRST: &[u8] = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QUFB\x07";
const WRITE_MIDDLE: &[u8] = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QkJC\x1b\\";
const WRITE_FINAL: &[u8] = b"\x1b]5522;type=wdata\x07";
const WRITE_DONE: &[u8] = b"\x1b]5522;type=write:status=DONE:id=w\x1b\\";

fn clipboard_terminal() -> Terminal {
    let mut terminal = TestTerm::new_80x24().inner;
    terminal.pane.clipboard = Clipboard::in_memory();
    terminal
        .pane
        .clipboard
        .set(ClipboardKind::Clipboard, "original");
    terminal.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Allow;
    terminal.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Allow;
    terminal
}

#[test]
fn reordered_file_chunks_refresh_deadline_at_split_st() {
    let fields = ["id=t", "ac=data", "d=Qg==", "fid=f"];
    for first in 0..fields.len() {
        for second in 1..fields.len() {
            for third in 2..fields.len() {
                let mut ordered = fields;
                ordered.swap(0, first);
                ordered.swap(1, second);
                ordered.swap(2, third);
                let packet = format!("\x1b]5113;{}\x1b\\", ordered.join(";"));
                let packet = packet.as_bytes();
                let st = packet.len() - 2;
                for split in 0..=packet.len() {
                    let mut terminal = TestTerm::new_80x24().inner;
                    let mut processor = TerminalProcessor::new();
                    processor.process_bytes(&mut terminal, FILE_BEGIN);
                    processor.process_bytes(&mut terminal, FILE_FIRST);

                    if split == st + 1 {
                        // Feed ESC on its own so payload length cannot trigger
                        // a refresh.
                        processor.process_bytes(&mut terminal, &packet[..st]);
                        let before_escape =
                            terminal.pane.protocol.kitty_transfers.deadline().unwrap();
                        processor.process_bytes(&mut terminal, &packet[st..split]);
                        let after_escape =
                            terminal.pane.protocol.kitty_transfers.deadline().unwrap();
                        assert!(after_escape > before_escape, "packet {packet:?}");
                        processor.expire_payloads(&mut terminal, before_escape);
                    } else {
                        processor.process_bytes(&mut terminal, &packet[..split]);
                    }
                    processor.process_bytes(&mut terminal, &packet[split..]);
                    let done = processor.process_bytes(&mut terminal, FILE_FINAL);
                    let [download] = done.iterm_downloads.as_slice() else {
                        panic!("expected one download for packet {packet:?}, split {split}");
                    };
                    assert_eq!(download.bytes, b"ABC", "packet {packet:?}, split {split}");
                }
            }
        }
    }
}

#[test]
fn empty_clipboard_representation_without_separator_refreshes_at_split_st() {
    const HTML: &[u8] = b"\x1b]5522;type=wdata:id=w:mime=dGV4dC9odG1s\x1b\\";
    const LIST: &[u8] = b"\x1b]5522;type=read;Lg==\x07";
    let st = HTML.len() - 2;
    for split in 0..=HTML.len() {
        let mut terminal = clipboard_terminal();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, WRITE_BEGIN);
        processor.process_bytes(&mut terminal, WRITE_FIRST);
        let original = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
        if split == st + 1 {
            processor.process_bytes(&mut terminal, &HTML[..st]);
            assert_eq!(
                terminal.pane.protocol.kitty_clipboard.deadline(),
                Some(original)
            );
            processor.process_bytes(&mut terminal, &HTML[st..split]);
            assert!(terminal.pane.protocol.kitty_clipboard.deadline().unwrap() > original);
            processor.expire_payloads(&mut terminal, original);
        } else {
            processor.process_bytes(&mut terminal, &HTML[..split]);
        }
        processor.process_bytes(&mut terminal, &HTML[split..]);
        let created = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
        processor.process_bytes(&mut terminal, &HTML[..split]);
        assert_eq!(
            terminal.pane.protocol.kitty_clipboard.deadline(),
            Some(created)
        );
        processor.process_bytes(&mut terminal, &HTML[split..]);
        assert_eq!(
            terminal.pane.protocol.kitty_clipboard.deadline(),
            Some(created)
        );
        assert_eq!(
            processor
                .process_bytes(&mut terminal, WRITE_FINAL)
                .host_bytes,
            WRITE_DONE,
            "split {split}"
        );
        assert_eq!(
            processor.process_bytes(&mut terminal, LIST).host_bytes,
            concat!(
                "\x1b]5522;type=read:status=OK\x1b\\",
                "\x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbiB0ZXh0L2h0bWw=\x1b\\",
                "\x1b]5522;type=read:status=DONE\x1b\\",
            )
            .as_bytes(),
            "split {split}"
        );
        assert_eq!(
            terminal
                .pane
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("AAA"),
            "split {split}"
        );
    }
}

#[test]
fn expired_partial_osc_cancels_once_and_allows_subsequent_transfers() {
    for (begin, initial, middle, last) in [
        (FILE_BEGIN, FILE_FIRST, FILE_MIDDLE, FILE_FINAL),
        (WRITE_BEGIN, WRITE_FIRST, WRITE_MIDDLE, WRITE_FINAL),
    ] {
        let mut terminal = clipboard_terminal();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, begin);
        processor.process_bytes(&mut terminal, initial);
        let split = middle.len() - 2;
        processor.process_bytes(&mut terminal, &middle[..split]);
        let deadline = processor.payload_deadline(&terminal).unwrap();
        processor.expire_payloads(&mut terminal, deadline);
        // Trailing terminator finishes the already-cancelled discarded OSC.
        let canceled = processor.process_bytes(&mut terminal, &middle[split..]);
        assert!(canceled.iterm_downloads.is_empty());
        assert!(canceled.host_bytes.is_empty());

        let stale = processor.process_bytes(&mut terminal, last);
        assert!(stale.iterm_downloads.is_empty());
        assert_eq!(stale.host_bytes, b"", "last packet {last:?}");

        processor.process_bytes(&mut terminal, begin);
        processor.process_bytes(&mut terminal, initial);
        let completed = processor.process_bytes(&mut terminal, last);
        if begin == FILE_BEGIN {
            assert_eq!(completed.iterm_downloads[0].bytes, b"AC");
        } else {
            assert_eq!(completed.host_bytes, WRITE_DONE);
        }
    }
}

#[test]
fn expired_file_chunk_with_delayed_st_preserves_active_sibling() {
    let mut terminal = TestTerm::new_80x24().inner;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, FILE_BEGIN);
    processor.process_bytes(&mut terminal, FILE_FIRST);
    processor.process_bytes(&mut terminal, SIBLING_BEGIN);
    processor.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=data;d=Qg==;fid=f\x1b");
    let deadline = processor.frames[0].string_deadline.unwrap();
    // Keep the sibling alive across the expired chunk's deadline.
    let sibling_deadline = deadline + std::time::Duration::from_secs(1);
    let sibling_payload = b"5113;id=t;ac=data;fid=g;d=Vw==";
    let sibling_guard = crate::osc::PendingOscGuard::capture(&terminal.pane, sibling_payload);
    sibling_guard.refresh_deadline(
        sibling_payload,
        true,
        &mut terminal.pane.protocol,
        sibling_deadline,
    );
    processor.expire_payloads(&mut terminal, deadline);
    processor.process_bytes(&mut terminal, b"\\");

    let sibling = processor.process_bytes(&mut terminal, SIBLING_FINAL);
    let [download] = sibling.iterm_downloads.as_slice() else {
        panic!("expected the active sibling to complete after the delayed ST");
    };
    assert_eq!(download.bytes, b"XYZ");
    let canceled = processor.process_bytes(&mut terminal, FILE_FINAL);
    assert!(canceled.iterm_downloads.is_empty());
}

#[test]
fn malformed_file_packets_without_data_action_preserve_transfers_at_every_boundary() {
    for packet in [
        b"\x1b]5113;ac=send\x1b\\".as_slice(),
        b"\x1b]5113;fid=f;d=Qg==\x1b\\",
    ] {
        for split in 0..=packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, FILE_BEGIN);
            processor.process_bytes(&mut terminal, FILE_FIRST);
            processor.process_bytes(&mut terminal, &packet[..split]);
            processor.process_bytes(&mut terminal, &packet[split..]);
            let done = processor.process_bytes(&mut terminal, FILE_FINAL);
            let [download] = done.iterm_downloads.as_slice() else {
                panic!("expected one download for packet {packet:?}, split {split}");
            };
            assert_eq!(download.bytes, b"AC", "packet {packet:?}, split {split}");
        }
    }
}

#[test]
fn malformed_file_data_without_a_session_id_invalidates_at_every_boundary() {
    for packet in [
        b"\x1b]5113;ac=data;fid=f;d=Qg==\x07".as_slice(),
        b"\x1b]5113;ac=data;fid=f;d=Qg==\x1b\\",
        b"\x1b]5113;ac=end_data;fid=f;d=Qg==\x1b\\",
    ] {
        for split in 0..=packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, FILE_BEGIN);
            processor.process_bytes(&mut terminal, FILE_FIRST);
            processor.process_bytes(&mut terminal, &packet[..split]);
            processor.process_bytes(&mut terminal, &packet[split..]);
            let done = processor.process_bytes(&mut terminal, FILE_FINAL);
            assert!(
                done.iterm_downloads.is_empty(),
                "packet {packet:?}, split {split}"
            );
        }
    }
}

#[test]
fn malformed_file_chunks_preserve_siblings_at_every_boundary() {
    for packet in [
        b"\x1b]5113;id=t;ac=data;broken;fid=f;d=Qg==\x1b\\".as_slice(),
        b"\x1b]5113;id=t;ac=data;d=Qg==;d=RA==;fid=f\x1b\\",
    ] {
        for split in 0..=packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, FILE_BEGIN);
            processor.process_bytes(&mut terminal, FILE_FIRST);
            processor.process_bytes(&mut terminal, SIBLING_BEGIN);
            processor.process_bytes(&mut terminal, &packet[..split]);
            processor.process_bytes(&mut terminal, &packet[split..]);

            let failed = processor.process_bytes(&mut terminal, FILE_FINAL);
            assert!(
                failed.iterm_downloads.is_empty(),
                "packet {packet:?}, split {split}"
            );
            let completed = processor.process_bytes(&mut terminal, SIBLING_FINAL);
            let [download] = completed.iterm_downloads.as_slice() else {
                panic!("expected sibling download for packet {packet:?}, split {split}");
            };
            assert_eq!(download.bytes, b"XYZ", "packet {packet:?}, split {split}");
        }
    }
}

#[test]
fn canceled_file_chunks_use_the_full_prefix_at_every_boundary() {
    for (packet, sibling_bytes) in [
        (
            b"\x1b]5113;id=t;ac=data;broken;fid=f;d=Qg==\x18".as_slice(),
            Some(b"XYZ".as_slice()),
        ),
        (b"\x1b]5113;id=t;ac=data;fid=f;d=Qg==;fid=g;\x18", None),
        (
            b"\x1b]5113;id=t;ac=data;d=Qg==;fid=f\x1b\x18",
            Some(b"XYZ".as_slice()),
        ),
        (b"\x1b]5113;id=t;ac=data;fid=f;d=Qg==;fid=g\x1b\x18", None),
    ] {
        // The endpoints also exercise an unsplit packet.
        for split in 0..=packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, FILE_BEGIN);
            processor.process_bytes(&mut terminal, FILE_FIRST);
            processor.process_bytes(&mut terminal, SIBLING_BEGIN);
            processor.process_bytes(&mut terminal, &packet[..split]);
            processor.process_bytes(&mut terminal, &packet[split..]);

            let canceled = processor.process_bytes(&mut terminal, FILE_FINAL);
            assert!(
                canceled.iterm_downloads.is_empty(),
                "packet {packet:?}, split {split}"
            );
            let sibling = processor.process_bytes(&mut terminal, SIBLING_FINAL);
            assert_eq!(
                sibling
                    .iterm_downloads
                    .first()
                    .map(|file| file.bytes.as_slice()),
                sibling_bytes,
                "packet {packet:?}, split {split}"
            );
        }
    }
}

#[test]
fn interrupted_large_file_chunk_preserves_the_finished_files_sibling() {
    check_interrupted_large_file_chunk(b"id=t;ac=data;d=", b";q=2;fid=f;", Some(b"XYZ"));
}

#[test]
fn interrupted_large_file_chunk_cancels_both_conflicting_targets() {
    check_interrupted_large_file_chunk(b"id=t;ac=data;fid=f;d=", b";q=2;fid=g;", None);
}

fn check_interrupted_large_file_chunk(
    head: &[u8],
    tail: &[u8],
    sibling_bytes: Option<&[u8]>,
) {
    let prefix_len = vtepp::STRING_PREFIX_LEN;
    let command_prefix_end = b"\x1b]".len() + prefix_len;
    let max_packet_bytes = osc41::MAX_KITTY_TRANSFER_PACKET_BYTES;
    let command = "5113";
    // The command can extend three bytes past the prefix when its first
    // nonzero digit is the last byte in the prefix.
    for (command_width, packet_bytes) in [
        (command.len(), max_packet_bytes - 1),
        (prefix_len, max_packet_bytes),
        (prefix_len + 1, max_packet_bytes),
        (prefix_len + 2, max_packet_bytes),
        (prefix_len + 3, max_packet_bytes),
    ] {
        let zeros = "0".repeat(command_width - command.len());
        let header = format!("\x1b]{zeros}{command};");
        let payload_end = header.len() + packet_bytes;
        let tail_start = payload_end - tail.len();
        let mut packet = header.into_bytes();
        packet.extend_from_slice(head);
        packet.resize(tail_start, b'A');
        // The final semicolon marks the file ID as complete on CAN or SUB.
        packet.extend_from_slice(tail);

        for ending in [b"\x18".as_slice(), b"\x1a", b"\x1b\x18", b"\x1b\x1a"] {
            packet.extend_from_slice(ending);
            for split in [
                0,
                command_prefix_end - 1,
                command_prefix_end,
                command_prefix_end + 1,
                tail_start + 1,
                payload_end,
                packet.len() - 1,
            ] {
                for file_finished in [true, false] {
                    let case = format!(
                        "command length {command_width}, ending {ending:?}, split {split}, \
                         finished file {file_finished}"
                    );
                    let mut terminal = TestTerm::new_80x24().inner;
                    let mut processor = TerminalProcessor::new();
                    processor.process_bytes(&mut terminal, FILE_BEGIN);
                    processor.process_bytes(&mut terminal, FILE_FIRST);
                    processor.process_bytes(&mut terminal, SIBLING_BEGIN);
                    if file_finished {
                        let finished = processor.process_bytes(&mut terminal, FILE_FINAL);
                        assert_eq!(finished.iterm_downloads[0].bytes, b"AC", "{case}");
                    }

                    processor.process_bytes(&mut terminal, &packet[..split]);
                    let interrupted = processor.process_bytes(&mut terminal, &packet[split..]);
                    assert!(interrupted.iterm_downloads.is_empty(), "{case}");
                    let sibling = processor.process_bytes(&mut terminal, SIBLING_FINAL);
                    let downloads: Vec<_> = sibling
                        .iterm_downloads
                        .iter()
                        .map(|file| file.bytes.as_slice())
                        .collect();
                    assert_eq!(downloads.as_slice(), sibling_bytes.as_slice(), "{case}");
                    let canceled = processor.process_bytes(&mut terminal, FILE_FINAL);
                    assert!(canceled.iterm_downloads.is_empty(), "{case}");
                }
            }
            packet.truncate(payload_end);
        }
    }
}

#[test]
fn overflowing_file_chunks_preserve_unaffected_siblings() {
    for (head, tail, sibling_bytes) in [
        (
            b"\x1b]5113;id=t;ac=data;broken;".as_slice(),
            b"fid=f;d=".as_slice(),
            Some(b"XYZ".as_slice()),
        ),
        (
            b"\x1b]5113;id=t;ac=data;fid=f;",
            b"d=Qg==;fid=g;padding=",
            None,
        ),
    ] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, FILE_BEGIN);
        processor.process_bytes(&mut terminal, FILE_FIRST);
        processor.process_bytes(&mut terminal, SIBLING_BEGIN);
        processor.process_bytes(&mut terminal, head);
        let mut overflow = tail.to_vec();
        overflow.resize(vtepp::STRING_PREFIX_LEN, b'A');
        processor.process_bytes(&mut terminal, &overflow);
        processor.process_bytes(&mut terminal, b"\x1b\\");

        let canceled = processor.process_bytes(&mut terminal, FILE_FINAL);
        assert!(canceled.iterm_downloads.is_empty(), "tail {tail:?}");
        let sibling = processor.process_bytes(&mut terminal, SIBLING_FINAL);
        assert_eq!(
            sibling
                .iterm_downloads
                .first()
                .map(|file| file.bytes.as_slice()),
            sibling_bytes,
            "tail {tail:?}"
        );
    }
}

#[test]
fn missing_file_id_replies_match_with_bel_and_split_or_unsplit_st() {
    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Bel,
        St,
        SplitSt,
        Aborted,
    }

    let invalid = b"\x1b]5113;ac=status;id=t;st=RUlOVkFM\x1b\\".as_slice();
    for action in ["data", "end_data"] {
        let packet = format!("\x1b]5113;id=t;ac={action};d=Qg==");
        for quiet in 0..=2 {
            let begin = format!(
                "\x1b]5113;id=t;ac=send;q={quiet}\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07"
            );
            for ending in [Ending::Bel, Ending::St, Ending::SplitSt, Ending::Aborted] {
                let mut terminal = TestTerm::new_80x24().inner;
                let mut processor = TerminalProcessor::new();
                processor.process_bytes(&mut terminal, begin.as_bytes());
                processor.process_bytes(&mut terminal, FILE_FIRST);
                let case = format!("action {action}, quiet {quiet}, ending {ending:?}");
                let result =
                    match ending {
                        Ending::Bel => processor
                            .process_bytes(&mut terminal, format!("{packet}\x07").as_bytes()),
                        Ending::St => processor
                            .process_bytes(&mut terminal, format!("{packet}\x1b\\").as_bytes()),
                        Ending::SplitSt | Ending::Aborted => {
                            let partial = processor
                                .process_bytes(&mut terminal, format!("{packet}\x1b").as_bytes());
                            assert!(partial.host_bytes.is_empty(), "{case}");
                            let tail = if matches!(ending, Ending::Aborted) {
                                b"\x18"
                            } else {
                                b"\\"
                            };
                            processor.process_bytes(&mut terminal, tail)
                        }
                    };
                let expected =
                    if quiet < 2 && matches!(ending, Ending::Bel | Ending::St | Ending::SplitSt) {
                        invalid
                    } else {
                        b""
                    };
                assert_eq!(result.host_bytes, expected, "{case}");
                assert!(result.iterm_downloads.is_empty(), "{case}");

                let completed = processor.process_bytes(&mut terminal, FILE_FINAL);
                assert!(completed.iterm_downloads.is_empty(), "{case}");
                assert!(completed.host_bytes.is_empty(), "{case}");
            }
        }
    }
}

#[test]
fn overflowing_file_chunk_cancels_active_transfer() {
    let mut packet = b"\x1b]5113;id=t;ac=data;d=".to_vec();
    packet.resize(vtepp::STRING_PREFIX_LEN, b'A');
    packet.extend_from_slice(b";fid=f;ignored=padding");
    let (prefix, overflow) = packet.split_at(vtepp::STRING_PREFIX_LEN);
    let mut terminal = TestTerm::new_80x24().inner;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, FILE_BEGIN);
    processor.process_bytes(&mut terminal, FILE_FIRST);
    let deadline = terminal.pane.protocol.kitty_transfers.deadline();
    for bytes in prefix.chunks(PARSE_SLICE) {
        processor.process_bytes(&mut terminal, bytes);
    }
    assert_eq!(terminal.pane.protocol.kitty_transfers.deadline(), deadline);
    processor.process_bytes(&mut terminal, overflow);
    processor.process_bytes(&mut terminal, b"\x1b\\");
    let stale = processor.process_bytes(&mut terminal, FILE_FINAL);
    assert!(stale.iterm_downloads.is_empty());

    processor.process_bytes(&mut terminal, FILE_BEGIN);
    processor.process_bytes(&mut terminal, FILE_MIDDLE);
    let completed = processor.process_bytes(&mut terminal, FILE_FINAL);
    assert_eq!(completed.iterm_downloads[0].bytes, b"BC");
}

#[test]
fn overflowing_clipboard_chunk_cancels_active_write() {
    let mut packet = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==:ignored=".to_vec();
    packet.resize(vtepp::STRING_PREFIX_LEN + 2, b'A');
    let limit = osc41::command_limit(&packet[2..]);
    packet.resize(limit + 2, b'A');
    packet.extend_from_slice(b";QkJC");
    let (prefix, overflow) = packet.split_at(limit + 2);
    let mut terminal = clipboard_terminal();
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, WRITE_BEGIN);
    processor.process_bytes(&mut terminal, WRITE_FIRST);
    let deadline = terminal.pane.protocol.kitty_clipboard.deadline();
    for bytes in prefix.chunks(PARSE_SLICE) {
        processor.process_bytes(&mut terminal, bytes);
    }
    assert_eq!(terminal.pane.protocol.kitty_clipboard.deadline(), deadline);
    processor.process_bytes(&mut terminal, overflow);
    processor.process_bytes(&mut terminal, b"\x1b\\");
    let stale = processor.process_bytes(&mut terminal, WRITE_FINAL);
    assert!(stale.host_bytes.is_empty());
    assert_eq!(
        terminal
            .pane
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("original")
    );

    processor.process_bytes(&mut terminal, WRITE_BEGIN);
    processor.process_bytes(&mut terminal, WRITE_MIDDLE);
    let completed = processor.process_bytes(&mut terminal, WRITE_FINAL);
    assert_eq!(completed.host_bytes, WRITE_DONE);
    assert_eq!(
        terminal
            .pane
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("BBB")
    );
}

#[test]
fn empty_final_file_chunks_refresh_the_deadline_at_split_st() {
    for end in [
        b"\x1b]5113;id=t;ac=end_data;fid=f".as_slice(),
        b"\x1b]5113;id=t;ac=end_data;d=;fid=f",
    ] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, FILE_BEGIN);
        processor.process_bytes(&mut terminal, FILE_FIRST);
        let original = terminal.pane.protocol.kitty_transfers.deadline().unwrap();
        processor.process_bytes(&mut terminal, end);
        assert_eq!(
            terminal.pane.protocol.kitty_transfers.deadline(),
            Some(original)
        );
        processor.process_bytes(&mut terminal, b"\x1b");
        processor.expire_payloads(&mut terminal, original);
        let completed = processor.process_bytes(&mut terminal, b"\\");
        assert_eq!(completed.iterm_downloads[0].bytes, b"A", "packet {end:?}");
    }
}

#[test]
fn empty_final_clipboard_chunk_refreshes_the_deadline_at_split_st() {
    let mut terminal = clipboard_terminal();
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, WRITE_BEGIN);
    processor.process_bytes(&mut terminal, WRITE_FIRST);
    let original = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
    processor.process_bytes(&mut terminal, b"\x1b]5522;type=wdata");
    assert_eq!(
        terminal.pane.protocol.kitty_clipboard.deadline(),
        Some(original)
    );
    processor.process_bytes(&mut terminal, b"\x1b");
    processor.expire_payloads(&mut terminal, original);
    let completed = processor.process_bytes(&mut terminal, b"\\");
    assert_eq!(completed.host_bytes, WRITE_DONE);
    assert_eq!(
        terminal
            .pane
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("AAA")
    );
}

#[test]
fn identifiable_file_data_refreshes_the_deadline_through_trailing_fields() {
    for packet in [
        b"\x1b]5113;id=t;ac=end_data;fid=f;d=QQ==;q=2\x1b\\".as_slice(),
        b"\x1b]5113;d=QQ==;id=t;ac=end_data;fid=f;q=2\x07",
    ] {
        for split in 0..=packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, FILE_BEGIN);
            let deadline = processor.payload_deadline(&terminal).unwrap();
            let active_from = if packet.starts_with(b"\x1b]5113;d=") {
                b"\x1b]5113;d=QQ==;id=t;ac=end_data;fid=f;".len()
            } else {
                b"\x1b]5113;id=t;ac=end_data;fid=f;d=Q".len()
            };
            let first = processor.process_bytes(&mut terminal, &packet[..split]);
            processor.expire_payloads(&mut terminal, deadline);
            let last = processor.process_bytes(&mut terminal, &packet[split..]);
            let downloads: Vec<_> = first
                .iterm_downloads
                .into_iter()
                .chain(last.iterm_downloads)
                .collect();
            if split >= active_from {
                assert_eq!(downloads[0].bytes, b"A", "split {split}");
            } else {
                assert!(downloads.is_empty(), "split {split}");
            }
        }
    }
}

#[test]
fn empty_clipboard_chunks_only_refresh_the_deadline_for_a_new_mime_type() {
    let empty = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;\x1b\\";
    for split in 0..=empty.len() {
        let mut terminal = clipboard_terminal();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, WRITE_BEGIN);
        let original = processor.payload_deadline(&terminal).unwrap();
        processor.process_bytes(&mut terminal, &empty[..split]);
        processor.process_bytes(&mut terminal, &empty[split..]);
        let created = processor.payload_deadline(&terminal).unwrap();
        assert!(created > original, "split {split}");
        for _ in 0..3 {
            processor.process_bytes(&mut terminal, &empty[..split]);
            processor.process_bytes(&mut terminal, &empty[split..]);
            assert_eq!(
                processor.payload_deadline(&terminal),
                Some(created),
                "split {split}"
            );
        }
        assert_eq!(
            processor
                .process_bytes(&mut terminal, WRITE_FINAL)
                .host_bytes,
            WRITE_DONE
        );
        assert_eq!(
            terminal
                .pane
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("")
        );

        processor.process_bytes(&mut terminal, WRITE_BEGIN);
        processor.process_bytes(&mut terminal, WRITE_FIRST);
        let last_data = processor.payload_deadline(&terminal).unwrap();
        for _ in 0..3 {
            processor.process_bytes(&mut terminal, &empty[..split]);
            processor.process_bytes(&mut terminal, &empty[split..]);
        }
        processor.expire_payloads(&mut terminal, last_data);
        assert!(
            processor
                .process_bytes(&mut terminal, WRITE_FINAL)
                .host_bytes
                .is_empty()
        );
        assert_eq!(
            terminal
                .pane
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("")
        );
    }
}

#[test]
fn aliases_only_refresh_the_clipboard_deadline_when_added() {
    for (aliases, adds_alias) in [("", false), (" \t\r\n", false), ("text/html", true)] {
        let packet = format!(
            "\x1b]5522;type=walias:id=w:mime=dGV4dC9wbGFpbg==;{}\x1b\\",
            STANDARD.encode(aliases)
        );
        let packet = packet.as_bytes();
        for split in 0..=packet.len() {
            let mut terminal = clipboard_terminal();
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, WRITE_BEGIN);
            processor.process_bytes(&mut terminal, WRITE_FIRST);
            let original = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
            processor.process_bytes(&mut terminal, &packet[..split]);
            if split < packet.len() {
                assert_eq!(
                    terminal.pane.protocol.kitty_clipboard.deadline(),
                    Some(original),
                    "aliases {aliases:?}, split {split}"
                );
            }
            processor.process_bytes(&mut terminal, &packet[split..]);
            let deadline = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
            if adds_alias {
                assert!(deadline > original, "split {split}");
                processor.expire_payloads(&mut terminal, original);
                assert_eq!(
                    processor
                        .process_bytes(&mut terminal, WRITE_FINAL)
                        .host_bytes,
                    WRITE_DONE
                );
                let read =
                    processor.process_bytes(&mut terminal, b"\x1b]5522;type=read;dGV4dC9odG1s\x07");
                assert_eq!(
                    read.host_bytes,
                    concat!(
                        "\x1b]5522;type=read:status=OK\x1b\\",
                        "\x1b]5522;type=read:status=DATA:mime=dGV4dC9odG1s;QUFB\x1b\\",
                        "\x1b]5522;type=read:status=DONE\x1b\\",
                    )
                    .as_bytes()
                );
            } else {
                assert_eq!(deadline, original, "aliases {aliases:?}, split {split}");
                processor.expire_payloads(&mut terminal, original);
                assert!(
                    processor
                        .process_bytes(&mut terminal, WRITE_FINAL)
                        .host_bytes
                        .is_empty()
                );
            }
        }
    }
}

fn osc_split_boundaries(length: usize) -> impl Iterator<Item = usize> {
    // Sweep small packets in full and large packets around both the framing
    // and the read slice boundary.
    (2..length).filter(move |&split| {
        length <= PARSE_SLICE
            || split <= 64
            || split.abs_diff(PARSE_SLICE) <= 8
            || length - split <= 8
    })
}

#[test]
fn split_vscode_directories_respect_metadata_replacement_and_direct_edits() {
    let root = if cfg!(windows) { "C:/" } else { "/" };
    let new_directory: std::sync::Arc<std::path::Path> = PathBuf::from(format!("{root}new")).into();
    for value in ["old".into(), "\\x61".repeat(1200)] {
        let packet = format!("\x1b]633;P;Cwd={root}{value}\x1b\\");
        for split in osc_split_boundaries(packet.len()) {
            for replace in [false, true] {
                let mut terminal = TestTerm::new_80x24().inner;
                let mut processor = TerminalProcessor::new();
                // Use the same directory on both sides of replacement so
                // only the instance distinguishes the two states.
                if replace {
                    terminal.pane.metadata.current_directory = Some(new_directory.clone());
                }
                processor.process_bytes(&mut terminal, &packet.as_bytes()[..split]);
                if replace {
                    terminal.pane.metadata = Default::default();
                }
                terminal.pane.metadata.current_directory = Some(new_directory.clone());
                processor.process_bytes(&mut terminal, &packet.as_bytes()[split..]);
                assert_eq!(
                    terminal.pane.metadata.current_directory.as_ref(),
                    Some(&new_directory),
                    "split {split}, replace {replace}"
                );
            }
        }
    }
}

#[test]
fn split_vscode_commands_respect_metadata_replacement_and_direct_prompt_edits() {
    for value in ["old".into(), "\\x61".repeat(1200)] {
        let packet = format!("\x1b]633;E;{value}\x1b\\");
        for split in osc_split_boundaries(packet.len()) {
            for update in ["replace metadata", "edit command", "move prompt"] {
                let mut terminal = TestTerm::new_80x24().inner;
                let mut processor = TerminalProcessor::new();
                terminal.pane.metadata.current_prompt_row = Some(0);
                let mut command = CommandMeta::new();
                command.untrusted_command_line = Some("new command".into());
                if update != "edit command" {
                    terminal
                        .pane
                        .metadata
                        .command_metas
                        .insert(0, command.clone());
                }
                processor.process_bytes(&mut terminal, &packet.as_bytes()[..split]);
                let prompt = match update {
                    "replace metadata" => {
                        terminal.pane.metadata = Default::default();
                        0
                    }
                    "edit command" => 0,
                    "move prompt" => 1,
                    _ => unreachable!(),
                };
                terminal.pane.metadata.current_prompt_row = Some(prompt);
                terminal.pane.metadata.command_metas.insert(prompt, command);
                processor.process_bytes(&mut terminal, &packet.as_bytes()[split..]);
                assert_eq!(
                    terminal.pane.metadata.command_metas[&prompt]
                        .untrusted_command_line
                        .as_deref(),
                    Some("new command"),
                    "split {split}, {update}"
                );
            }
        }
    }
}

#[test]
fn split_clipboard_reads_are_bound_to_the_protocol_instance() {
    for padding in [0, 3300] {
        let payload = STANDARD.encode(format!("text/plain{}", " ".repeat(padding)));
        let packet = format!("\x1b]5522;type=read:id=r;{payload}\x1b\\");
        for split in osc_split_boundaries(packet.len()) {
            let mut terminal = clipboard_terminal();
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut terminal, &packet.as_bytes()[..split]);
            let permissions = terminal.pane.protocol.feature_permissions.clipboard.clone();
            terminal.pane.protocol = Default::default();
            terminal.pane.protocol.feature_permissions.clipboard = permissions;
            terminal
                .pane
                .clipboard
                .set(ClipboardKind::Clipboard, "replacement");
            let stale = processor.process_bytes(&mut terminal, &packet.as_bytes()[split..]);
            assert!(
                stale.host_bytes.is_empty(),
                "split {split}, padding {padding}"
            );
            assert!(
                stale.clipboard_replies.is_empty(),
                "split {split}, padding {padding}"
            );
        }
    }
}

#[test]
fn replacing_protocol_state_isolates_pending_kitty_transfers_and_writes() {
    for terminator in [b"\x07".as_slice(), b"\x18".as_slice()] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut terminal, FILE_BEGIN);
        processor.process_bytes(&mut terminal, FILE_FIRST);
        processor.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=end_data;fid=f;d=Qw");

        // Swap in a populated replacement protocol state so a stale chunk or
        // cancel would complete, corrupt, or cancel it without PendingOscGuard.
        let mut replacement = TestTerm::new_80x24().inner;
        TerminalProcessor::new().process_bytes(&mut replacement, FILE_BEGIN);
        let replacement_deadline = replacement.pane.protocol.kitty_transfers.deadline();
        terminal.pane.protocol = replacement.pane.protocol;

        // A stale intermediate chunk must not refresh the replacement deadline.
        processor.process_bytes(&mut terminal, b"=");
        assert_eq!(
            terminal.pane.protocol.kitty_transfers.deadline(),
            replacement_deadline
        );
        let stale = processor.process_bytes(&mut terminal, &[b"=".as_slice(), terminator].concat());
        assert!(stale.iterm_downloads.is_empty());
        // The replacement transfer must remain intact and complete cleanly.
        let fresh = processor.process_bytes(&mut terminal, FILE_FINAL);
        assert_eq!(fresh.iterm_downloads.len(), 1);
        assert_eq!(fresh.iterm_downloads[0].bytes, b"C");

        let mut clipboard = clipboard_terminal();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut clipboard, WRITE_BEGIN);
        processor.process_bytes(&mut clipboard, WRITE_FIRST);
        processor.process_bytes(
            &mut clipboard,
            b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;Qk",
        );

        let mut replacement_clipboard = clipboard_terminal();
        TerminalProcessor::new().process_bytes(&mut replacement_clipboard, WRITE_BEGIN);
        let replacement_deadline = replacement_clipboard
            .pane
            .protocol
            .kitty_clipboard
            .deadline();
        clipboard.pane.protocol = replacement_clipboard.pane.protocol;

        processor.process_bytes(&mut clipboard, b"J");
        assert_eq!(
            clipboard.pane.protocol.kitty_clipboard.deadline(),
            replacement_deadline
        );
        let stale =
            processor.process_bytes(&mut clipboard, &[b"C".as_slice(), terminator].concat());
        assert!(stale.host_bytes.is_empty());
        let fresh = processor.process_bytes(
            &mut clipboard,
            b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;Qg==\x07\x1b]5522;type=wdata\x07",
        );
        assert_eq!(fresh.host_bytes, WRITE_DONE);
        assert_eq!(
            clipboard
                .pane
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("B")
        );
    }

    // Split `send` and `write` openers must not create state on a replacement.
    let mut terminal = TestTerm::new_80x24().inner;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=se");
    terminal.pane.protocol = Default::default();
    processor.process_bytes(&mut terminal, b"nd;q=2\x07");
    assert!(terminal.pane.protocol.kitty_transfers.deadline().is_none());

    let mut clipboard = clipboard_terminal();
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut clipboard, b"\x1b]5522;type=wri");
    let permissions = clipboard
        .pane
        .protocol
        .feature_permissions
        .clipboard
        .clone();
    clipboard.pane.protocol = Default::default();
    clipboard.pane.protocol.feature_permissions.clipboard = permissions;
    processor.process_bytes(&mut clipboard, b"te:id=w\x07");
    assert!(clipboard.pane.protocol.kitty_clipboard.deadline().is_none());
}

#[test]
fn buffered_osc_opener_captures_guard_without_consuming_new_bytes() {
    let mut terminal = clipboard_terminal();
    let mut processor = TerminalProcessor::new();
    // Emit 7 actions followed by an OSC interrupted by `ESC ]`. The 8th action
    // (`CancelOsc`) hits the expired batch budget, leaving `]` buffered inside
    // vtepp until drained by an empty read.
    let mut budget = super::BatchBudget::new(utils41::Instant::now(), 1, false);
    budget.expire_after_checks(1);
    let input = b"\x07\x07\x07\x07\x07\x07\x07\x1b]2;a\x1b]";
    let (consumed, _) = processor.process(
        super::TerminalAccess::Exclusive(&mut terminal),
        input,
        Some(&mut budget),
    );
    assert_eq!(consumed, input.len());
    assert!(!processor.frames[0].parser.has_pending_osc());

    // Draining the buffered `]` consumes 0 new bytes and opens the next OSC.
    processor.process_bytes(&mut terminal, b"");
    assert!(processor.frames[0].parser.has_pending_osc());
    assert!(matches!(
        processor.frames[0].pending_osc,
        Some(crate::osc::PendingOsc::Active(_))
    ));
    assert!(processor.payload_deadline(&terminal).is_some());

    // Replacing protocol state before the OSC completes must reject the read.
    let permissions = terminal.pane.protocol.feature_permissions.clipboard.clone();
    terminal.pane.protocol = Default::default();
    terminal.pane.protocol.feature_permissions.clipboard = permissions;
    terminal
        .pane
        .clipboard
        .set(ClipboardKind::Clipboard, "replacement");
    let stale = processor.process_bytes(&mut terminal, b"5522;type=read:id=r;dGV4dC9wbGFpbg==\x07");
    assert!(stale.host_bytes.is_empty());
    assert!(stale.clipboard_replies.is_empty());
}

#[test]
fn split_clipboard_write_opener_is_rejected_after_permission_change() {
    let mut terminal = clipboard_terminal();
    terminal.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Deny;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, b"\x1b]5522;type=wri");
    let mut updated = terminal.pane.protocol.feature_permissions.clone();
    updated.clipboard.write = PermissionPolicy::Allow;
    crate::settings::set_feature_permissions(&mut terminal.pane.protocol, updated);
    processor.process_bytes(&mut terminal, b"te:id=w\x07");
    assert!(terminal.pane.protocol.kitty_clipboard.deadline().is_none());

    // Reads stay independent of clipboard write revisions as long as the
    // protocol instance and read permissions remain intact.
    let mut terminal = clipboard_terminal();
    terminal.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Deny;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, b"\x1b]5522;type=read:id=r;");
    let mut updated = terminal.pane.protocol.feature_permissions.clone();
    updated.clipboard.write = PermissionPolicy::Allow;
    crate::settings::set_feature_permissions(&mut terminal.pane.protocol, updated);
    let read = processor.process_bytes(&mut terminal, b"dGV4dC9wbGFpbg==\x07");
    assert!(
        read.host_bytes
            .windows(b"b3JpZ2luYWw=".len())
            .any(|bytes| bytes == b"b3JpZ2luYWw=")
    );
}

#[test]
fn macro_ending_mid_osc_preserves_unrelated_active_transfer() {
    let mut terminal = TestTerm::new_80x24().inner;
    terminal.pane.protocol.feature_permissions.macros = config41::ProgramAllowlist::AllowAll;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, FILE_BEGIN);
    processor.process_bytes(&mut terminal, FILE_FIRST);

    // Define macro 1 with an incomplete OSC 5113 status payload (`ESC ]
    // 5113;ac=status;`) and invoke it while the file transfer is active.
    let macro_body = b"\x1b]5113;ac=status;";
    let mut hex = String::with_capacity(macro_body.len() * 2);
    for byte in macro_body {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02X}");
    }
    processor.process_bytes(&mut terminal, format!("\x1bP1;0;1!z{hex}\x1b\\").as_bytes());
    processor.process_bytes(&mut terminal, b"\x1b[1*z");

    let completed = processor.process_bytes(&mut terminal, FILE_FINAL);
    let [download] = completed.iterm_downloads.as_slice() else {
        panic!("expected active transfer to survive macro ending mid-OSC");
    };
    assert_eq!(download.bytes, b"AC");
}

#[test]
fn macro_ending_mid_kitty_data_chunk_cancels_affected_transfer() {
    let encode_macro = |body: &[u8]| -> Vec<u8> {
        let mut hex = String::with_capacity(body.len() * 2);
        for byte in body {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02X}");
        }
        format!("\x1bP1;0;1!z{hex}\x1b\\").into_bytes()
    };

    let mut terminal = TestTerm::new_80x24().inner;
    terminal.pane.protocol.feature_permissions.macros = config41::ProgramAllowlist::AllowAll;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut terminal, FILE_BEGIN);
    processor.process_bytes(&mut terminal, FILE_FIRST);
    processor.process_bytes(&mut terminal, SIBLING_BEGIN);
    processor.process_bytes(
        &mut terminal,
        &encode_macro(b"\x1b]5113;id=t;ac=data;fid=f;d=Qg=="),
    );
    processor.process_bytes(&mut terminal, b"\x1b[1*z");
    assert!(
        processor
            .process_bytes(&mut terminal, FILE_FINAL)
            .iterm_downloads
            .is_empty()
    );
    let sibling = processor.process_bytes(&mut terminal, SIBLING_FINAL);
    assert_eq!(sibling.iterm_downloads.len(), 1);
    assert_eq!(sibling.iterm_downloads[0].bytes, b"XYZ");

    let mut clipboard = clipboard_terminal();
    clipboard.pane.protocol.feature_permissions.macros = config41::ProgramAllowlist::AllowAll;
    let mut processor = TerminalProcessor::new();
    processor.process_bytes(&mut clipboard, WRITE_BEGIN);
    processor.process_bytes(&mut clipboard, WRITE_FIRST);
    processor.process_bytes(
        &mut clipboard,
        &encode_macro(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QkJC"),
    );
    processor.process_bytes(&mut clipboard, b"\x1b[1*z");
    assert!(
        processor
            .process_bytes(&mut clipboard, WRITE_FINAL)
            .host_bytes
            .is_empty()
    );
    assert_eq!(
        clipboard
            .pane
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("original")
    );
}
