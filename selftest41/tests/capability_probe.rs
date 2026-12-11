#![cfg(unix)]

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use pty_pipe41::Pty;
use pty_pipe41::PtyReader;

#[test]
fn the_menu_receives_a_key_sent_in_the_same_write_as_a_da1_reply() {
    for (demo, reprobe) in [
        (None, false),
        (None, true),
        (Some((12, b"\x1b[?1004;2004r".as_slice())), true),
        (Some((9, b"\x1b[?1003;1006;2004r".as_slice())), true),
    ] {
        let (completed, status) = mpsc::channel();
        let environment = [("TERM".into(), "xterm-256color".into())];
        let (_pty, mut writer, mut reader) = Pty::spawn(
            1u64,
            80,
            24,
            8,
            16,
            None,
            Some(vec![env!("CARGO_BIN_EXE_selftest41").into()]),
            Some(&environment),
            false,
            None,
            Arc::new(OnceLock::from(thread::current())),
            move |_, exit| {
                let _ = completed.send(exit);
            },
        )
        .unwrap();
        let query = b"\x1b[c";
        wait_for_output(&mut reader, query);
        if let Some((index, restore_modes)) = demo {
            let mut keys = vec![b'j'; index];
            keys.extend_from_slice(b"\rq\x1b[?63;4;7c");
            writer.write(&keys).unwrap();
            let output = wait_for_output(&mut reader, b"\x1b[6n");
            assert!(
                output
                    .windows(restore_modes.len())
                    .any(|bytes| bytes == restore_modes)
            );
            writer.write(b"\x1b[1;1R").unwrap();
            wait_for_output(&mut reader, b"Feature");
        }
        if reprobe {
            let keys = if demo.is_some() {
                b"r".as_slice()
            } else {
                b"\x1b[?63;4;7cr"
            };
            writer.write(keys).unwrap();
            wait_for_output(&mut reader, query);
        }
        writer.write(b"\x1b[?63;4;7cq").unwrap();
        let exit = status
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert!(exit.success(), "{exit}");
    }
}

fn wait_for_output(
    reader: &mut PtyReader,
    expected: &[u8],
) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    while !reader.output_ended() && Instant::now() < deadline {
        reader.clear_pending();
        let mut bytes = [0; 1024];
        let read = reader.read(&mut bytes);
        output.extend_from_slice(&bytes[..read]);
        if output
            .windows(expected.len())
            .any(|bytes| bytes == expected)
        {
            return output;
        }
        if read == 0 {
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
    panic!(
        "expected {:?} in PTY output: {:?}",
        String::from_utf8_lossy(expected),
        String::from_utf8_lossy(&output[output.len().saturating_sub(1024)..])
    );
}
