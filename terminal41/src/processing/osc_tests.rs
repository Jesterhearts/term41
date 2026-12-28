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
fn an_interleaved_file_chunk_aborts_the_target_at_every_identifiable_boundary() {
    let header = b"\x1b]5113;id=t;ac=data;fid=f;";
    assert!(FILE_MIDDLE.starts_with(header));
    for split in header.len()..FILE_MIDDLE.len() {
        for split_conflict in [false, true] {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut first = TerminalProcessor::new();
            let mut other = TerminalProcessor::new();
            first.process_bytes(&mut terminal, FILE_BEGIN);
            first.process_bytes(&mut terminal, FILE_FIRST);
            first.process_bytes(&mut terminal, &FILE_MIDDLE[..split]);
            let mut final_packet = FILE_FINAL;
            if split_conflict {
                other.process_bytes(&mut terminal, &FILE_FINAL[..FILE_FINAL.len() - 1]);
                final_packet = b"\x07";
            }
            let conflict = other.process_bytes(&mut terminal, final_packet);
            assert!(conflict.iterm_downloads.is_empty(), "split {split}");
            let late = first.process_bytes(&mut terminal, &FILE_MIDDLE[split..]);
            assert!(late.iterm_downloads.is_empty(), "split {split}");
            let retry = other.process_bytes(&mut terminal, FILE_FINAL);
            assert!(retry.iterm_downloads.is_empty(), "split {split}");

            first.process_bytes(&mut terminal, FILE_BEGIN);
            first.process_bytes(&mut terminal, FILE_FIRST);
            first.process_bytes(&mut terminal, &FILE_MIDDLE[..split]);
            first.process_bytes(&mut terminal, &FILE_MIDDLE[split..]);
            let success = other.process_bytes(&mut terminal, FILE_FINAL);
            assert_eq!(success.iterm_downloads[0].bytes, b"ABC", "split {split}");
        }
    }
}

#[test]
fn reordered_file_chunks_claim_ownership_and_refresh_at_split_st() {
    let fields = ["id=t", "ac=data", "d=Qg==", "fid=f"];
    for first in 0..fields.len() {
        for second in 1..fields.len() {
            for third in 2..fields.len() {
                let mut ordered = fields;
                ordered.swap(0, first);
                ordered.swap(1, second);
                ordered.swap(2, third);
                let packet = format!("\x1b]5113;{}\x1b\\", ordered.join(";"));
                check_reordered_file_chunk(packet.as_bytes());
            }
        }
    }
}

fn check_reordered_file_chunk(packet: &[u8]) {
    let st = packet.len() - 2;
    for split in 0..=packet.len() {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);

        if split == st + 1 {
            // Feed ESC on its own so the payload length cannot trigger a
            // refresh.
            first.process_bytes(&mut terminal, &packet[..st]);
            let before_escape = terminal.pane.protocol.kitty_transfers.deadline().unwrap();
            first.process_bytes(&mut terminal, &packet[st..split]);
            let after_escape = terminal.pane.protocol.kitty_transfers.deadline().unwrap();
            assert!(after_escape > before_escape, "packet {packet:?}");
            first.expire_payloads(&mut terminal, before_escape);
        } else {
            first.process_bytes(&mut terminal, &packet[..split]);
        }
        first.process_bytes(&mut terminal, &packet[split..]);
        let done = other.process_bytes(&mut terminal, FILE_FINAL);
        let [download] = done.iterm_downloads.as_slice() else {
            panic!("expected one download for packet {packet:?}, split {split}");
        };
        assert_eq!(download.bytes, b"ABC", "packet {packet:?}, split {split}");
    }

    let mut terminal = TestTerm::new_80x24().inner;
    let mut first = TerminalProcessor::new();
    let mut other = TerminalProcessor::new();
    first.process_bytes(&mut terminal, FILE_BEGIN);
    first.process_bytes(&mut terminal, FILE_FIRST);
    first.process_bytes(&mut terminal, &packet[..st + 1]);
    for effects in [
        other.process_bytes(&mut terminal, FILE_FINAL),
        first.process_bytes(&mut terminal, &packet[st + 1..]),
        other.process_bytes(&mut terminal, FILE_FINAL),
    ] {
        assert!(effects.iterm_downloads.is_empty(), "packet {packet:?}");
    }
}

