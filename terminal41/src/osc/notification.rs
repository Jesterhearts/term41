//! OSC 99 notifications. The host owns focus and desktop notification IDs.

use std::collections::HashMap;
use std::collections::VecDeque;

use osc41::decode_base64;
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
    buttons: Vec<u8>,
    options: NotificationOptions,
    urgency: Option<u8>,
    occasion: Occasion,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct NotificationOptions {
    pub buttons: Vec<String>,
    pub icon: Vec<u8>,
    pub icon_name: Option<String>,
    pub report: bool,
    pub close_report: bool,
    pub timeout_ms: Option<i32>,
    pub mode: Option<C1Mode>,
}

impl NotificationOptions {
    pub fn response(
        &self,
        id: &str,
        button: Option<usize>,
    ) -> Option<Vec<u8>> {
        let id = if id.is_empty() { "0" } else { id };
        if !valid_id(id) {
            return None;
        }
        let mut reply = Vec::new();
        let mode = self.mode?;
        match button {
            None if self.close_report => {
                write_osc(&mut reply, mode, format_args!("99;i={id}:p=close;"))
            }
            Some(0) if self.report => write_osc(&mut reply, mode, format_args!("99;i={id};")),
            Some(n) if self.report && n <= self.buttons.len() => {
                write_osc(&mut reply, mode, format_args!("99;i={id};{n}"))
            }
            _ => return None,
        }
        Some(reply)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DesktopNotification {
    Show {
        id: String,
        title: String,
        body: String,
        urgency: u8,
        occasion: Occasion,
        options: NotificationOptions,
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

#[derive(Debug, PartialEq)]
struct Header<'a> {
    id: &'a str,
    part: &'a str,
    done: bool,
    encoded: bool,
    urgency: Option<u8>,
    occasion: Option<Occasion>,
    report: Option<bool>,
    close_report: Option<bool>,
    timeout_ms: Option<i32>,
    icon_name: Option<String>,
}

fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-+.".contains(&b))
}

fn parse_header(fields: &[u8]) -> Option<Header<'_>> {
    let fields = std::str::from_utf8(fields).ok()?;
    let mut id = "";
    let mut part = "title";
    let mut done = true;
    let mut encoded = false;
    let mut urgency = None;
    let mut occasion = None;
    let mut report = None;
    let mut close_report = None;
    let mut timeout_ms = None;
    let mut icon_name = None;
    for field in fields.split(':').filter(|s| !s.is_empty()) {
        let (key, value) = field.split_once('=')?;
        match key {
            "i" => id = value,
            "p" => part = value,
            "a" => {
                for action in value.split(',') {
                    match action {
                        "report" => report = Some(true),
                        "-report" => report = Some(false),
                        _ => {}
                    }
                }
            }
            "c" => close_report = Some(value == "1"),
            "w" => timeout_ms = value.parse::<i32>().ok().filter(|v| *v >= 0),
            "n" if value.len() <= 172 && icon_name.is_none() => {
                // Never let a remote application supply a file path or URI.
                icon_name = decode_base64(value.as_bytes())
                    .and_then(|v| String::from_utf8(v).ok())
                    .filter(|s| valid_id(s) && s.starts_with(|c: char| c.is_ascii_alphanumeric()));
            }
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
    if !valid_id(id) {
        return None;
    }
    Some(Header {
        id,
        part,
        done,
        encoded,
        urgency,
        occasion,
        report,
        close_report,
        timeout_ms,
        icon_name,
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub enum NotificationSupport {
    #[default]
    Text,
    ImagesAndClose,
    Interactive,
}

#[derive(Debug, PartialEq)]
pub(super) struct NotificationPacket<'a> {
    header: Header<'a>,
    payload: NotificationPayload<'a>,
}

#[derive(Debug, PartialEq)]
enum NotificationPayload<'a> {
    Control { empty: bool },
    Part(Option<std::borrow::Cow<'a, [u8]>>),
}

pub(super) fn parse_notification(data: &[u8]) -> Option<NotificationPacket<'_>> {
    use std::borrow::Cow;
    let split = data.iter().position(|&byte| byte == b';')?;
    let header = parse_header(&data[..split])?;
    let payload = &data[split + 1..];
    let parsed = match header.part {
        "?" | "close" => NotificationPayload::Control {
            empty: payload.is_empty(),
        },
        _ => NotificationPayload::Part(
            (payload.len() <= 4096)
                .then(|| {
                    if header.encoded {
                        decode_base64(payload).map(Cow::Owned)
                    } else {
                        Some(Cow::Borrowed(payload))
                    }
                })
                .flatten()
                .filter(|bytes| bytes.len() <= 2048),
        ),
    };
    Some(NotificationPacket {
        header,
        payload: parsed,
    })
}

pub(super) fn apply(
    NotificationPacket { header, payload }: NotificationPacket<'_>,
    pending: &mut Pending,
    support: NotificationSupport,
    mode: C1Mode,
    effects: &mut TerminalEffects,
) {
    let Header {
        id,
        part,
        done,
        urgency,
        occasion,
        report,
        close_report,
        timeout_ms,
        icon_name,
        ..
    } = header;
    if part == "?" {
        if !matches!(payload, NotificationPayload::Control { empty: true }) {
            return;
        }
        let support = match support {
            NotificationSupport::Interactive => {
                "p=title,body,close,buttons,icon:o=always,unfocused,invisible:u=0,1,2:a=report:c=1"
            }
            NotificationSupport::ImagesAndClose => {
                "p=title,body,close,icon:o=always,unfocused,invisible:u=0,1,2"
            }
            NotificationSupport::Text => "p=title,body:o=always,unfocused,invisible",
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
        if !id.is_empty() && matches!(payload, NotificationPayload::Control { empty: true }) {
            effects
                .kitty_notifications
                .push(DesktopNotification::Close(id.into()));
        }
        return;
    }
    let NotificationPayload::Part(Some(bytes)) = payload else {
        return;
    };
    let field = match part {
        "title" => &mut draft.title,
        "body" => &mut draft.body,
        "buttons" => &mut draft.buttons,
        "icon" => &mut draft.options.icon,
        _ => return,
    };
    let limit = if part == "icon" { 256 * 1024 } else { 8192 };
    if field.len() + bytes.len() > limit {
        return;
    }
    field.extend_from_slice(&bytes);
    draft.urgency = urgency.or(draft.urgency);
    draft.occasion = occasion.unwrap_or(draft.occasion);
    let options = &mut draft.options;
    options.mode = Some(mode);
    options.report = report.unwrap_or(options.report);
    options.close_report = close_report.unwrap_or(options.close_report);
    options.timeout_ms = timeout_ms.or(options.timeout_ms);
    if icon_name.is_some() {
        options.icon_name = icon_name;
    }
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
    let mut options = draft.options;
    if !draft.buttons.is_empty() {
        for label in std::str::from_utf8(&draft.buttons).ok()?.split('\u{2028}') {
            let label = super::bounded_metadata(label, 128);
            if label.trim().is_empty() || options.buttons.len() == 8 {
                return None;
            }
            options.buttons.push(label);
        }
    }
    Some(DesktopNotification::Show {
        options,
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
    fn queries_report_the_hosts_notification_support() {
        let mut term = TestTerm::new_80x24();
        term.pane.protocol.feature_permissions.notifications = true;
        for (support, images, actions) in [
            (NotificationSupport::Text, false, false),
            (NotificationSupport::ImagesAndClose, true, false),
            (NotificationSupport::Interactive, true, true),
        ] {
            term.pane.protocol.notification_support = support;
            term.process(b"\x1b]99;i=q:p=?;\x07");
            let reply = String::from_utf8(term.take_pending_output()).unwrap();
            assert_eq!(reply.contains(",icon"), images);
            assert_eq!(reply.contains(",close"), images);
            assert_eq!(reply.contains(",buttons"), actions);
            assert_eq!(reply.contains("a=report"), actions);
        }
    }

    #[test]
    fn permissions_gate_queries_and_multipart_delivery() {
        let mut t = TestTerm::new_80x24();
        t.process(b"\x1b]99;i=q:p=?;\x07\x1b]99;;hidden\x07");
        assert!(t.take_pending_output().is_empty());
        assert!(t.effects.kitty_notifications.is_empty());
        t.pane.protocol.feature_permissions.notifications = true;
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
                    options: NotificationOptions {
                        mode: Some(C1Mode::SevenBit),
                        ..Default::default()
                    },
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
    fn multipart_icon_and_action_metadata_survive_until_delivery() {
        let mut t = TestTerm::new_80x24();
        t.pane.protocol.feature_permissions.notifications = true;
        t.process(b"\x1b]99;i=x:d=0:p=icon:e=1;aA==\x07");
        t.process(b"\x1b]99;i=x:d=0:p=icon:e=1;aQ==\x07");
        t.process(b"\x1b]99;i=x:d=0:a=report:w=1200:n=ZGlhbG9nLWluZm9ybWF0aW9u;Title\x07");
        t.process(b"\x1b]99;i=x:a=-report:p=body;Body\x07");
        let batch = std::mem::take(&mut t.effects.kitty_notifications);
        let Some(DesktopNotification::Show { options, .. }) = batch.into_messages().next() else {
            panic!()
        };
        assert_eq!(options.icon, b"hi");
        assert_eq!(options.icon_name.as_deref(), Some("dialog-information"));
        assert_eq!(options.timeout_ms, Some(1200));
        assert!(options.response("x", Some(0)).is_none());
    }

    #[test]
    fn reports_use_original_button_numbers_and_validated_ids() {
        let mut t = TestTerm::new_80x24();
        t.pane.protocol.feature_permissions.notifications = true;
        t.process(b"\x1b]99;i=x:d=0:a=report:c=1:n=L3RtcA==;Build\x07");
        t.process("\x1b]99;i=x:p=buttons;Yes\u{2028}No\x07".as_bytes());
        let batch = std::mem::take(&mut t.effects.kitty_notifications);
        let Some(DesktopNotification::Show { options, .. }) = batch.into_messages().next() else {
            panic!()
        };
        assert_eq!(options.buttons, ["Yes", "No"]);
        assert_eq!(options.icon_name, None);
        assert_eq!(
            options.response("x", Some(2)).unwrap(),
            b"\x1b]99;i=x;2\x1b\\"
        );
        assert_eq!(
            options.response("", None).unwrap(),
            b"\x1b]99;i=0:p=close;\x1b\\"
        );
        assert!(options.response("x", Some(3)).is_none());
        assert!(options.response("\x1b", None).is_none());
    }

    #[test]
    fn encoded_body_keeps_words_separate() {
        let mut t = TestTerm::new_80x24();
        t.pane.protocol.feature_permissions.notifications = true;
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode("first\nsecond\tthird");
        t.process(format!("\x1b]99;p=body:e=1;{encoded}\x07").as_bytes());
        let batch = std::mem::take(&mut t.effects.kitty_notifications);
        assert!(matches!(batch.into_messages().next(),
            Some(DesktopNotification::Show { body, .. }) if body == "first second third"));
    }

    #[test]
    fn reset_discards_partial_messages() {
        let mut t = TestTerm::new_80x24();
        t.pane.protocol.feature_permissions.notifications = true;
        t.process(b"\x1b]99;i=job:d=0;old\x07\x1bc\x1b]99;i=job;e\x07");
        assert!(
            matches!(std::mem::take(&mut t.effects.kitty_notifications).into_messages().next(), Some(DesktopNotification::Show { title, .. }) if title == "e")
        );
    }
}
