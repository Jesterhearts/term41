use clip41::Clipboard;
use clip41::ClipboardKind;
use terminal41::ClipboardRequest;
use terminal41::ImmediateClipboardRequest;
use terminal41::io::clipboard::ClipboardKind as OscClipboardKind;
use terminal41::io::clipboard::write_osc52_read_response;

fn desktop_selection(kind: OscClipboardKind) -> ClipboardKind {
    match kind {
        OscClipboardKind::Clipboard => ClipboardKind::Clipboard,
        OscClipboardKind::Primary => ClipboardKind::Primary,
    }
}

/// Apply an OSC 52 request after policy has allowed it.
pub(super) fn apply_request(
    clipboard: &mut Clipboard,
    request: ClipboardRequest,
    host_bytes: &mut Vec<u8>,
) {
    match request {
        ClipboardRequest::Read {
            kind,
            response_selector,
            c1_mode,
        } => {
            if let Some(text) = clipboard.get(desktop_selection(kind)) {
                write_osc52_read_response(host_bytes, &text, &response_selector, c1_mode);
            }
        }
        ClipboardRequest::Write { kinds, text } => {
            for kind in kinds {
                clipboard.set(desktop_selection(kind), &text);
            }
        }
    }
}

pub(crate) fn resolve_immediate_requests(
    clipboard: &mut Clipboard,
    host_bytes: Vec<u8>,
    requests: Vec<ImmediateClipboardRequest>,
) -> Vec<u8> {
    if requests.is_empty() {
        return host_bytes;
    }

    let mut resolved = Vec::with_capacity(host_bytes.len());
    let mut copied = 0;
    for request in requests {
        let end = request.after_host_bytes;
        debug_assert!((copied..=host_bytes.len()).contains(&end));
        resolved.extend_from_slice(&host_bytes[copied..end]);
        apply_request(clipboard, request.request, &mut resolved);
        copied = end;
    }
    resolved.extend_from_slice(&host_bytes[copied..]);
    resolved
}

pub(super) fn paste_text(
    clipboard: &mut Clipboard,
    kind: ClipboardKind,
) -> Option<String> {
    clipboard.get(kind).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use config41::ClipboardPermissions;
    use config41::PermissionPolicy;
    use terminal41::TerminalProcessor;
    use terminal41::settings::RuntimeSettings;
    use terminal41::test_support::TestTerm;

    use super::*;

    #[test]
    fn allowed_clipboard_requests_keep_their_order_across_parser_batches() {
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.feature_permissions.clipboard = ClipboardPermissions {
            read: PermissionPolicy::Allow,
            write: PermissionPolicy::Allow,
        };
        term.inner.apply_settings(RuntimeSettings::from(&config));
        let mut processor = TerminalProcessor::new();
        let mut effects =
            processor.process_bytes(&mut term.inner, b"\x1b[5n\x1b]52;p;aGk=\x07\x1b]52;p;?\x07");
        effects.extend(processor.process_bytes(&mut term.inner, b"\x1b[6n\x1b]52;c;?\x07\x1b[5n"));
        assert!(effects.clipboard_requests.is_empty());

        let mut clipboard = Clipboard::in_memory();
        assert_eq!(
            resolve_immediate_requests(
                &mut clipboard,
                effects.host_bytes,
                effects.immediate_clipboard_requests,
            ),
            b"\x1b[0n\x1b]52;p;aGk=\x1b\\\x1b[1;1R\x1b]52;c;\x1b\\\x1b[0n"
        );
        assert_eq!(clipboard.get(ClipboardKind::Primary).as_deref(), Some("hi"));
    }

    #[test]
    fn terminal_paste_ignores_empty_clipboard_text() {
        let mut clipboard = Clipboard::in_memory();
        assert_eq!(paste_text(&mut clipboard, ClipboardKind::Clipboard), None);
        clipboard.set(ClipboardKind::Clipboard, "hello");
        assert_eq!(
            paste_text(&mut clipboard, ClipboardKind::Clipboard).as_deref(),
            Some("hello")
        );
    }
}