#[test]
fn an_interleaved_clipboard_chunk_cannot_commit_at_any_identifiable_boundary() {
    let header = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;";
    assert!(WRITE_MIDDLE.starts_with(header));
    for split in header.len()..WRITE_MIDDLE.len() {
        for split_conflict in [false, true] {
            let mut terminal = clipboard_terminal();
            let mut first = TerminalProcessor::new();
            let mut other = TerminalProcessor::new();
            first.process_bytes(&mut terminal, WRITE_BEGIN);
            first.process_bytes(&mut terminal, WRITE_FIRST);
            first.process_bytes(&mut terminal, &WRITE_MIDDLE[..split]);
            let mut final_packet = WRITE_FINAL;
            if split_conflict {
                other.process_bytes(&mut terminal, b"\x1b]5522;type=wdata;");
                final_packet = b"\x07";
            }
            for output in [
                other.process_bytes(&mut terminal, final_packet).host_bytes,
                first
                    .process_bytes(&mut terminal, &WRITE_MIDDLE[split..])
                    .host_bytes,
                other.process_bytes(&mut terminal, WRITE_FINAL).host_bytes,
            ] {
                assert!(
                    !output
                        .windows(WRITE_DONE.len())
                        .any(|bytes| bytes == WRITE_DONE),
                    "split {split}"
                );
            }
            assert_eq!(
                terminal
                    .pane
                    .clipboard
                    .get(ClipboardKind::Clipboard)
                    .as_deref(),
                Some("original"),
                "split {split}"
            );

            first.process_bytes(&mut terminal, WRITE_BEGIN);
            first.process_bytes(&mut terminal, WRITE_FIRST);
            first.process_bytes(&mut terminal, &WRITE_MIDDLE[..split]);
            first.process_bytes(&mut terminal, &WRITE_MIDDLE[split..]);
            assert_eq!(
                other.process_bytes(&mut terminal, WRITE_FINAL).host_bytes,
                WRITE_DONE
            );
            assert_eq!(
                terminal
                    .pane
                    .clipboard
                    .get(ClipboardKind::Clipboard)
                    .as_deref(),
                Some("AAABBB")
            );
        }
    }
}

#[test]
fn empty_clipboard_representation_without_separator_claims_ownership_at_split_st() {
    const HTML: &[u8] = b"\x1b]5522;type=wdata:id=w:mime=dGV4dC9odG1s\x1b\\";
    const LIST: &[u8] = b"\x1b]5522;type=read;Lg==\x07";
    let st = HTML.len() - 2;
    for split in 0..=HTML.len() {
        let mut terminal = clipboard_terminal();
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, WRITE_BEGIN);
        first.process_bytes(&mut terminal, WRITE_FIRST);
        let original = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
        if split == st + 1 {
            first.process_bytes(&mut terminal, &HTML[..st]);
            assert_eq!(
                terminal.pane.protocol.kitty_clipboard.deadline(),
                Some(original)
            );
            first.process_bytes(&mut terminal, &HTML[st..split]);
            assert!(terminal.pane.protocol.kitty_clipboard.deadline().unwrap() > original);
            first.expire_payloads(&mut terminal, original);
        } else {
            first.process_bytes(&mut terminal, &HTML[..split]);
        }
        first.process_bytes(&mut terminal, &HTML[split..]);
        let created = terminal.pane.protocol.kitty_clipboard.deadline().unwrap();
        first.process_bytes(&mut terminal, &HTML[..split]);
        assert_eq!(
            terminal.pane.protocol.kitty_clipboard.deadline(),
            Some(created)
        );
        first.process_bytes(&mut terminal, &HTML[split..]);
        assert_eq!(
            terminal.pane.protocol.kitty_clipboard.deadline(),
            Some(created)
        );
        assert_eq!(
            other.process_bytes(&mut terminal, WRITE_FINAL).host_bytes,
            WRITE_DONE,
            "split {split}"
        );
        assert_eq!(
            other.process_bytes(&mut terminal, LIST).host_bytes,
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

    let mut terminal = clipboard_terminal();
    let mut first = TerminalProcessor::new();
    let mut other = TerminalProcessor::new();
    first.process_bytes(&mut terminal, WRITE_BEGIN);
    first.process_bytes(&mut terminal, WRITE_FIRST);
    first.process_bytes(&mut terminal, &HTML[..st + 1]);
    assert_eq!(
        other.process_bytes(&mut terminal, WRITE_FINAL).host_bytes,
        b"\x1b]5522;type=write:status=EINVAL:id=w\x1b\\"
    );
    assert!(
        first
            .process_bytes(&mut terminal, &HTML[st + 1..])
            .host_bytes
            .is_empty()
    );
    assert!(
        other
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
        Some("original")
    );
}

#[test]
fn expired_partial_owners_abort_their_targets_and_leave_replacements_usable() {
    for (begin, initial, middle, last) in [
        (FILE_BEGIN, FILE_FIRST, FILE_MIDDLE, FILE_FINAL),
        (WRITE_BEGIN, WRITE_FIRST, WRITE_MIDDLE, WRITE_FINAL),
    ] {
        let mut terminal = clipboard_terminal();
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, begin);
        first.process_bytes(&mut terminal, initial);
        let split = middle.len() - 2;
        first.process_bytes(&mut terminal, &middle[..split]);
        let deadline = first.payload_deadline(&terminal).unwrap();
        first.expire_payloads(&mut terminal, deadline);
        let stale = other.process_bytes(&mut terminal, last);
        assert!(stale.iterm_downloads.is_empty());
        assert_eq!(stale.host_bytes, b"", "last packet {last:?}");

        other.process_bytes(&mut terminal, begin);
        other.process_bytes(&mut terminal, initial);
        let canceled = first.process_bytes(&mut terminal, &middle[split..]);
        assert!(canceled.iterm_downloads.is_empty());
        assert!(canceled.host_bytes.is_empty());
        let completed = other.process_bytes(&mut terminal, last);
        if begin == FILE_BEGIN {
            assert_eq!(completed.iterm_downloads[0].bytes, b"AC");
        } else {
            assert_eq!(completed.host_bytes, WRITE_DONE);
        }
    }
}

