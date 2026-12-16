use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clip41::Clipboard;
use clip41::ClipboardKind;
use config41::ClipboardPermissions;
use config41::PermissionPolicy;

use crate::C1Mode;
use crate::io::clipboard::ClipboardReads;
use crate::io::clipboard::ClipboardRequest;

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
    queue_full: bool,
) -> Option<ClipboardAction> {
    let mut fields = rest.splitn(2, |&byte| byte == b';');
    let pc = fields.next()?;
    let pd = fields.next()?;
    if pc.len() > 16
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
    if permissions.write == PermissionPolicy::Ask && (queue_full || pd.len() > 1024 * 1024) {
        debug!("Clipboard write exceeds the approval queue or payload limit");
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
                crate::io::clipboard::begin_clipboard_read(
                    clipboard,
                    kind,
                    response_selector,
                    c1_mode,
                    crate::io::clipboard::ClipboardReadOrigin::Automatic,
                    pending_read,
                    effects,
                );
            }
            PermissionPolicy::Ask => {
                if effects.clipboard_requests.len() >= crate::effects::MAX_PERMISSION_REQUESTS {
                    debug!("Clipboard read approval queue is full");
                } else {
                    crate::effects::push_permission(
                        &mut effects.clipboard_requests,
                        ClipboardRequest::Read {
                            kind,
                            response_selector,
                            c1_mode,
                        },
                    );
                }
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
                    None,
                ) {
                    effects.bell = true;
                }
            }
            PermissionPolicy::Ask => {
                crate::effects::push_permission(
                    &mut effects.clipboard_requests,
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
/// (matches how most apps use OSC 52 in practice).
fn resolve_selectors(pc: &[u8]) -> Vec<ClipboardKind> {
    let mut seen_clipboard = false;
    let mut seen_primary = false;
    for &b in pc {
        match b {
            b'c' | b'0'..=b'7' => seen_clipboard = true,
            b'p' | b's' | b'q' => seen_primary = true,
            _ => {}
        }
    }
    let mut out = Vec::new();
    if pc.is_empty() || seen_clipboard {
        out.push(ClipboardKind::Clipboard);
    }
    if seen_primary {
        out.push(ClipboardKind::Primary);
    }
    out
}

/// Base64 decode with whitespace stripping. Some apps fold long payloads
/// with embedded newlines, and xterm tolerates that.
fn decode_osc52(data: &[u8]) -> Option<Vec<u8>> {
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
