//! OSC metadata parsing and terminal string limits.

use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;

pub mod color;
pub mod directory;
pub mod hyperlink;
pub mod iterm;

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

/// Choose the terminal buffer limit from the fixed prefix supplied by vtepp.
pub fn command_limit(
    kind: vtepp::StringKind,
    prefix: &[u8],
) -> usize {
    // Leave space for shell metadata fields of up to 64 KiB plus framing.
    const METADATA_LIMIT: usize = 128 * 1024;
    if kind == vtepp::StringKind::Apc {
        // Allow a 32 KiB glyph in base64, placement fields and some room
        // to report oversized payloads before discarding the whole APC.
        if prefix.starts_with(b"25a1;r;") {
            return 64 * 1024;
        }
        // A graphics payload needs a separator after its control fields.
        return if prefix.starts_with(b"G") && prefix.contains(&b';') {
            vtepp::MAX_OSC_LEN
        } else {
            vtepp::STRING_PREFIX_LEN
        };
    }
    if prefix.starts_with(b"1337;File=") || prefix.starts_with(b"1337;FilePart=") {
        return vtepp::MAX_OSC_LEN;
    }
    let (command, rest) = split_osc(prefix);
    match osc_number(command) {
        Some(52) => command.len() + MAX_CLIPBOARD_FIELDS,
        Some(5113) => command.len() + 1 + 16384,
        Some(0..=2 | 7 | 8 | 66) => vtepp::STRING_PREFIX_LEN,
        Some(1337) => iterm::copy_payload(rest).map_or(METADATA_LIMIT, |data| {
            prefix.len() - data.len() + MAX_ENCODED_WRITE_BYTES
        }),
        _ => METADATA_LIMIT,
    }
}