#[test]
fn a_delayed_st_preserves_the_active_sibling_of_an_expired_file_chunk() {
    let mut terminal = TestTerm::new_80x24().inner;
    let mut first = TerminalProcessor::new();
    let mut other = TerminalProcessor::new();
    first.process_bytes(&mut terminal, FILE_BEGIN);
    first.process_bytes(&mut terminal, FILE_FIRST);
    first.process_bytes(&mut terminal, SIBLING_BEGIN);
    first.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=data;d=Qg==;fid=f\x1b");
    let deadline = first.frames[0].string_deadline.unwrap();

    other.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=data;fid=g;d=Vw==\x07");
    first.expire_payloads(&mut terminal, deadline);
    first.process_bytes(&mut terminal, b"\\");

    let sibling = other.process_bytes(&mut terminal, SIBLING_FINAL);
    let [download] = sibling.iterm_downloads.as_slice() else {
        panic!("expected the active sibling to complete after the delayed ST");
    };
    assert_eq!(download.bytes, b"XWYZ");
    let canceled = other.process_bytes(&mut terminal, FILE_FINAL);
    assert!(canceled.iterm_downloads.is_empty());
}

#[test]
fn a_delayed_st_preserves_the_finished_files_sibling_at_every_boundary() {
    let packet = b"\x1b]5113;id=t;ac=data;d=Qg==;fid=f\x1b";
    for split in 0..=packet.len() {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);
        first.process_bytes(&mut terminal, SIBLING_BEGIN);
        let finished = first.process_bytes(&mut terminal, FILE_FINAL);
        assert_eq!(finished.iterm_downloads[0].bytes, b"AC");

        first.process_bytes(&mut terminal, &packet[..split]);
        first.process_bytes(&mut terminal, &packet[split..]);
        let deadline = first.frames[0].string_deadline.unwrap();

        other.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=data;fid=g;d=Vw==\x07");
        first.expire_payloads(&mut terminal, deadline);
        first.process_bytes(&mut terminal, b"\\");

        let sibling = other.process_bytes(&mut terminal, SIBLING_FINAL);
        let [download] = sibling.iterm_downloads.as_slice() else {
            panic!("expected the active sibling to complete at split {split}");
        };
        assert_eq!(download.bytes, b"XWYZ", "split {split}");
    }
}

