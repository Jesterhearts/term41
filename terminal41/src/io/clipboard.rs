//! Clipboard-to-host byte conversion helpers.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use vte_mode41::C1Mode;

use crate::conformance;

/// Desktop clipboard selection addressed by OSC 52.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    Clipboard,
    Primary,
}

/// Host-driven OSC 52 operation to perform if policy allows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardRequest {
    /// Read one local clipboard selection and report it to the PTY.
    Read {
        /// Selection requested by the host.
        kind: ClipboardKind,
        /// Selector bytes to echo in the OSC 52 response.
        response_selector: Vec<u8>,
        /// C1 encoding mode for the OSC response.
        c1_mode: C1Mode,
    },
    /// Write text to one or more local clipboard selections.
    Write {
        /// Selections targeted by the host.
        kinds: Vec<ClipboardKind>,
        /// Decoded UTF-8 text to write.
        text: String,
    },
}

impl ClipboardRequest {
    /// Short human-readable feature name for permission UI.
    pub fn permission_feature(&self) -> &'static str {
        match self {
            Self::Read { .. } => "clipboard read",
            Self::Write { .. } => "clipboard write",
        }
    }
}

/// Append pasted text to `pending_output`, wrapping it in bracketed-paste
/// markers when mode 2004 is active.
pub fn paste(
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
    bracketed_paste: bool,
    text: &str,
) {
    const PASTE_END: &str = "\x1b[201~";
    if bracketed_paste {
        conformance::write_csi(pending_output, c1_mode, format_args!("200~"));
        for chunk in text.split(PASTE_END) {
            pending_output.extend_from_slice(chunk.as_bytes());
        }
        conformance::write_csi(pending_output, c1_mode, format_args!("201~"));
    } else {
        for chunk in text.split(PASTE_END) {
            pending_output.extend_from_slice(chunk.as_bytes());
        }
    }
}

/// Append the OSC 52 reply for a successful clipboard read.
pub fn write_osc52_read_response(
    pending_output: &mut Vec<u8>,
    text: &str,
    response_selector: &[u8],
    c1_mode: C1Mode,
) {
    let encoded = BASE64.encode(text.as_bytes());
    conformance::push_osc_prefix(pending_output, c1_mode);
    pending_output.extend_from_slice(b"52;");
    pending_output.extend_from_slice(response_selector);
    pending_output.push(b';');
    pending_output.extend_from_slice(encoded.as_bytes());
    conformance::push_st(pending_output, c1_mode);
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;

    #[test]
    fn paste_default_is_raw() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"hello\n");
    }

    #[test]
    fn paste_wraps_when_mode_2004_enabled() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        assert!(term.modes.bracketed_paste);
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"\x1b[200~hello\n\x1b[201~");
    }

    #[test]
    fn forced_bracketed_paste_wraps_without_mode_2004() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        assert!(!term.modes.bracketed_paste);
        term.paste_text_bracketed("hello\n");
        assert_eq!(term.take_pending_output(), b"\x1b[200~hello\n\x1b[201~");
    }

    #[test]
    fn forced_bracketed_paste_scrubs_embedded_end_marker() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.paste_text_bracketed("evil\x1b[201~injection");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[200~evilinjection\x1b[201~"
        );
    }

    #[test]
    fn paste_wraps_with_8bit_csi_after_s8c1t() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h\x1b G");
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"\x9b200~hello\n\x9b201~");
    }

    #[test]
    fn decrst_2004_disables_bracketed_paste() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        term.process(b"\x1b[?2004l");
        assert!(!term.modes.bracketed_paste);
        term.paste_text("hi");
        assert_eq!(term.take_pending_output(), b"hi");
    }

    #[test]
    fn paste_scrubs_embedded_end_marker() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        term.paste_text("evil\x1b[201~injection");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[200~evilinjection\x1b[201~"
        );
    }
}
