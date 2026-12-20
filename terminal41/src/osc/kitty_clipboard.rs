//! Kitty OSC 5522 framing. Only the UTF-8 representation can cross the
//! platform text clipboard boundary.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clip41::ClipboardKind;
use config41::PermissionPolicy;
use utils41::Instant;

use crate::C1Mode;
use crate::Terminal;
use crate::TerminalEffects;
use crate::conformance::write_osc;
use crate::io::clipboard::ClipboardRequest;
use crate::io::clipboard::{
    self,
};
use crate::processing::PAYLOAD_IDLE_TIMEOUT;

const TEXT: &str = "text/plain";
const UTF8: &str = "text/plain;charset=utf-8";
const MAX_TYPES: usize = 32;
const MAX_PACKET: usize = 4096_usize.div_ceil(3) * 4;

#[derive(Debug, Clone)]
pub(crate) struct Reply {
    mode: C1Mode,
    id: String,
    operation: &'static str,
    mime: &'static str,
    primary: bool,
}

impl Reply {
    pub(crate) fn status(
        &self,
        out: &mut Vec<u8>,
        status: &str,
    ) {
        write_osc(
            out,
            self.mode,
            format_args!("5522;type={}:status={status}{}", self.operation, self.id),
        );
    }

    pub(crate) fn read(
        &self,
        out: &mut Vec<u8>,
        data: &[u8],
    ) {
        self.status(out, if self.primary { "OK:loc=primary" } else { "OK" });
        let mime = STANDARD.encode(self.mime);
        for chunk in data.chunks(4096) {
            write_osc(
                out,
                self.mode,
                format_args!(
                    "5522;type=read:status=DATA{}:mime={mime};{}",
                    self.id,
                    STANDARD.encode(chunk)
                ),
            );
        }
        self.status(out, "DONE");
    }
}

pub(crate) fn paste_event(
    mode: C1Mode,
    kind: ClipboardKind,
) -> Vec<u8> {
    let mut out = Vec::new();
    let reply = Reply {
        mode,
        id: String::new(),
        operation: "read",
        primary: kind == ClipboardKind::Primary,
        mime: ".",
    };
    reply.read(&mut out, TEXT.as_bytes());
    out
}

#[derive(Debug)]
pub(crate) struct Transfer {
    pub(crate) deadline: Instant,
    kind: ClipboardKind,
    reply: Reply,
    encoded: usize,
    parts: Vec<(String, Vec<u8>)>,
    text_alias: Option<String>,
}

fn decode(value: &[u8]) -> Result<String, &'static str> {
    let bytes = STANDARD.decode(value).map_err(|_| "EINVAL")?;
    String::from_utf8(bytes).map_err(|_| "EINVAL")
}

fn text_type(mime: &str) -> Option<&'static str> {
    [TEXT, UTF8]
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(mime))
}

impl Transfer {
    fn append(
        &mut self,
        packet: Packet<'_>,
    ) -> Result<(), &'static str> {
        let mime = decode(packet.mime.ok_or("EINVAL")?)?;
        if mime.is_empty() || mime.len() > 256 || !mime.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("EINVAL");
        }
        self.encoded += packet.payload.len();
        if self.encoded > osc41::MAX_ENCODED_WRITE_BYTES || packet.payload.len() > MAX_PACKET {
            return Err("EFBIG");
        }
        self.deadline = Instant::now() + PAYLOAD_IDLE_TIMEOUT;
        if packet.action == b"walias" {
            if decode(packet.payload)?
                .split_ascii_whitespace()
                .any(|name| text_type(name).is_some())
            {
                self.text_alias = Some(mime);
            }
            return Ok(());
        }
        if !self.parts.last().is_some_and(|(last, _)| *last == mime) {
            if self.parts.len() >= MAX_TYPES {
                return Err("EFBIG");
            }
            if self.parts.iter().any(|(other, _)| *other == mime) {
                return Err("EINVAL");
            }
            self.parts.push((mime, Vec::new()));
        }
        // A packet can end in the middle of a base64 quartet.
        self.parts
            .last_mut()
            .unwrap()
            .1
            .extend_from_slice(packet.payload);
        Ok(())
    }

    fn finish(&self) -> Result<ClipboardRequest, &'static str> {
        let mut text = None;
        for (mime, payload) in &self.parts {
            let bytes = STANDARD.decode(payload).map_err(|_| "EINVAL")?;
            if text_type(mime).is_some() || self.text_alias.as_ref() == Some(mime) {
                text = Some(String::from_utf8(bytes).map_err(|_| "EINVAL")?);
            }
        }
        Ok(ClipboardRequest::Write {
            kinds: vec![self.kind],
            text: text.ok_or("ENOSYS")?,
        })
    }
}