#[test]
fn an_expired_osc_without_a_claim_leaves_replacement_transfers_usable() {
    for (packet, cancels_file, cancels_clipboard) in [
        (b"\x1b]5522;\x1b".as_slice(), false, true),
        (b"\x1b]5113;\x1b", true, false),
        (b"\x1b]51\x1b", true, true),
        (b"\x1b]\x1b", true, true),
    ] {
        let mut terminal = clipboard_terminal();
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        other.process_bytes(&mut terminal, FILE_BEGIN);
        other.process_bytes(&mut terminal, WRITE_BEGIN);
        first.process_bytes(&mut terminal, packet);
        let deadline = first.frames[0].string_deadline.unwrap();

        // Keep both transfers active through the OSC's deadline.
        other.process_bytes(&mut terminal, FILE_FIRST);
        other.process_bytes(&mut terminal, WRITE_FIRST);
        first.expire_payloads(&mut terminal, deadline);

        if cancels_file {
            let stale = other.process_bytes(&mut terminal, FILE_FINAL);
            assert!(stale.iterm_downloads.is_empty(), "packet {packet:?}");
            other.process_bytes(&mut terminal, FILE_BEGIN);
            other.process_bytes(&mut terminal, FILE_FIRST);
        }
        if cancels_clipboard {
            let stale = other.process_bytes(&mut terminal, WRITE_FINAL);
            assert!(stale.host_bytes.is_empty(), "packet {packet:?}");
            other.process_bytes(&mut terminal, WRITE_BEGIN);
            other.process_bytes(&mut terminal, WRITE_FIRST);
        }
        first.process_bytes(&mut terminal, b"\\");

        let file = other.process_bytes(&mut terminal, FILE_FINAL);
        let [download] = file.iterm_downloads.as_slice() else {
            panic!("expected a file download after packet {packet:?}");
        };
        assert_eq!(download.bytes, b"AC", "packet {packet:?}");
        let write = other.process_bytes(&mut terminal, WRITE_FINAL);
        assert_eq!(write.host_bytes, WRITE_DONE, "packet {packet:?}");
        assert_eq!(
            terminal
                .pane
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("AAA"),
            "packet {packet:?}"
        );
    }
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
fn overflowing_file_chunks_use_fields_received_after_the_claim() {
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
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);
        first.process_bytes(&mut terminal, SIBLING_BEGIN);
        first.process_bytes(&mut terminal, head);
        let mut overflow = tail.to_vec();
        overflow.resize(vtepp::STRING_PREFIX_LEN, b'A');
        first.process_bytes(&mut terminal, &overflow);

        let canceled = other.process_bytes(&mut terminal, FILE_FINAL);
        assert!(canceled.iterm_downloads.is_empty(), "tail {tail:?}");
        first.process_bytes(&mut terminal, b"\x1b\\");
        let sibling = other.process_bytes(&mut terminal, SIBLING_FINAL);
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
fn duplicate_file_chunk_ids_claim_siblings_only_when_the_values_conflict() {
    for (duplicate, sibling_bytes) in [
        ("fid=f", Some(b"XYZ".as_slice())),
        ("id=t", Some(b"XYZ".as_slice())),
        ("fid=g", None),
        ("id=other", None),
    ] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);
        first.process_bytes(&mut terminal, SIBLING_BEGIN);
        let deadline = terminal.pane.protocol.kitty_transfers.deadline();
        let packet = format!("\x1b]5113;id=t;ac=data;fid=f;d=Qg==;{duplicate}\x1b");
        first.process_bytes(&mut terminal, packet.as_bytes());
        assert_eq!(
            terminal.pane.protocol.kitty_transfers.deadline(),
            deadline,
            "{duplicate}"
        );

        let sibling = other.process_bytes(&mut terminal, SIBLING_FINAL);
        assert_eq!(
            sibling
                .iterm_downloads
                .first()
                .map(|file| file.bytes.as_slice()),
            sibling_bytes,
            "{duplicate}"
        );
        let blocked = other.process_bytes(&mut terminal, FILE_FINAL);
        assert!(blocked.iterm_downloads.is_empty(), "{duplicate}");
        first.process_bytes(&mut terminal, b"\\");
        let canceled = other.process_bytes(&mut terminal, FILE_FINAL);
        assert!(canceled.iterm_downloads.is_empty(), "{duplicate}");
    }
}

