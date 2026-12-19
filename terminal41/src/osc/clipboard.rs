use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clip41::Clipboard;
use clip41::ClipboardKind;
use config41::ClipboardPermissions;
use config41::PermissionPolicy;

use crate::C1Mode;
use crate::io::clipboard::ClipboardReads;
use crate::io::clipboard::ClipboardRequest;
use crate::io::clipboard::queue_clipboard_approval;

// Decoding is one parser action, even with automatic approval.
const MAX_ENCODED_WRITE_BYTES: usize = 1024 * 1024;
const MAX_SELECTOR_BYTES: usize = 16;
// Both separators follow the command number: ;selection;payload
pub(crate) const MAX_CLIPBOARD_FIELDS: usize = 2 + MAX_SELECTOR_BYTES + MAX_ENCODED_WRITE_BYTES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClipboardAction {
    Read {
        kind: ClipboardKind,
        response_selector: Vec<u8>,
    },
    Write {
        kinds: Vec<ClipboardKind>,
        text: String,
    },
}

pub(super) fn parse(
    rest: &[u8],
    permissions: &ClipboardPermissions,
) -> Option<ClipboardAction> {
    let mut fields = rest.splitn(2, |&byte| byte == b';');
    let pc = fields.next()?;
    let pd = fields.next()?;
    if pc.len() > MAX_SELECTOR_BYTES
        || !pc
            .iter()
            .all(|b| matches!(b, b'c' | b'p' | b's' | b'q' | b'0'..=b'7'))
    {
        return None;
    }
    let kinds = resolve_selectors(pc);

    if pd == b"?" {
        if permissions.read == PermissionPolicy::Deny {
            return None;
        }
        let kind = *kinds.first()?;
        let response_selector = if pc.is_empty() {
            b"c".to_vec()
        } else {
            pc.to_vec()
        };
        return Some(ClipboardAction::Read {
            kind,
            response_selector,
        });
    }

    if permissions.write == PermissionPolicy::Deny {
        return None;
    }
    if pd.len() > MAX_ENCODED_WRITE_BYTES {
        debug!("Clipboard write exceeds the OSC 52 payload limit");
        return None;
    }
    let decoded = decode_osc52(pd)?;
    let text = String::from_utf8(decoded).ok()?;
    if kinds.is_empty() {
        return None;
    }
    Some(ClipboardAction::Write { kinds, text })
}

pub(super) fn apply(
    action: ClipboardAction,
    clipboard: &mut Clipboard,
    pending_read: &mut ClipboardReads,
    c1_mode: C1Mode,
    effects: &mut crate::TerminalEffects,
    clipboard_permissions: &ClipboardPermissions,
) {
    match action {
        ClipboardAction::Read {
            kind,
            response_selector,
        } => match clipboard_permissions.read {
            PermissionPolicy::Allow => {
                if !crate::io::clipboard::begin_clipboard_read(
                    clipboard,
                    kind,
                    response_selector,
                    c1_mode,
                    pending_read,
                    effects,
                ) {
                    effects.bell = true;
                }
            }
            PermissionPolicy::Ask => {
                queue_clipboard_approval(
                    pending_read,
                    effects,
                    ClipboardRequest::Read {
                        kind,
                        response_selector,
                        c1_mode,
                    },
                );
            }
            PermissionPolicy::Deny => {}
        },
        ClipboardAction::Write { kinds, text } => match clipboard_permissions.write {
            PermissionPolicy::Allow => {
                if !crate::io::clipboard::begin_clipboard_write(
                    clipboard,
                    pending_read,
                    kinds,
                    text,
                ) {
                    effects.bell = true;
                }
            }
            PermissionPolicy::Ask => {
                queue_clipboard_approval(
                    pending_read,
                    effects,
                    ClipboardRequest::Write { kinds, text },
                );
            }
            PermissionPolicy::Deny => {}
        },
    }
}

