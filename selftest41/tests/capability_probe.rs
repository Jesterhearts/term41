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
    for (demo, reprobe, resize) in [
        (None, false, false),
        (None, true, false),
        (None, true, true),
        (Some((12, b"\x1b[?1004;2004r".as_slice())), true, false),
        (Some((9, b"\x1b[?1003;1006;2004r".as_slice())), true, false),
    ] {
        let (completed, status) = mpsc::channel();
        let environment = [("TERM".into(), "xterm-256color".into())];
        let (pty, mut writer, mut reader) = Pty::spawn(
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
            writer.write(b"\x1b[?63;4;7c").unwrap();
            wait_for_output(&mut reader, b"Feature");
            let mut keys = vec![b'j'; index];
            keys.extend_from_slice(b"\rq");
            writer.write(&keys).unwrap();
            let output = wait_for_output_after(&mut reader, restore_modes, b"Feature");
            assert!(!output.windows(4).any(|bytes| bytes == b"\x1b[6n"));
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
        if resize {
            pty.resize(100, 30, 8, 16).unwrap();
            writer.write(b"\x1b[?63;4;7c").unwrap();
            wait_for_output(&mut reader, b"Reprobed terminal capabilities.");
        } else {
            writer.write(b"\x1b[?63;4;7cq").unwrap();
        }
        let exit = if resize {
            // The pending resize event can share a wakeup with the first
            // key. Check that the menu accepts input after servicing it.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if writer.write(b"q").is_err() {
                    break status
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap();
                }
                match status.recv_timeout(Duration::from_millis(50)) {
                    Ok(exit) => break exit,
                    Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                    Err(error) => panic!("menu did not exit after the resize: {error}"),
                }
            }
        } else {
            status
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|error| {
                    panic!("menu did not exit: demo {demo:?}, reprobe {reprobe}: {error}");
                })
        }
        .unwrap();
        assert!(exit.success(), "{exit}");
    }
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
    while !reader.output_ended() && Instant::now() < deadline {
        reader.clear_pending();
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
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
    panic!(
        "expected {:?} in PTY output: {:?}",
        String::from_utf8_lossy(expected),
        String::from_utf8_lossy(&output[output.len().saturating_sub(1024)..])
    );
}