#[test]
fn malformed_partial_chunks_block_other_processors_without_refreshing_deadlines() {
    let begin = b"\x1b]5113;id=t;ac=send;q=1\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07";
    let invalid = b"\x1b]5113;ac=status;id=t;fid=f;st=RUlOVkFM\x1b\\";
    for (prefix, tail) in [
        (
            b"\x1b]5113;id=t;ac=data;broken;".as_slice(),
            b"fid=f;d=Qg==\x1b\\".as_slice(),
        ),
        (b"\x1b]5113;id=t;ac=data;fid=f;d=Qg==;broken\x1b", b"\\"),
        (b"\x1b]5113;id=t;ac=data;d=Qg==\x1b", b"\\"),
        (b"\x1b]5113;ac=data;broken;", b"id=t;fid=f;d=Qg==\x1b\\"),
        (b"\x1b]5113;id=t;ac=data;id=other;fid=f;d=Qg==\x1b", b"\\"),
    ] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, begin);
        first.process_bytes(&mut terminal, FILE_FIRST);
        let original_deadline = terminal.pane.protocol.kitty_transfers.deadline();
        let partial = first.process_bytes(&mut terminal, prefix);
        assert!(partial.host_bytes.is_empty(), "prefix {prefix:?}");
        assert_eq!(
            terminal.pane.protocol.kitty_transfers.deadline(),
            original_deadline,
            "prefix {prefix:?}"
        );

        let conflict = other.process_bytes(&mut terminal, FILE_FINAL);
        assert_eq!(conflict.host_bytes, invalid, "prefix {prefix:?}");
        assert!(conflict.iterm_downloads.is_empty(), "prefix {prefix:?}");
        first.process_bytes(&mut terminal, tail);
        let late = other.process_bytes(&mut terminal, FILE_FINAL);
        assert!(late.iterm_downloads.is_empty(), "prefix {prefix:?}");
    }
}

#[test]
fn discarding_a_malformed_file_claim_preserves_its_sibling() {
    const PREFIX: &[u8] = b"\x1b]5113;id=t;ac=data;fid=f;broken;d=";
    for discarded in [b"\x18".to_vec(), vec![b'A'; vtepp::STRING_PREFIX_LEN]] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);
        first.process_bytes(&mut terminal, SIBLING_BEGIN);
        first.process_bytes(&mut terminal, PREFIX);
        let canceled = first.process_bytes(&mut terminal, &discarded);
        assert!(canceled.host_bytes.is_empty());
        assert!(canceled.iterm_downloads.is_empty());
        let failed = other.process_bytes(&mut terminal, FILE_FINAL);
        assert!(failed.iterm_downloads.is_empty());

        // The parser can report the discarded OSC again at its terminator.
        first.process_bytes(&mut terminal, b"\x1b\\");
        let completed = other.process_bytes(&mut terminal, SIBLING_FINAL);
        assert_eq!(completed.iterm_downloads[0].bytes, b"XYZ");
    }
}

