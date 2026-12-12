#[derive(Clone, Copy, Default)]
pub(crate) struct Utf8Boundary(vtepp::Utf8Boundary);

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
        self.0.continuation(byte)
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
