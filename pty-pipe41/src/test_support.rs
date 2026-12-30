use std::io;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::PtyGeometry;
use super::PtyOutputEnd;
use super::PtyReader;
use super::PtyWriter;
pub use super::writer::MemoryPtySink;

/// Standard 80 by 24 text area with 8 by 16 pixel cells for PTY tests.
pub const TEST_GEOMETRY: PtyGeometry = PtyGeometry {
    cols: 80,
    rows: 24,
    cell_width: 8,
    cell_height: 16,
};

/// Build a [`PtyWriter`] backed by an in-memory sink instead of an OS PTY.
pub fn memory_pty_writer() -> io::Result<(PtyWriter, MemoryPtySink)> {
    PtyWriter::spawn_memory(PtyWriter::default_capacity())
}

/// Build an in-memory [`PtyWriter`] with a custom queue byte capacity for
/// testing backpressure and interrupt headroom.
pub fn memory_pty_writer_with_capacity(capacity: usize) -> io::Result<(PtyWriter, MemoryPtySink)> {
    PtyWriter::spawn_memory(capacity)
}

/// Build a reader whose pump has ended but still has buffered output.
pub fn reader_with_ended_output(
    bytes: &[u8],
    end: PtyOutputEnd,
) -> PtyReader {
    PtyReader::with_ended_output(bytes, end)
}

/// Collect output until the predicate matches, the completed stream is drained,
/// or the wait times out. The predicate receives the latest chunk and all
/// bytes collected so far, including that chunk.
pub fn read_output_until(
    reader: &mut PtyReader,
    timeout: Duration,
    mut matches: impl FnMut(&[u8], &[u8]) -> bool,
) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    let mut buffer = [0; 512];
    loop {
        reader.clear_pending();
        // An empty read can confirm completion only if the pump had already
        // committed its last bytes before the read.
        let ended = reader.output_ended();
        let len = reader.read(&mut buffer);
        let chunk = &buffer[..len];
        if len != 0 {
            output.extend_from_slice(chunk);
            if matches(chunk, &output) {
                break;
            }
        } else if ended {
            break;
        }
        if !ended {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if len == 0 {
                thread::park_timeout(remaining);
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::mpsc;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn memory_pty_writer_delivers_bytes_and_closes_on_drop() {
        let (mut writer, sink) = memory_pty_writer().unwrap();
        writer.write(b"hello ").unwrap();
        writer.write(b"world").unwrap();
        assert_eq!(sink.wait_for_bytes(b"world", TIMEOUT), b"hello world");
        assert_eq!(sink.take_bytes(), b"hello world");
        assert!(sink.bytes().is_empty());

        drop(writer);
        assert!(sink.wait_closed(TIMEOUT));
    }

    #[test]
    fn memory_pty_writer_supports_pause_chunk_limits_and_interrupt() {
        let (mut writer, sink) = memory_pty_writer_with_capacity(1024).unwrap();
        sink.set_max_write_chunk(NonZeroUsize::new(2));
        writer.write(b"abcdef").unwrap();
        assert_eq!(sink.wait_for_len(6, TIMEOUT), b"abcdef");
        sink.take_bytes();

        sink.pause();
        writer
            .write_edit_paste(b"12345678".to_vec(), 0..8, false)
            .unwrap();
        assert!(sink.bytes().is_empty());

        writer.write_interrupt(b"\x03", 0).unwrap();
        sink.resume();

        assert_eq!(sink.wait_for_bytes(b"\x03", TIMEOUT), b"\x03");
    }

    #[test]
    fn memory_pty_writer_reports_injected_write_failures() {
        let (mut writer, sink) = memory_pty_writer().unwrap();
        let (tx, rx) = mpsc::channel();
        writer.notify_write_failure(move |message| {
            let _ = tx.send(message);
        });
        sink.pause();
        writer.write(b"data").unwrap();
        sink.fail_next_write(io::ErrorKind::BrokenPipe);

        let message = rx.recv_timeout(TIMEOUT).unwrap();
        assert!(!message.is_empty());
        assert!(sink.wait_closed(TIMEOUT));
    }

    #[test]
    fn memory_pty_writer_rejects_overflowing_capacity() {
        let result = memory_pty_writer_with_capacity(usize::MAX);
        assert_eq!(
            result.err().map(|err| err.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
    }
}
