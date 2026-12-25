//! Clipboard worker frame layout and serialization.

use std::borrow::Cow;
use std::io::Read;
use std::io::Write;
use std::io::{
    self,
};
use std::sync::Arc;

use crate::ClipboardError;
use crate::ClipboardKind;
use crate::mime::Formats;
use crate::mime::Operation;
use crate::mime::{
    self,
};

pub(super) const TEXT_FRAME_LIMIT: usize = mime::MAX_BYTES + 2;
const IMAGE_REPLY_HEADER_BYTES: usize = 1 + 2 * size_of::<u32>();
const FRAME_LIMIT: usize = crate::MAX_CLIPBOARD_IMAGE_BYTES + IMAGE_REPLY_HEADER_BYTES;
pub(super) const PING: u8 = 0;
pub(super) const READ_TEXT: u8 = 1;
pub(super) const WRITE_TEXT: u8 = 2;
pub(super) const READ_IMAGE: u8 = 3;
pub(super) const SHUTDOWN: u8 = 4;
pub(super) const FORMATS: u8 = 5;
#[cfg(any(target_os = "macos", windows))]
pub(super) const READ_ENCODED_IMAGE: u8 = 6;
pub(super) const OK: u8 = 0;
pub(super) const UNAVAILABLE: u8 = 1;
pub(super) const BACKEND_FAILED: u8 = 2;
pub(super) const IMAGE_TOO_LARGE: u8 = 3;
pub(super) const OCCUPIED: u8 = 4;
pub(super) const CONVERSION_FAILED: u8 = 5;
pub(super) const UNSUPPORTED: u8 = 6;
const TIMED_OUT: u8 = 7;
pub(super) struct ReplyFrame<Payload> {
    pub(super) status: u8,
    pub(super) dimensions: Option<(u32, u32)>,
    pub(super) payload: Payload,
}

pub(super) type WorkerReply = ReplyFrame<Cow<'static, [u8]>>;

impl WorkerReply {
    pub(super) fn status(status: u8) -> Self {
        Self {
            status,
            dimensions: None,
            payload: Cow::Borrowed(&[]),
        }
    }

    pub(super) fn with_payload(
        status: u8,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            payload: Cow::Owned(payload),
            ..Self::status(status)
        }
    }
}

pub(super) fn error_reply(error: ClipboardError) -> WorkerReply {
    let status = match error {
        ClipboardError::ContentNotAvailable => UNAVAILABLE,
        ClipboardError::Occupied => OCCUPIED,
        ClipboardError::NotSupported => UNSUPPORTED,
        ClipboardError::ConversionFailed => CONVERSION_FAILED,
        ClipboardError::TooLarge => IMAGE_TOO_LARGE,
        ClipboardError::TimedOut => TIMED_OUT,
        ClipboardError::BackendFailed(mut message) => {
            message.truncate(message.floor_char_boundary(1024));
            return WorkerReply::with_payload(BACKEND_FAILED, message.into_bytes());
        }
    };
    WorkerReply::status(status)
}

impl ReplyFrame<Vec<u8>> {
    pub(super) fn into_result(self) -> Result<Self, ClipboardError> {
        let error = match self.status {
            OK => return Ok(self),
            UNAVAILABLE => ClipboardError::ContentNotAvailable,
            OCCUPIED => ClipboardError::Occupied,
            UNSUPPORTED => ClipboardError::NotSupported,
            CONVERSION_FAILED => ClipboardError::ConversionFailed,
            IMAGE_TOO_LARGE => ClipboardError::TooLarge,
            TIMED_OUT => ClipboardError::TimedOut,
            BACKEND_FAILED => ClipboardError::backend(String::from_utf8_lossy(&self.payload)),
            _ => ClipboardError::backend("Invalid clipboard worker reply"),
        };
        Err(error)
    }
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_frame_len(reader: &mut impl Read) -> io::Result<usize> {
    let len = read_u32(reader)? as usize;
    if len > FRAME_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Clipboard message too large",
        ));
    }
    Ok(len)
}