#[test]
fn broad_partial_claims_allow_newer_files_to_complete() {
    for prefix in [
        b"\x1b]5113;id=t;ac=data;broken;".as_slice(),
        b"\x1b]5113;ac=data;broken;",
    ] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);
        first.process_bytes(&mut terminal, prefix);
        other.process_bytes(&mut terminal, SIBLING_BEGIN);
        let completed = other.process_bytes(&mut terminal, SIBLING_FINAL);
        assert_eq!(
            completed.iterm_downloads[0].bytes, b"XYZ",
            "prefix {prefix:?}"
        );

        other.process_bytes(&mut terminal, SIBLING_BEGIN);
        first.process_bytes(&mut terminal, b"\x18");
        let failed = other.process_bytes(&mut terminal, FILE_FINAL);
        assert!(failed.iterm_downloads.is_empty(), "prefix {prefix:?}");
        let completed = other.process_bytes(&mut terminal, SIBLING_FINAL);
        assert_eq!(
            completed.iterm_downloads[0].bytes, b"XYZ",
            "prefix {prefix:?}"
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
        Replaced,
    }

    let invalid = b"\x1b]5113;ac=status;id=t;st=RUlOVkFM\x1b\\".as_slice();
    for action in ["data", "end_data"] {
        let packet = format!("\x1b]5113;id=t;ac={action};d=Qg==");
        for quiet in 0..=2 {
            let begin = format!(
                "\x1b]5113;id=t;ac=send;q={quiet}\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07"
            );
            for ending in [
                Ending::Bel,
                Ending::St,
                Ending::SplitSt,
                Ending::Aborted,
                Ending::Replaced,
            ] {
                let mut terminal = TestTerm::new_80x24().inner;
                let mut first = TerminalProcessor::new();
                let mut other = TerminalProcessor::new();
                first.process_bytes(&mut terminal, begin.as_bytes());
                first.process_bytes(&mut terminal, FILE_FIRST);
                let case = format!("action {action}, quiet {quiet}, ending {ending:?}");
                let result = match ending {
                    Ending::Bel => {
                        first.process_bytes(&mut terminal, format!("{packet}\x07").as_bytes())
                    }
                    Ending::St => {
                        first.process_bytes(&mut terminal, format!("{packet}\x1b\\").as_bytes())
                    }
                    Ending::SplitSt | Ending::Aborted | Ending::Replaced => {
                        let partial =
                            first.process_bytes(&mut terminal, format!("{packet}\x1b").as_bytes());
                        assert!(partial.host_bytes.is_empty(), "{case}");
                        if matches!(ending, Ending::Replaced) {
                            other.process_bytes(&mut terminal, begin.as_bytes());
                            other.process_bytes(&mut terminal, FILE_FIRST);
                        }
                        let tail = if matches!(ending, Ending::Aborted) {
                            b"\x18"
                        } else {
                            b"\\"
                        };
                        first.process_bytes(&mut terminal, tail)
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

                let completed = other.process_bytes(&mut terminal, FILE_FINAL);
                if matches!(ending, Ending::Replaced) {
                    let [download] = completed.iterm_downloads.as_slice() else {
                        panic!("expected replacement download for {case}");
                    };
                    assert_eq!(download.bytes, b"AC", "{case}");
                } else {
                    assert!(completed.iterm_downloads.is_empty(), "{case}");
                    assert!(completed.host_bytes.is_empty(), "{case}");
                }
            }
        }
    }
}

#[test]
fn malformed_file_chunks_abort_before_the_st_backslash_at_every_read_boundary() {
    for suffix in [
        "broken",
        "d=RA==",
        "fid=f",
        "fid=other",
        "id=t",
        "id=other",
        "ac=finish",
        "",
    ] {
        let packet = format!("\x1b]5113;id=t;ac=data;fid=f;d=Qg==;{suffix}\x1b");
        let packet = packet.as_bytes();
        for split in 0..=packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut first = TerminalProcessor::new();
            let mut other = TerminalProcessor::new();
            first.process_bytes(&mut terminal, FILE_BEGIN);
            first.process_bytes(&mut terminal, FILE_FIRST);
            first.process_bytes(&mut terminal, &packet[..split]);
            first.process_bytes(&mut terminal, &packet[split..]);
            for effects in [
                other.process_bytes(&mut terminal, FILE_FINAL),
                first.process_bytes(&mut terminal, b"\\"),
                other.process_bytes(&mut terminal, FILE_FINAL),
            ] {
                assert!(
                    effects.iterm_downloads.is_empty(),
                    "suffix {suffix:?}, split {split}"
                );
            }
        }
    }
}

#[test]
fn a_malformed_partial_chunk_preserves_newer_files_in_the_same_session() {
    const NEW_FILE: &[u8] = b"\x1b]5113;id=t;ac=file;fid=new;n=Yg==\x07";
    const NEW_FINAL: &[u8] = b"\x1b]5113;id=t;ac=end_data;fid=new;d=RA==\x07";
    const REPLACEMENT: &[u8] = b"\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07";
    let mut terminal = TestTerm::new_80x24().inner;
    let mut first = TerminalProcessor::new();
    let mut other = TerminalProcessor::new();
    first.process_bytes(&mut terminal, FILE_BEGIN);
    first.process_bytes(&mut terminal, FILE_FIRST);
    first.process_bytes(&mut terminal, b"\x1b]5113;broken;id=t;");
    other.process_bytes(&mut terminal, NEW_FILE);
    first.process_bytes(&mut terminal, b"ac=data;fid=f;d=Qg==;");
    assert!(
        other
            .process_bytes(&mut terminal, FILE_FINAL)
            .iterm_downloads
            .is_empty()
    );
    other.process_bytes(&mut terminal, REPLACEMENT);
    first.process_bytes(&mut terminal, b"\x1b\\");
    let replaced = other.process_bytes(&mut terminal, FILE_FINAL);
    assert_eq!(replaced.iterm_downloads[0].bytes, b"C");
    let completed = other.process_bytes(&mut terminal, NEW_FINAL);
    assert_eq!(completed.iterm_downloads[0].bytes, b"D");
}

