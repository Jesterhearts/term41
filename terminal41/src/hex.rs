pub(crate) fn decode(digits: &[u8]) -> Option<Vec<u8>> {
    let (pairs, remainder) = digits.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    pairs.iter().map(decode_byte).collect()
}

pub(crate) fn decode_byte(&[high, low]: &[u8; 2]) -> Option<u8> {
    Some((decode_digit(high)? << 4) | decode_digit(low)?)
}

fn decode_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
