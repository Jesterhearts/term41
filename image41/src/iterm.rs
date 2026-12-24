//! iTerm2 inline image and download protocol parser.
//!
//! Wire format (OSC 1337):
//!
//! ```text
//! ESC ] 1337 ; File = <args> : <base64 payload> BEL
//! ```
//!
//! Where `<args>` is a `;`-separated list of `key=value` pairs
//! (`name=...;width=10;inline=1`). Multi-part transmissions split the
//! payload across three sub-commands (iTerm 3.5+, for tmux pass-through):
//!
//! ```text
//! OSC 1337 ; MultipartFile = <args>    BEL
//! OSC 1337 ; FilePart = <base64 chunk> BEL
//! OSC 1337 ; FileEnd                   BEL
//! ```
//!
//! This module only parses and accumulates file bytes. The terminal decides
//! whether to display them inline or offer to save them.

#[cfg(feature = "terminal-graphics")]
mod file;
#[cfg(feature = "terminal-graphics")]
pub use file::*;

const FILE: &[u8] = b"File=";
const MULTIPART_START: &[u8] = b"MultipartFile=";
const PART: &[u8] = b"FilePart=";
const END: &[u8] = b"FileEnd";

/// A file command recognized by its OSC 1337 syntax. The borrowed body has
/// not yet been checked for size, a header separator, or valid base64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCommand<'a> {
    File(&'a [u8]),
    MultipartStart(&'a [u8]),
    Part(&'a [u8]),
    End,
}

pub fn classify_file_command(rest: &[u8]) -> Option<FileCommand<'_>> {
    rest.strip_prefix(FILE)
        .map(FileCommand::File)
        .or_else(|| {
            rest.strip_prefix(MULTIPART_START)
                .map(FileCommand::MultipartStart)
        })
        .or_else(|| rest.strip_prefix(PART).map(FileCommand::Part))
        .or_else(|| (rest == END).then_some(FileCommand::End))
}

/// Identify a file command from an OSC 1337 prefix after the semicolon.
#[derive(Clone, Copy)]
pub enum FileCommandPrefix {
    /// A complete prefix for a command that can carry a large payload.
    LargePayload,
    /// A possibly truncated multipart command.
    Multipart,
}

pub fn is_file_command_prefix(
    rest: &[u8],
    kind: FileCommandPrefix,
) -> bool {
    match kind {
        FileCommandPrefix::LargePayload => rest.starts_with(FILE) || rest.starts_with(PART),
        FileCommandPrefix::Multipart => {
            rest.starts_with(PART)
                || rest.starts_with(MULTIPART_START)
                || [PART, MULTIPART_START, END]
                    .iter()
                    .any(|prefix| prefix.starts_with(rest))
        }
    }
}