#[test]
fn overflowing_file_chunk_aborts_without_partial_ownership() {
    let mut packet = b"\x1b]5113;id=t;ac=data;d=".to_vec();
    // Keep fid beyond the last read that fits in the parser buffer.
    packet.resize(vtepp::STRING_PREFIX_LEN, b'A');
    packet.extend_from_slice(b";fid=f;ignored=padding");
    let (prefix, overflow) = packet.split_at(vtepp::STRING_PREFIX_LEN);
    for replace_before_overflow in [false, true] {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, FILE_BEGIN);
        first.process_bytes(&mut terminal, FILE_FIRST);
        let deadline = terminal.pane.protocol.kitty_transfers.deadline();
        for bytes in prefix.chunks(PARSE_SLICE) {
            first.process_bytes(&mut terminal, bytes);
        }
        assert_eq!(terminal.pane.protocol.kitty_transfers.deadline(), deadline);
        if !replace_before_overflow {
            first.process_bytes(&mut terminal, overflow);
            let stale = other.process_bytes(&mut terminal, FILE_FINAL);
            assert!(stale.iterm_downloads.is_empty());
        }

        other.process_bytes(&mut terminal, FILE_BEGIN);
        other.process_bytes(&mut terminal, FILE_MIDDLE);
        if replace_before_overflow {
            first.process_bytes(&mut terminal, overflow);
        }
        first.process_bytes(&mut terminal, b"\x1b\\");
        let completed = other.process_bytes(&mut terminal, FILE_FINAL);
        assert_eq!(completed.iterm_downloads[0].bytes, b"BC");
    }
}

