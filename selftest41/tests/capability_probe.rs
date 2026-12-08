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
    for reprobe in [false, true] {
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
        wait_for_probe(&mut reader);
        if reprobe {
            writer.write(b"\x1b[?63;4;7cr").unwrap();
            wait_for_probe(&mut reader);
        }
        writer.write(b"\x1b[?63;4;7cq").unwrap();
        let exit = status
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert!(exit.success(), "{exit}");
    }
}

fn wait_for_probe(reader: &mut PtyReader) {
    let query = b"\x1b[c";
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    while !reader.output_ended() && Instant::now() < deadline {
        reader.clear_pending();
        let mut bytes = [0; 1024];
        let read = reader.read(&mut bytes);
        output.extend_from_slice(&bytes[..read]);
        if output.windows(query.len()).any(|bytes| bytes == query) {
            return;
        }
        if read == 0 {
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
    panic!(
        "capability probe did not send DA1: {:?}",
        String::from_utf8_lossy(&output)
    );
}
