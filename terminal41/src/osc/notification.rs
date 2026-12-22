//! OSC 99 text notifications. The host owns focus and desktop notification IDs.

use std::collections::HashMap;
use std::collections::VecDeque;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use utils41::Instant;

use crate::C1Mode;
use crate::TerminalEffects;
use crate::conformance::write_osc;

const LIMIT: usize = 8;
pub(crate) type Pending = HashMap<String, (Instant, Draft)>;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occasion {
    #[default]
    Always,
    Unfocused,
    Invisible,
}

#[derive(Default, Debug)]
pub(crate) struct Draft {
    title: Vec<u8>,
    body: Vec<u8>,
    urgency: Option<u8>,
    occasion: Occasion,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DesktopNotification {
    Show {
        id: String,
        title: String,
        body: String,
        urgency: u8,
        occasion: Occasion,
    },
    Close(String),
}

#[derive(Default, Debug)]
pub struct NotificationBatch(VecDeque<DesktopNotification>);

impl NotificationBatch {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn push(
        &mut self,
        message: DesktopNotification,
    ) {
        if self.0.len() == LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(message);
    }

    pub fn extend(
        &mut self,
        other: Self,
    ) {
        for message in other.0 {
            self.push(message);
        }
    }

    pub fn into_messages(self) -> impl Iterator<Item = DesktopNotification> {
        self.0.into_iter()
    }
}

struct Header<'a> {
    id: &'a str,
    part: &'a str,
    done: bool,
    encoded: bool,
    urgency: Option<u8>,
    occasion: Option<Occasion>,
}

fn parse_header(fields: &[u8]) -> Option<Header<'_>> {
    let fields = std::str::from_utf8(fields).ok()?;
    let mut id = "";
    let mut part = "title";
    let mut done = true;
    let mut encoded = false;
    let mut urgency = None;
    let mut occasion = None;
    for field in fields.split(':').filter(|s| !s.is_empty()) {
        let (key, value) = field.split_once('=')?;
        match key {
            "i" => id = value,
            "p" => part = value,
            "d" if matches!(value, "0" | "1") => done = value == "1",
            "e" if matches!(value, "0" | "1") => encoded = value == "1",
            "u" if matches!(value, "0" | "1" | "2") => urgency = Some(value.as_bytes()[0] - b'0'),
            "o" => {
                occasion = Some(match value {
                    "always" => Occasion::Always,
                    "unfocused" => Occasion::Unfocused,
                    "invisible" => Occasion::Invisible,
                    _ => return None,
                })
            }
            "d" | "e" | "u" => return None,
            _ => {}
        }
    }
    // Only this restricted alphabet may be echoed to the PTY.
    if id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-+.".contains(&b))
    {
        return None;
    }
    Some(Header {
        id,
        part,
        done,
        encoded,
        urgency,
        occasion,
    })
}

pub(super) fn apply(
    data: &[u8],
    pending: &mut Pending,
    mode: C1Mode,
    effects: &mut TerminalEffects,
) {
    let Some(split) = data.iter().position(|b| *b == b';') else {
        return;
    };
    let Some(Header {
        id,
        part,
        done,
        encoded,
        urgency,
        occasion,
    }) = parse_header(&data[..split])
    else {
        return;
    };
    let payload = &data[split + 1..];
    if part == "?" {
        if !payload.is_empty() {
            return;
        }
        let support = if cfg!(target_os = "linux") {
            "p=title,body,close:o=always,unfocused,invisible:u=0,1,2"
        } else {
            "p=title,body:o=always,unfocused,invisible"
        };
        write_osc(
            &mut effects.host_bytes,
            mode,
            format_args!("99;i={id}:p=?;{support}"),
        );
        return;
    }
    let mut draft = pending
        .remove(id)
        .map(|(_, draft)| draft)
        .unwrap_or_default();
    if part == "close" {
        if !id.is_empty() && payload.is_empty() {
            effects
                .kitty_notifications
                .push(DesktopNotification::Close(id.into()));
        }
        return;
    }
    if payload.len() > 4096 {
        return;
    }
    let decoded;
    let bytes = if encoded {
        let engine = if payload.ends_with(b"=") {
            &STANDARD
        } else {
            &STANDARD_NO_PAD
        };
        let Ok(data) = engine.decode(payload) else {
            return;
        };
        decoded = data;
        &decoded[..]
    } else {
        payload
    };
    if bytes.len() > 2048 {
        return;
    }
    let field = match part {
        "title" => &mut draft.title,
        "body" => &mut draft.body,
        _ => return,
    };
    if field.len() + bytes.len() > 8192 {
        return;
    }
    field.extend_from_slice(bytes);
    draft.urgency = urgency.or(draft.urgency);
    draft.occasion = occasion.unwrap_or(draft.occasion);
    if !done {
        if pending.len() < LIMIT {
            pending.insert(
                id.into(),
                (
                    Instant::now() + crate::processing::PAYLOAD_IDLE_TIMEOUT,
                    draft,
                ),
            );
        }
        return;
    }
    if let Some(message) = finish(id, draft) {
        effects.kitty_notifications.push(message);
    }
}

