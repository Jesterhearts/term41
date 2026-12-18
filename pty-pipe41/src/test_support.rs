use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::PtyGeometry;
use super::PtyOutputEnd;
use super::PtyReader;

/// Standard 80 by 24 text area with 8 by 16 pixel cells for PTY tests.
pub const TEST_GEOMETRY: PtyGeometry = PtyGeometry {
    cols: 80,
    rows: 24,
    cell_width: 8,
    cell_height: 16,
};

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
