#[derive(Clone, Copy, Default)]
pub(crate) struct Utf8Boundary {
    remaining: u8,
    lead: Option<u8>,
}

impl Utf8Boundary {
    #[cfg(unix)]
    pub(crate) fn advance(
        &mut self,
        bytes: &[u8],
    ) {
        for &byte in bytes {
            self.continuation(byte);
        }
    }

    pub(crate) fn continuation(
        &mut self,
        byte: u8,
    ) -> bool {
        // Follow vtepp's string lexer: an invalid continuation starts a new
        // byte, which may be a standalone terminal control.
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

    pub(crate) fn continuation_at(
        self,
        bytes: &[u8],
        index: usize,
    ) -> bool {
        // At most three preceding bytes can be part of the current scalar.
        let start = index.saturating_sub(3);
        let mut boundary = if start == 0 { self } else { Self::default() };
        for &byte in &bytes[start..index] {
            boundary.continuation(byte);
        }
        boundary.continuation(bytes[index])
    }

    pub(crate) fn control_starts(
        mut self,
        bytes: &[u8],
        escape: [u8; 2],
        c1: u8,
    ) -> impl Iterator<Item = (usize, usize)> + '_ {
        bytes.iter().enumerate().filter_map(move |(index, &byte)| {
            let continuation = self.continuation(byte);
            if byte == c1 && !continuation {
                Some((index, index + 1))
            } else if bytes[index..].starts_with(&escape) {
                Some((index, index + escape.len()))
            } else {
                None
            }
        })
    }
}
