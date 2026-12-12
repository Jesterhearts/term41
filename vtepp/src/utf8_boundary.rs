/// Tracks whether bytes in a stream continue a UTF-8 scalar.
///
/// A standalone terminal control can have the same value as a continuation
/// byte. The tracker distinguishes them without decoding the scalar.
#[derive(Debug, Clone, Copy, Default)]
pub struct Utf8Boundary {
    remaining: u8,
    lead: Option<u8>,
}

impl Utf8Boundary {
    /// Consume a byte and return whether it is a valid continuation of the
    /// current scalar. An invalid continuation is considered a new byte.
    pub fn continuation(
        &mut self,
        byte: u8,
    ) -> bool {
        let allowed = match self.lead.take() {
            Some(0xe0) => 0xa0..=0xbf,
            Some(0xed) => 0x80..=0x9f,
            Some(0xf0) => 0x90..=0xbf,
            Some(0xf4) => 0x80..=0x8f,
            _ => 0x80..=0xbf,
        };
        if self.remaining != 0 && allowed.contains(&byte) {
            self.remaining -= 1;
            return true;
        }
        self.remaining = match byte {
            0xc2..=0xdf => 1,
            0xe0..=0xef => 2,
            0xf0..=0xf4 => 3,
            _ => 0,
        };
        self.lead = (self.remaining != 0).then_some(byte);
        false
    }
}
