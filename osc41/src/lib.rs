//! OSC metadata parsing and terminal string limits.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;
use image41::iterm::FileCommandPrefix;
use image41::iterm::is_file_command_prefix;

pub mod color;
pub mod directory;
pub mod hyperlink;
pub mod iterm;
pub mod sized_text;

/// Decode standard base64 with or without padding.
pub fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let engine = if input.ends_with(b"=") {
        &STANDARD
    } else {
        &STANDARD_NO_PAD
    };
    engine.decode(input).ok()
}

/// Protocol fields must be valid without removing or replacing characters.
pub fn is_metadata_character(ch: char) -> bool {
    !matches!(
        CodePointMapData::<GeneralCategory>::new().get(ch),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
    )
}

/// Split an OSC payload into its numeric command prefix and the remainder.
///
/// OSC commands have the shape `cmd;args`; when no semicolon is present the
/// whole payload is the command and `args` is empty.
pub fn split_osc(payload: &[u8]) -> (&[u8], &[u8]) {
    match payload.iter().position(|&b| b == b';') {
        Some(i) => (&payload[..i], &payload[i + 1..]),
        None => (payload, &[]),
    }
}

pub fn osc_number(bytes: &[u8]) -> Option<u16> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

pub fn split_key_value(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = bytes.iter().position(|&b| b == b'=')?;
    Some((&bytes[..i], &bytes[i + 1..]))
}

/// Parse OSC 0, 1 or 2 arguments. Empty input clears the title (`Some(None)`).
/// Invalid UTF-8 or oversized input leaves it unchanged (`None`).
pub fn parse_title(rest: &[u8]) -> Option<Option<&str>> {
    if rest.len() > vtepp::STRING_PREFIX_LEN {
        return None;
    }
    if rest.is_empty() {
        return Some(None);
    }
    std::str::from_utf8(rest).ok().map(Some)
}

// Decoding is one parser action, even with automatic approval.
pub const MAX_ENCODED_WRITE_BYTES: usize = 1024 * 1024;
pub const MAX_SELECTOR_BYTES: usize = 16;
// Both separators follow the command number: ;selection;payload
pub const MAX_CLIPBOARD_FIELDS: usize = 2 + MAX_SELECTOR_BYTES + MAX_ENCODED_WRITE_BYTES;
pub const MAX_KITTY_TRANSFER_PACKET_BYTES: usize = 16 * 1024;

/// Choose the OSC buffer limit from the fixed prefix supplied by vtepp.
pub fn command_limit(prefix: &[u8]) -> usize {
    // Leave space for shell metadata fields of up to 64 KiB plus framing.
    const METADATA_LIMIT: usize = 128 * 1024;
    if prefix
        .strip_prefix(b"1337;")
        .is_some_and(|rest| is_file_command_prefix(rest, FileCommandPrefix::LargePayload))
    {
        return vtepp::MAX_OSC_LEN;
    }
    let (command, rest) = split_osc(prefix);
    match osc_number(command) {
        Some(52) => command.len() + MAX_CLIPBOARD_FIELDS,
        Some(5113) => command.len() + 1 + MAX_KITTY_TRANSFER_PACKET_BYTES,
        Some(0..=2 | 7 | 8 | 66) => vtepp::STRING_PREFIX_LEN,
        Some(1337) => iterm::copy_payload(rest).map_or(METADATA_LIMIT, |data| {
            prefix.len() - data.len() + MAX_ENCODED_WRITE_BYTES
        }),
        _ => METADATA_LIMIT,
    }
}