#[derive(Default)]
struct Packet<'a> {
    action: &'a [u8],
    mime: Option<&'a [u8]>,
    location: &'a [u8],
    id: String,
    payload: &'a [u8],
    response: bool,
}

fn parse(data: &[u8]) -> Packet<'_> {
    let mut fields = data.splitn(2, |&b| b == b';');
    let metadata = fields.next().unwrap_or_default();
    let mut packet = Packet {
        payload: fields.next().unwrap_or_default(),
        ..Default::default()
    };
    for field in metadata.split(|&b| b == b':') {
        let Some((key, value)) = osc41::split_key_value(field) else {
            continue;
        };
        match key {
            b"status" => packet.response = true,
            b"type" => packet.action = value,
            b"mime" => packet.mime = Some(value),
            b"loc" => packet.location = value,
            b"id" => {
                let id: String = value
                    .iter()
                    .copied()
                    .filter(|b| b.is_ascii_alphanumeric() || b"-_+.".contains(b))
                    .take(256)
                    .map(char::from)
                    .collect();
                if !id.is_empty() {
                    packet.id = format!(":id={id}");
                }
            }
            _ => {}
        }
    }
    packet
}

pub(super) fn apply(
    data: &[u8],
    term: &mut Terminal,
    effects: &mut TerminalEffects,
) {
    let packet = parse(data);
    // A PTY with echo enabled can send our own replies back to us.
    if packet.response {
        return;
    }
    let permissions = &term.protocol.feature_permissions.clipboard;
    let mode = term.modes.c1_mode;
    let out = &mut effects.host_bytes;
    if matches!(packet.action, b"wdata" | b"walias") {
        let Some(mut transfer) = term.protocol.kitty_clipboard.take() else {
            return;
        };
        if !packet.id.is_empty() && packet.id != transfer.reply.id {
            transfer.reply.status(out, "EINVAL");
            return;
        }
        if packet.action == b"wdata" && packet.mime.is_none() && packet.payload.is_empty() {
            match transfer.finish() {
                Ok(request) => clipboard::submit_kitty(term, effects, request, transfer.reply),
                Err(status) => transfer.reply.status(out, status),
            }
        } else if let Err(status) = transfer.append(packet) {
            transfer.reply.status(out, status);
        } else {
            term.protocol.kitty_clipboard = Some(transfer);
        }
        return;
    }
    let (operation, policy) = match packet.action {
        b"write" => {
            term.protocol.kitty_clipboard = None;
            term.pending_clipboard_read.cancel_kitty_write();
            ("write", permissions.write)
        }
        b"read" => ("read", permissions.read),
        _ => return,
    };
    let mut reply = Reply {
        mode,
        operation,
        id: packet.id,
        primary: packet.location == b"primary",
        mime: ".",
    };
    let kind = match packet.location {
        b"" | b"clipboard" => ClipboardKind::Clipboard,
        b"primary" => ClipboardKind::Primary,
        _ => return reply.status(out, "ENOSYS"),
    };
    if policy == PermissionPolicy::Deny {
        return reply.status(out, "EPERM");
    }
    if operation == "write" {
        if packet.mime.is_some() || !packet.payload.is_empty() {
            return reply.status(out, "EINVAL");
        }
        term.protocol.kitty_clipboard = Some(Transfer {
            deadline: Instant::now() + PAYLOAD_IDLE_TIMEOUT,
            kind,
            reply,
            encoded: 0,
            parts: Vec::new(),
            text_alias: None,
        });
        return;
    }
    let Ok(types) = decode(packet.payload) else {
        return;
    };
    if types == "." {
        // This is the fixed set offered by the text backend. No clipboard
        // data is read until an application asks for a representation.
        return reply.read(out, TEXT.as_bytes());
    }
    let Some(mime) = types.split_ascii_whitespace().find_map(text_type) else {
        return reply.read(out, &[]);
    };
    reply.mime = mime;
    let request = ClipboardRequest::Read {
        kind,
        response_selector: Vec::new(),
        c1_mode: mode,
    };
    clipboard::submit_kitty(term, effects, request, reply);
}