#[test]
fn overflowing_clipboard_chunk_aborts_without_partial_ownership() {
    let mut packet = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==:ignored=".to_vec();
    packet.resize(vtepp::STRING_PREFIX_LEN + 2, b'A');
    let limit = osc41::command_limit(&packet[2..]);
    // Keep the payload separator beyond the parser buffer limit.
    packet.resize(limit + 2, b'A');
    packet.extend_from_slice(b";QkJC");
    let (prefix, overflow) = packet.split_at(limit + 2);
    for replace_before_overflow in [false, true] {
        let mut terminal = clipboard_terminal();
        let mut first = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        first.process_bytes(&mut terminal, WRITE_BEGIN);
        first.process_bytes(&mut terminal, WRITE_FIRST);
        let deadline = terminal.pane.protocol.kitty_clipboard.deadline();
        for bytes in prefix.chunks(PARSE_SLICE) {
            first.process_bytes(&mut terminal, bytes);
        }
        assert_eq!(terminal.pane.protocol.kitty_clipboard.deadline(), deadline);
        if !replace_before_overflow {
            first.process_bytes(&mut terminal, overflow);
            let stale = other.process_bytes(&mut terminal, WRITE_FINAL);
            assert!(stale.host_bytes.is_empty());
            assert_eq!(
                terminal
                    .pane
                    .clipboard
                    .get(ClipboardKind::Clipboard)
                    .as_deref(),
                Some("original")
            );
        }

        other.process_bytes(&mut terminal, WRITE_BEGIN);
        other.process_bytes(&mut terminal, WRITE_MIDDLE);
        if replace_before_overflow {
            first.process_bytes(&mut terminal, overflow);
        }
        first.process_bytes(&mut terminal, b"\x1b\\");
        let completed = other.process_bytes(&mut terminal, WRITE_FINAL);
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
fn a_stale_packet_missing_its_file_id_leaves_a_replacement_archive_usable() {
    const REPLACE: &[u8] = b"\x1b]5113;id=t;ac=cancel\x07\x1b]5113;id=t;ac=send\x07\
        \x1b]5113;id=t;ac=file;fid=root;ft=directory;n=ZGly\x07\
        \x1b]5113;id=t;ac=file;fid=f;n=ZGlyL2E=\x07";
    for action in ["data", "end_data"] {
        let packet = format!("\x1b]5113;id=t;ac={action};d=Qg==\x1b\\");
        for split in 2..packet.len() {
            let mut terminal = TestTerm::new_80x24().inner;
            let mut first = TerminalProcessor::new();
            let mut replacement = TerminalProcessor::new();
            first.process_bytes(&mut terminal, FILE_BEGIN);
            first.process_bytes(&mut terminal, &packet.as_bytes()[..split]);
            replacement.process_bytes(&mut terminal, REPLACE);
            let stale = first.process_bytes(&mut terminal, &packet.as_bytes()[split..]);
            assert!(stale.host_bytes.is_empty(), "split {split}");
            replacement.process_bytes(&mut terminal, FILE_FINAL);
            let done = replacement.process_bytes(&mut terminal, b"\x1b]5113;id=t;ac=finish\x07");
            assert!(done.host_bytes.is_empty(), "split {split}");
            let [download] = done.iterm_downloads.as_slice() else {
                panic!("replacement archive failed at split {split}");
            };
            let mut archive = tar::Archive::new(download.bytes.as_slice());
            let mut file = archive.entries().unwrap().nth(1).unwrap().unwrap();
            assert_eq!(file.path().unwrap().as_ref(), std::path::Path::new("dir/a"));
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut data).unwrap();
            assert_eq!(data, b"C");
        }
    }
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
fn hard_reset_rejects_clipboard_reads_open_at_every_split_boundary() {
    let packet = b"\x1b]5522;type=read:id=r;dGV4dC9wbGFpbg==\x1b\\";
    for split in 0..=packet.len() {
        let mut terminal = clipboard_terminal();
        let mut reader = TerminalProcessor::new();
        let mut resetter = TerminalProcessor::new();
        let before = reader.process_bytes(&mut terminal, &packet[..split]);
        resetter.process_bytes(&mut terminal, b"\x1bc");
        terminal
            .pane
            .clipboard
            .set(ClipboardKind::Clipboard, "replacement");
        let after = reader.process_bytes(&mut terminal, &packet[split..]);
        let fresh = reader.process_bytes(&mut terminal, packet);
        assert!(
            fresh
                .host_bytes
                .windows(b"cmVwbGFjZW1lbnQ=".len())
                .any(|bytes| bytes == b"cmVwbGFjZW1lbnQ="),
            "fresh read at split {split}"
        );
        if split == packet.len() {
            assert!(
                before
                    .host_bytes
                    .windows(b"b3JpZ2luYWw=".len())
                    .any(|bytes| bytes == b"b3JpZ2luYWw="),
                "read completed before reset"
            );
        } else {
            assert!(before.host_bytes.is_empty(), "split {split}");
        }
        // An OSC starts when the parser has received both ESC and ].
        if split < 2 {
            assert_eq!(after.host_bytes, fresh.host_bytes, "split {split}");
        } else {
            assert!(after.host_bytes.is_empty(), "split {split}");
            assert!(after.clipboard_replies.is_empty(), "split {split}");
        }
    }
}

#[test]
fn split_clipboard_reads_and_writes_use_independent_revisions() {
    let mut terminal = clipboard_terminal();
    let mut reader = TerminalProcessor::new();
    let mut writer = TerminalProcessor::new();
    let packet = b"\x1b]5522;type=read:id=r;dGV4dC9wbGFpbg==\x07";
    let split = packet.len() - 1;
    reader.process_bytes(&mut terminal, &packet[..split]);
    writer.process_bytes(&mut terminal, WRITE_BEGIN);
    writer.process_bytes(&mut terminal, &WRITE_FIRST[..WRITE_FIRST.len() - 1]);
    let read = reader.process_bytes(&mut terminal, &packet[split..]);
    assert!(
        read.host_bytes
            .windows(b"b3JpZ2luYWw=".len())
            .any(|bytes| bytes == b"b3JpZ2luYWw=")
    );
    writer.process_bytes(&mut terminal, b"\x07");
    assert_eq!(
        writer.process_bytes(&mut terminal, WRITE_FINAL).host_bytes,
        WRITE_DONE
    );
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
