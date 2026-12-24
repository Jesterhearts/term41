use std::fmt;
use std::ops::Deref;
use std::ops::DerefMut;

const INLINE_CAPACITY: usize = 32;

/// Bytes ready to send to the terminal. Ordinary keys fit inline. Longer
/// input, such as a multi-character IME commit, spills to a vector.
#[derive(Clone)]
pub struct EncodedKey(Storage);

#[derive(Clone)]
enum Storage {
    Inline {
        bytes: [u8; INLINE_CAPACITY],
        len: u8,
    },
    Spill(Vec<u8>),
}

impl Default for EncodedKey {
    fn default() -> Self {
        Self(Storage::Inline {
            bytes: [0; INLINE_CAPACITY],
            len: 0,
        })
    }
}

impl EncodedKey {
    pub(crate) fn push(
        &mut self,
        byte: u8,
    ) {
        self.extend_from_slice(&[byte]);
    }

    pub(crate) fn push_u32(
        &mut self,
        mut value: u32,
    ) {
        let mut digits = [0; 10];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.extend_from_slice(&digits[start..]);
    }

    pub fn extend_from_slice(
        &mut self,
        extra: &[u8],
    ) {
        match &mut self.0 {
            Storage::Inline { bytes, len } => {
                let start = usize::from(*len);
                let end = start + extra.len();
                if end <= INLINE_CAPACITY {
                    bytes[start..end].copy_from_slice(extra);
                    *len = end as u8;
                } else {
                    let mut spilled = Vec::with_capacity(end.max(INLINE_CAPACITY * 2));
                    spilled.extend_from_slice(&bytes[..start]);
                    spilled.extend_from_slice(extra);
                    self.0 = Storage::Spill(spilled);
                }
            }
            Storage::Spill(bytes) => bytes.extend_from_slice(extra),
        }
    }
}

impl From<&[u8]> for EncodedKey {
    fn from(bytes: &[u8]) -> Self {
        let mut result = Self::default();
        result.extend_from_slice(bytes);
        result
    }
}

impl<const N: usize> From<[u8; N]> for EncodedKey {
    fn from(bytes: [u8; N]) -> Self {
        Self::from(bytes.as_slice())
    }
}

impl From<Vec<u8>> for EncodedKey {
    fn from(bytes: Vec<u8>) -> Self {
        if bytes.len() <= INLINE_CAPACITY {
            Self::from(bytes.as_slice())
        } else {
            Self(Storage::Spill(bytes))
        }
    }
}

impl Deref for EncodedKey {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.0 {
            Storage::Inline { bytes, len } => &bytes[..usize::from(*len)],
            Storage::Spill(bytes) => bytes,
        }
    }
}

impl DerefMut for EncodedKey {
    fn deref_mut(&mut self) -> &mut [u8] {
        match &mut self.0 {
            Storage::Inline { bytes, len } => &mut bytes[..usize::from(*len)],
            Storage::Spill(bytes) => bytes,
        }
    }
}

impl AsRef<[u8]> for EncodedKey {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl<T: AsRef<[u8]>> PartialEq<T> for EncodedKey {
    fn eq(
        &self,
        other: &T,
    ) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for EncodedKey {}

impl fmt::Debug for EncodedKey {
    fn fmt(
        &self,
        formatter: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        self.as_ref().fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_inline_through_capacity_and_retains_bytes_when_spilling() {
        let mut key = EncodedKey::from([b'a'; INLINE_CAPACITY - 1]);
        key.push(b'b');
        assert!(matches!(key.0, Storage::Inline { .. }));
        key.extend_from_slice(b"cd");
        assert!(matches!(key.0, Storage::Spill(_)));
        assert_eq!(&key[..INLINE_CAPACITY - 1], &[b'a'; INLINE_CAPACITY - 1]);
        assert_eq!(&key[INLINE_CAPACITY - 1..], b"bcd");
    }
}
