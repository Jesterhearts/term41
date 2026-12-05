use std::collections::BTreeMap;

pub const MAX_MACRO_ID: u16 = 63;

#[derive(Debug, Default)]
pub struct MacroStore {
    definitions: BTreeMap<u16, Vec<u8>>,
    used_bytes: usize,
}

impl MacroStore {
    pub fn clear(&mut self) {
        self.definitions.clear();
        self.used_bytes = 0;
    }

    pub fn define(
        &mut self,
        id: u16,
        delete_existing: bool,
        encoding: MacroEncoding,
        payload: &[u8],
        max_storage_bytes: usize,
    ) {
        if id > MAX_MACRO_ID {
            return;
        }
        let previous_len = self.definitions.get(&id).map_or(0, Vec::len);
        let retained = if delete_existing {
            0
        } else {
            self.used_bytes - previous_len
        };
        let Some(bytes) = decode_macro_payload(
            encoding,
            payload,
            max_storage_bytes.saturating_sub(retained),
        ) else {
            return;
        };
        if delete_existing {
            self.clear();
        }
        self.used_bytes = retained + bytes.len();
        if bytes.is_empty() {
            self.definitions.remove(&id);
        } else {
            self.definitions.insert(id, bytes);
        }
    }

    pub fn get(
        &self,
        id: u16,
    ) -> Option<&[u8]> {
        self.definitions.get(&id).map(Vec::as_slice)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroEncoding {
    Ascii,
    Hex,
}

impl MacroEncoding {
    pub fn from_param(pen: u16) -> Option<Self> {
        match pen {
            0 => Some(Self::Ascii),
            1 => Some(Self::Hex),
            _ => None,
        }
    }
}

fn decode_macro_payload(
    encoding: MacroEncoding,
    payload: &[u8],
    limit: usize,
) -> Option<Vec<u8>> {
    let payload = strip_dcs_formatting_controls(payload);
    match encoding {
        MacroEncoding::Ascii => (payload.len() <= limit).then(|| payload.to_vec()),
        MacroEncoding::Hex => decode_hex_macro(payload, limit),
    }
}

fn strip_dcs_formatting_controls(payload: &[u8]) -> &[u8] {
    let start = payload
        .iter()
        .position(|b| !matches!(*b, 0x08..=0x0D))
        .unwrap_or(payload.len());
    let end = payload
        .iter()
        .rposition(|b| !matches!(*b, 0x08..=0x0D))
        .map(|idx| idx + 1)
        .unwrap_or(start);
    &payload[start..end]
}

fn decode_hex_macro(
    payload: &[u8],
    limit: usize,
) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut i = 0;
    while i < payload.len() {
        if payload[i] == b'!' {
            let consumed = append_repeat_sequence(&payload[i + 1..], &mut output, limit)?;
            i += consumed + 1;
        } else {
            let byte = decode_hex_byte(payload.get(i..i + 2)?)?;
            if output.len() == limit {
                return None;
            }
            output.push(byte);
            i += 2;
        }
    }
    Some(output)
}

fn append_repeat_sequence(
    payload: &[u8],
    output: &mut Vec<u8>,
    limit: usize,
) -> Option<usize> {
    let count_end = payload.iter().position(|&b| b == b';')?;
    let count = if count_end == 0 {
        1
    } else {
        std::str::from_utf8(&payload[..count_end])
            .ok()?
            .parse::<usize>()
            .ok()?
    };
    let body_start = count_end + 1;
    let body_end = payload[body_start..]
        .iter()
        .position(|&b| b == b';')
        .map(|idx| body_start + idx)?;
    let body = &payload[body_start..body_end];
    if !body.len().is_multiple_of(2) {
        return None;
    }
    let length = body.len() / 2;
    let expanded = length.checked_mul(count)?;
    if expanded > limit - output.len() {
        return None;
    }
    if expanded == 0 {
        for chunk in body.as_chunks::<2>().0 {
            decode_hex_byte(chunk)?;
        }
        return Some(body_end + 1);
    }
    output.try_reserve(expanded).ok()?;
    let start = output.len();
    for chunk in body.as_chunks::<2>().0 {
        output.push(decode_hex_byte(chunk)?);
    }
    for _ in 1..count {
        output.extend_from_within(start..start + length);
    }
    Some(body_end + 1)
}

fn decode_hex_byte(bytes: &[u8]) -> Option<u8> {
    Some((hex_nibble(bytes[0])? << 4) | hex_nibble(bytes[1])?)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
