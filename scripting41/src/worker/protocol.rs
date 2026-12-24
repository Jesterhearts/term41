use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::io::{
    self,
};

use config41::ScriptPermissions;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::WorkerInput;

#[cfg(windows)]
pub(super) const START_WORKER: u8 = b'\n';
pub(super) const WORKER_ARG: &str = "--internal-lua-worker";
pub(super) const MAX_MESSAGE_BYTES: usize = 128 * 1024;

pub(super) struct InputFrame(pub(super) Vec<u8>);

impl InputFrame {
    pub(super) fn encode(input: &WorkerInput) -> serde_json::Result<Self> {
        let mut frame = Self(Vec::new());
        serde_json::to_writer(&mut frame, input)?;
        frame.0.push(b'\n');
        Ok(frame)
    }
}

impl Write for InputFrame {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        // The frame limit includes the newline. Limit the encoded bytes as
        // they are written, since JSON escaping can grow a short input.
        if bytes.len() + self.0.len() >= MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "Lua worker snapshot exceeds the 128 KiB frame limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn read_source(mut input: impl Read) -> io::Result<String> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    validate_source_length(length)?;
    let mut source = vec![0; length];
    input.read_exact(&mut source)?;
    String::from_utf8(source).map_err(io::Error::other)
}

pub(super) fn validate_source_length(length: usize) -> io::Result<()> {
    if length > crate::MAX_SCRIPT_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "script exceeds the source size limit",
        ));
    }
    Ok(())
}

pub(super) fn read_messages<T: DeserializeOwned>(
    reader: impl Read,
    mut receive: impl FnMut(T) -> bool,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = (&mut reader)
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        validate_frame(&line)?;
        let message = serde_json::from_slice(&line)?;
        if !receive(message) {
            return Ok(());
        }
    }
}

pub(super) fn validate_frame(line: &[u8]) -> io::Result<()> {
    if line.len() > MAX_MESSAGE_BYTES || line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Lua worker frame length",
        ));
    }
    Ok(())
}

pub(super) fn write_message(
    mut writer: impl Write,
    message: &impl Serialize,
) -> io::Result<()> {
    serde_json::to_writer(&mut writer, message)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

const FILESYSTEM: u8 = 1 << 0;
const SHELL: u8 = 1 << 1;
const PROCESS_INFO: u8 = 1 << 2;
const RESOURCE_USAGE: u8 = 1 << 3;
const ALL_PERMISSION_BITS: u8 = FILESYSTEM | SHELL | PROCESS_INFO | RESOURCE_USAGE;

pub(super) fn permission_bits(permissions: ScriptPermissions) -> u8 {
    let ScriptPermissions {
        filesystem,
        shell,
        process_info,
        resource_usage,
    } = permissions;
    (u8::from(filesystem) * FILESYSTEM)
        | (u8::from(shell) * SHELL)
        | (u8::from(process_info) * PROCESS_INFO)
        | (u8::from(resource_usage) * RESOURCE_USAGE)
}

pub(super) fn permissions_from_bits(mask: u8) -> Option<ScriptPermissions> {
    if mask & !ALL_PERMISSION_BITS != 0 {
        return None;
    }
    Some(ScriptPermissions {
        filesystem: mask & FILESYSTEM != 0,
        shell: mask & SHELL != 0,
        process_info: mask & PROCESS_INFO != 0,
        resource_usage: mask & RESOURCE_USAGE != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_masks_accept_only_defined_bits() {
        for mask in u8::MIN..=u8::MAX {
            if mask & !ALL_PERMISSION_BITS == 0 {
                assert_eq!(permission_bits(permissions_from_bits(mask).unwrap()), mask);
            } else {
                assert!(permissions_from_bits(mask).is_none());
            }
        }
    }
}
