use std::io;
use std::io::Read;
use std::io::Write;

use prost::Message;

use crate::Envelope;

/// Maximum protobuf payload size. The four-byte prefix does not count.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Read a four-byte big-endian length followed by one protobuf envelope.
/// `None` means a clean EOF between frames. A partial frame, invalid protobuf,
/// or a length outside the allowed range is an error. The caller must close
/// the stream on error rather than attempt to resynchronize.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<Envelope>> {
    read_frame_with_limit(reader, MAX_FRAME_BYTES)
}

/// Read a frame with a payload limit specific to the connection phase.
/// The global [`MAX_FRAME_BYTES`] limit still applies.
pub fn read_frame_with_limit(
    reader: &mut impl Read,
    max_payload: usize,
) -> io::Result<Option<Envelope>> {
    let mut prefix = [0; 4];
    let mut remaining = prefix.as_mut_slice();
    while !remaining.is_empty() {
        match reader.read(remaining) {
            Ok(0) if remaining.len() == 4 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Incomplete frame length",
                ));
            }
            Ok(read) => remaining = &mut remaining[read..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }

    let len = u32::from_be_bytes(prefix) as usize;
    if !(1..=max_payload.min(MAX_FRAME_BYTES)).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid frame length: {len} bytes"),
        ));
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Envelope::decode(payload.as_slice())
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Write one frame. An invalid length is rejected before writing any bytes.
/// On a write error, the caller must close the stream because a partial frame
/// may already have been delivered.
pub fn write_frame(
    writer: &mut impl Write,
    envelope: &Envelope,
) -> io::Result<()> {
    write_frame_with_limit(writer, envelope, MAX_FRAME_BYTES)
}

/// Write a frame with a payload limit specific to the connection phase.
pub fn write_frame_with_limit(
    writer: &mut impl Write,
    envelope: &Envelope,
    max_payload: usize,
) -> io::Result<()> {
    let len = envelope.encoded_len();
    if !(1..=max_payload.min(MAX_FRAME_BYTES)).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid frame length: {len} bytes"),
        ));
    }
    let mut frame = Vec::with_capacity(4 + len);
    frame.extend_from_slice(&(len as u32).to_be_bytes());
    envelope.encode(&mut frame).map_err(io::Error::other)?;
    writer.write_all(&frame)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::Hello;
    use crate::ProtocolError;
    use crate::accept_hello;
    use crate::envelope::Body;

    #[test]
    fn hello_and_welcome_round_trip_as_separate_frames() {
        let hello = Hello::default();
        let request = Envelope {
            request_id: 42,
            body: Some(Body::Hello(hello)),
        };
        let mut stream = Vec::new();
        write_frame(&mut stream, &request).unwrap();
        assert_eq!(stream, [0, 0, 0, 4, 0x08, 42, 0x12, 0]);
        let decoded = read_frame(&mut stream.as_slice()).unwrap().unwrap();
        let reply = accept_hello(decoded, [3; 16], &[]).unwrap();
        write_frame(&mut stream, &reply).unwrap();

        let mut reader = stream.as_slice();
        assert_eq!(read_frame(&mut reader).unwrap(), Some(request));
        assert_eq!(read_frame(&mut reader).unwrap(), Some(reply));
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn handles_a_length_prefix_split_between_reads() {
        // The first read returns a single byte, and the second finishes the
        // prefix.
        let mut reader = [0u8].as_slice().chain([0, 0, 2, 0x08, 1].as_slice());
        assert_eq!(read_frame(&mut reader).unwrap().unwrap().request_id, 1);
    }

    #[test]
    fn rejects_zero_and_oversized_lengths_without_reading_the_payload() {
        for len in [0, MAX_FRAME_BYTES as u32 + 1] {
            let mut bytes = len.to_be_bytes().to_vec();
            bytes.push(1);
            let mut reader = Cursor::new(bytes);
            assert_eq!(
                read_frame(&mut reader).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(reader.position(), 4);
        }
    }

    #[test]
    fn distinguishes_truncated_frames_from_clean_eof() {
        for bytes in [[0, 0, 0].as_slice(), &[0, 0, 0, 2, 0x08]] {
            assert_eq!(
                read_frame(&mut &*bytes).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[test]
    fn rejects_malformed_protobuf() {
        let mut reader = [0, 0, 0, 1, 0x08].as_slice();
        assert_eq!(
            read_frame(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_oversized_writes_before_touching_the_stream() {
        let mut stream = Vec::new();
        let small = Envelope {
            request_id: 1,
            body: Some(Body::Hello(Hello::default())),
        };
        assert_eq!(
            write_frame_with_limit(&mut stream, &small, small.encoded_len() - 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(stream.is_empty());

        let envelope = Envelope {
            request_id: 1,
            body: Some(Body::Error(ProtocolError {
                message: "x".repeat(MAX_FRAME_BYTES),
                ..ProtocolError::default()
            })),
        };
        assert_eq!(
            write_frame(&mut stream, &envelope).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(stream.is_empty());
    }
}