pub(super) fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_frame_len(reader)?;
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn read_reply(
    reader: &mut impl Read,
    image: bool,
) -> io::Result<ReplyFrame<Vec<u8>>> {
    let len = read_frame_len(reader)?;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing clipboard reply status",
        ));
    }
    let mut status = [0];
    reader.read_exact(&mut status)?;
    let (dimensions, payload_len) = if image && status[0] == OK && len >= IMAGE_REPLY_HEADER_BYTES {
        (
            Some((read_u32(reader)?, read_u32(reader)?)),
            len - IMAGE_REPLY_HEADER_BYTES,
        )
    } else {
        (None, len - 1)
    };
    let mut payload = vec![0; payload_len];
    reader.read_exact(&mut payload)?;
    Ok(ReplyFrame {
        status: status[0],
        dimensions,
        payload,
    })
}

pub(super) fn write_reply(
    writer: &mut impl Write,
    reply: &WorkerReply,
) -> io::Result<()> {
    let mut header = [0; IMAGE_REPLY_HEADER_BYTES];
    header[0] = reply.status;
    let header = if let Some((width, height)) = reply.dimensions {
        header[1..5].copy_from_slice(&width.to_le_bytes());
        header[5..].copy_from_slice(&height.to_le_bytes());
        &header[..]
    } else {
        &header[..1]
    };
    writer.write_all(&((header.len() + reply.payload.len()) as u32).to_le_bytes())?;
    writer.write_all(header)?;
    writer.write_all(&reply.payload)?;
    writer.flush()
}