fn finish(
    id: &str,
    draft: Draft,
) -> Option<DesktopNotification> {
    let (Ok(title), Ok(body)) = (
        std::str::from_utf8(&draft.title),
        std::str::from_utf8(&draft.body),
    ) else {
        return None;
    };
    let title = super::bounded_metadata(title, 512);
    // The assembled body is already size limited. Preserve word boundaries
    // when flattening line breaks and tabs in base64 payloads.
    let body = crate::single_line_display_text(body, Some(' '));
    if title.trim().is_empty() && body.trim().is_empty() {
        return None;
    }
    Some(DesktopNotification::Show {
        id: id.into(),
        title,
        body,
        urgency: draft.urgency.unwrap_or(1),
        occasion: draft.occasion,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn permissions_gate_queries_and_multipart_delivery() {
        let mut t = TestTerm::new_80x24();
        t.process(b"\x1b]99;i=q:p=?;\x07\x1b]99;;hidden\x07");
        assert!(t.take_pending_output().is_empty());
        assert!(t.effects.kitty_notifications.is_empty());
        t.protocol.feature_permissions.notifications = true;
        t.process(b"\x1b]99;i=q:p=?;\x07");
        assert!(
            t.take_pending_output()
                .starts_with(b"\x1b]99;i=q:p=?;p=title,body")
        );
        t.process(b"\x1b]99;i=bad id:p=?;\x07\x1b]99;i=q:p=?;p=title\x07");
        assert!(t.take_pending_output().is_empty());
        t.process(b"\x1b]99;i=job:u=2:d=0:o=unfocused;Build\x07\x1b]99;i=job:p=body:e=1;RG9uZQ==\x07\x1b]99;i=job:p=close;\x07");
        let batch = std::mem::take(&mut t.effects.kitty_notifications);
        assert_eq!(
            batch.into_messages().collect::<Vec<_>>(),
            [
                DesktopNotification::Show {
                    id: "job".into(),
                    title: "Build".into(),
                    body: "Done".into(),
                    urgency: 2,
                    occasion: Occasion::Unfocused
                },
                DesktopNotification::Close("job".into()),
            ]
        );
    }

    #[test]
    fn encoded_body_keeps_words_separate() {
        let mut t = TestTerm::new_80x24();
        t.protocol.feature_permissions.notifications = true;
        let encoded = STANDARD.encode("first\nsecond\tthird");
        t.process(format!("\x1b]99;p=body:e=1;{encoded}\x07").as_bytes());
        let batch = std::mem::take(&mut t.effects.kitty_notifications);
        assert!(matches!(batch.into_messages().next(),
            Some(DesktopNotification::Show { body, .. }) if body == "first second third"));
    }

    #[test]
    fn reset_discards_partial_messages() {
        let mut t = TestTerm::new_80x24();
        t.protocol.feature_permissions.notifications = true;
        t.process(b"\x1b]99;i=job:d=0;old\x07\x1bc\x1b]99;i=job;e\x07");
        assert!(
            matches!(std::mem::take(&mut t.effects.kitty_notifications).into_messages().next(), Some(DesktopNotification::Show { title, .. }) if title == "e")
        );
    }
}