/// Resolve xterm OSC 52 selector characters into concrete clipboard kinds.
///
/// Selectors: `c` and digits `0`..`7` target the clipboard; `p`, `s`, `q`
/// target the primary selection. An empty selector defaults to the clipboard
/// (matches how most apps use OSC 52 in practice). Reads use the first
/// resolved selection.
fn resolve_selectors(pc: &[u8]) -> Vec<ClipboardKind> {
    if pc.is_empty() {
        return vec![ClipboardKind::Clipboard];
    }
    let mut kinds = Vec::new();
    for &b in pc {
        let kind = match b {
            b'c' | b'0'..=b'7' => ClipboardKind::Clipboard,
            b'p' | b's' | b'q' => ClipboardKind::Primary,
            _ => continue,
        };
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
}

/// Base64 decode with whitespace stripping. Some apps fold long payloads
/// with embedded newlines, and xterm tolerates that.
fn decode_osc52(data: &[u8]) -> Option<Vec<u8>> {
    if !data.iter().any(u8::is_ascii_whitespace) {
        return BASE64.decode(data).ok();
    }
    let filtered: Vec<u8> = data
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    BASE64.decode(&filtered).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn automatic_and_prompted_writes_share_the_encoded_limit() {
        let mut payload = b"c;".to_vec();
        payload.extend_from_slice(&b"YWJj".repeat(MAX_ENCODED_WRITE_BYTES / 4));
        for write in [PermissionPolicy::Allow, PermissionPolicy::Ask] {
            let permissions = ClipboardPermissions {
                write,
                ..Default::default()
            };
            assert!(parse(&payload, &permissions).is_some());
            payload.push(b' ');
            assert!(parse(&payload, &permissions).is_none());
            payload.pop();
        }
        assert_eq!(decode_osc52(b"YW\nJj").unwrap(), b"abc");
    }

    #[test]
    fn maximum_write_survives_parser_slices_and_overflow_preserves_clipboard() {
        let mut term = TestTerm::new_80x24();
        term.clipboard = Clipboard::in_memory();
        term.protocol.feature_permissions.clipboard.write = PermissionPolicy::Allow;
        for extra in [false, true] {
            term.clipboard.set(ClipboardKind::Clipboard, "old");
            term.process(b"\x1b]52;cccccccccccccccc;");
            let chunk = b"YWJj".repeat(1024);
            for _ in 0..MAX_ENCODED_WRITE_BYTES / chunk.len() {
                term.process(&chunk);
            }
            if extra {
                term.process(b" ");
            }
            term.process(b"\x07");
            let text = term.clipboard.get(ClipboardKind::Clipboard).unwrap();
            if extra {
                assert_eq!(text, "old");
            } else {
                assert_eq!(text.len(), MAX_ENCODED_WRITE_BYTES / 4 * 3);
            }
        }
    }

    #[test]
    fn osc_52_read_uses_the_first_requested_selection() {
        let mut term = TestTerm::new_80x24();
        term.clipboard = Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "C");
        term.clipboard.set(ClipboardKind::Primary, "P");
        term.protocol.feature_permissions.clipboard.read = PermissionPolicy::Allow;

        term.process(b"\x1b]52;pc;?\x07\x1b]52;cp;?\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]52;pc;UA==\x1b\\\x1b]52;cp;Qw==\x1b\\"
        );
    }

    #[test]
    fn osc_52_write_approval_overflow_rings_bell_across_batch_boundaries() {
        let accepted = b"\x1b]52;c;QQ==\x07\x1b]52;c;Qg==\x07\x1b]52;c;Qw==\x07\x1b]52;c;RA==\x07";
        let overflow = b"\x1b]52;c;RQ==\x07";
        for split in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.protocol.feature_permissions.clipboard.write = PermissionPolicy::Ask;
            if split {
                term.process(accepted);
                assert!(!term.effects.bell);
                term.process(overflow);
            } else {
                term.process(&[accepted.as_slice(), overflow].concat());
            }
            assert_eq!(
                term.effects.clipboard_requests.len(),
                crate::effects::MAX_PERMISSION_REQUESTS
            );
            assert!(term.effects.bell, "split batches: {split}");
        }
    }

    #[test]
    fn osc_52_requires_a_separator_before_an_empty_payload() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.clipboard = Clipboard::in_memory();
        term.protocol.feature_permissions.clipboard.write = PermissionPolicy::Allow;
        term.process(b"\x1b]52;c;aGVsbG8=\x07");

        term.process(b"\x1b]52;c\x07");
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("hello")
        );

        term.process(b"\x1b]52;c;\x07");
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }
}