pub(super) fn write_frame(
    writer: &mut impl Write,
    bytes: &[u8],
) -> io::Result<()> {
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

pub(super) fn encode_selection(kind: ClipboardKind) -> u8 {
    kind.index() as u8
}

pub(super) fn decode_selection(kind: u8) -> ClipboardKind {
    if kind == 1 {
        ClipboardKind::Primary
    } else {
        ClipboardKind::Clipboard
    }
}

pub(super) fn encode(
    parts: &Formats,
    bytes: &mut Vec<u8>,
) {
    for (name, data) in parts {
        bytes.extend(name.as_bytes());
        bytes.push(0);
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
    }
}

pub(super) fn decode(mut bytes: &[u8]) -> Result<Formats, ClipboardError> {
    let mut remaining = mime::MAX_BYTES;
    let mut parts = Formats::new();
    while !bytes.is_empty() {
        let end = bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or(ClipboardError::ConversionFailed)?;
        let name =
            std::str::from_utf8(&bytes[..end]).map_err(|_| ClipboardError::ConversionFailed)?;
        if parts.len() >= mime::MAX_TYPES || (name != "." && !mime::valid_name(name)) {
            return Err(ClipboardError::ConversionFailed);
        }
        let (length, rest) = bytes[end + 1..]
            .split_first_chunk::<4>()
            .ok_or(ClipboardError::ConversionFailed)?;
        let len = u32::from_le_bytes(*length) as usize;
        remaining = remaining
            .checked_sub(len)
            .ok_or(ClipboardError::ConversionFailed)?;
        let (data, tail) = rest
            .split_at_checked(len)
            .ok_or(ClipboardError::ConversionFailed)?;
        parts.push((name.into(), Arc::from(data)));
        bytes = tail;
    }
    Ok(parts)
}

pub(super) fn decode_operation(
    action: u8,
    bytes: &[u8],
) -> Result<Operation, ClipboardError> {
    let op = match action {
        0 if bytes.is_empty() => Operation::List,
        1 if bytes.len() <= mime::MAX_TYPES * 257 => Operation::Read(
            std::str::from_utf8(bytes)
                .map_err(|_| ClipboardError::ConversionFailed)?
                .split_terminator('\0')
                .map(String::from)
                .collect(),
        ),
        2 => Operation::Write(decode(bytes)?),
        _ => return Err(ClipboardError::ConversionFailed),
    };
    op.valid()
        .then_some(op)
        .ok_or(ClipboardError::ConversionFailed)
}

#[test]
fn all_clipboard_errors_round_trip_through_the_wire() {
    for (error, status, payload) in [
        (ClipboardError::ContentNotAvailable, UNAVAILABLE, ""),
        (ClipboardError::Occupied, OCCUPIED, ""),
        (ClipboardError::NotSupported, UNSUPPORTED, ""),
        (ClipboardError::ConversionFailed, CONVERSION_FAILED, ""),
        (ClipboardError::TooLarge, IMAGE_TOO_LARGE, ""),
        (ClipboardError::TimedOut, TIMED_OUT, ""),
        (
            ClipboardError::BackendFailed("lost".into()),
            BACKEND_FAILED,
            "lost",
        ),
        (
            ClipboardError::BackendFailed("failed: caf\u{e9}".into()),
            BACKEND_FAILED,
            "failed: caf\u{e9}",
        ),
    ] {
        let expected = error.to_string();
        let mut encoded = Vec::new();
        write_reply(&mut encoded, &error_reply(error)).unwrap();
        let reply = read_reply(&mut encoded.as_slice(), true).unwrap();
        assert_eq!(reply.status, status);
        assert_eq!(reply.dimensions, None);
        assert_eq!(reply.payload, payload.as_bytes());
        let Err(decoded) = reply.into_result() else {
            panic!("expected the encoded error");
        };
        assert_eq!(decoded.to_string(), expected);
        if status == BACKEND_FAILED {
            assert_eq!(decoded, ClipboardError::BackendFailed(payload.into()));
        }
    }
}

#[test]
fn image_frame_limit_includes_the_status_and_dimensions() {
    let frame_len = crate::MAX_CLIPBOARD_IMAGE_BYTES + 9;
    let mut max_header = io::Cursor::new((frame_len as u32).to_le_bytes());
    assert_eq!(read_frame_len(&mut max_header).unwrap(), frame_len);

    let mut oversized_header = io::Cursor::new((frame_len as u32 + 1).to_le_bytes());
    let error = read_frame(&mut oversized_header).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn image_reply_keeps_the_length_status_dimensions_and_pixels_in_wire_order() {
    const PIXELS: [u8; 4] = [0, 7, 127, 255];
    let reply = WorkerReply {
        status: OK,
        dimensions: Some((1, 1)),
        payload: Cow::Borrowed(&PIXELS),
    };
    let mut wire = Vec::new();
    write_reply(&mut wire, &reply).unwrap();
    assert_eq!(
        wire,
        [13, 0, 0, 0, OK, 1, 0, 0, 0, 1, 0, 0, 0, 0, 7, 127, 255]
    );
    let frame = read_reply(&mut wire.as_slice(), true).unwrap();
    assert_eq!(frame.status, OK);
    assert_eq!(frame.dimensions, Some((1, 1)));
    assert_eq!(frame.payload, PIXELS);
}

pub(super) fn encode_operation(
    kind: ClipboardKind,
    operation: Operation,
) -> Vec<u8> {
    let mut request = vec![FORMATS, encode_selection(kind)];
    match operation {
        Operation::List => request.push(0),
        Operation::Read(names) => {
            request.push(1);
            for name in names {
                request.extend(name.as_bytes());
                request.push(0);
            }
        }
        Operation::Write(parts) => {
            request.push(2);
            encode(&parts, &mut request);
        }
    }
    request
}

#[test]
fn frames_preserve_binary_data_and_reject_incomplete_writes() {
    let parts = vec![
        ("image/png".into(), Arc::from([0, 255, 0])),
        ("text/plain".into(), Arc::from(*b"hi")),
    ];
    let mut bytes = vec![];
    encode(&parts, &mut bytes);
    assert_eq!(
        decode_operation(2, &bytes).unwrap(),
        Operation::Write(parts)
    );
    bytes.pop();
    assert!(decode_operation(2, &bytes).is_err());
}
