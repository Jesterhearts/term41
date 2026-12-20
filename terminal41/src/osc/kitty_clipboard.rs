//! Kitty OSC 5522 framing and bounded assembly of MIME representations.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clip41::ClipboardKind;
use clip41::mime::Formats;
use clip41::mime::MAX_BYTES;
use clip41::mime::MAX_TYPES;
use clip41::mime::Operation;
use clip41::mime::{
    self,
};
use config41::PermissionPolicy;
use utils41::Instant;

use crate::C1Mode;
use crate::Terminal;
use crate::TerminalEffects;
use crate::conformance::write_osc;
use crate::io::clipboard::{
    self,
};
use crate::processing::PAYLOAD_IDLE_TIMEOUT;

const MAX_PACKET: usize = 4096_usize.div_ceil(3) * 4;

#[derive(Debug, Clone)]
pub(crate) struct Reply {
    mode: C1Mode,
    id: String,
    operation: &'static str,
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
        parts: &Formats,
    ) {
        self.status(out, if self.primary { "OK:loc=primary" } else { "OK" });
        self.data(out, parts);
    }

    fn data(
        &self,
        out: &mut Vec<u8>,
        parts: &Formats,
    ) {
        for (name, data) in parts {
            let mime = STANDARD.encode(name);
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
        }
        self.status(out, "DONE");
    }
}

pub(crate) fn paste_event(
    mode: C1Mode,
    kind: ClipboardKind,
) -> Vec<u8> {
    announce(mode, kind, mime::TEXT.as_bytes(), None)
}

fn announce(
    mode: C1Mode,
    kind: ClipboardKind,
    types: &[u8],
    password: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let reply = Reply {
        mode,
        id: String::new(),
        operation: "read",
        primary: kind == ClipboardKind::Primary,
    };
    let mut status = String::from(if reply.primary {
        "OK:loc=primary"
    } else {
        "OK"
    });
    if let Some(password) = password {
        status.push_str(":pw=");
        status.push_str(password);
    }
    reply.status(&mut out, &status);
    reply.data(&mut out, &vec![(".".into(), types.into())]);
    out
}

pub(crate) struct PasteGrant {
    pub(crate) deadline: Instant,
    #[cfg(feature = "native-session")]
    kind: ClipboardKind,
    #[cfg(feature = "native-session")]
    password: String,
    #[cfg(feature = "native-session")]
    text: std::sync::Arc<[u8]>,
    #[cfg(feature = "native-session")]
    foreground: (pty_pipe41::PtyForeground, u32),
}

impl std::fmt::Debug for PasteGrant {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("PasteGrant").finish_non_exhaustive()
    }
}

#[cfg(feature = "native-session")]
impl Terminal {
    /// Announce a user paste. A fresh random nonce authorizes one read of
    /// the captured text only, even if the system clipboard changes.
    pub fn kitty_paste_event(
        &mut self,
        kind: ClipboardKind,
        formats: mime::PasteFormats,
        recipient: Option<(pty_pipe41::PtyForeground, u32)>,
        nonce: Option<[u8; 24]>,
    ) -> Vec<u8> {
        self.protocol.paste_grant = None;
        if !self.paste_events_enabled() {
            return Vec::new();
        }
        if let (Some(text), Some(foreground), Some(nonce)) = (formats.text, recipient, nonce)
            && text.len() <= MAX_BYTES
            && foreground.0.process_group() == Some(foreground.1)
        {
            // The protocol password is itself a UTF-8 string.
            let password = STANDARD.encode(STANDARD.encode(nonce));
            self.protocol.paste_grant = Some(PasteGrant {
                kind,
                foreground,
                text,
                password,
                deadline: Instant::now() + std::time::Duration::from_secs(10),
            });
        }
        announce(
            self.modes.c1_mode,
            kind,
            &formats.names,
            self.protocol
                .paste_grant
                .as_ref()
                .map(|grant| grant.password.as_str()),
        )
    }
}

#[derive(Debug)]
pub(crate) struct Transfer {
    pub(crate) deadline: Instant,
    kind: ClipboardKind,
    reply: Reply,
    encoded: usize,
    parts: Vec<(String, Vec<u8>)>,
    aliases: Vec<(String, String)>,
}

fn decode(value: &[u8]) -> Result<String, &'static str> {
    let bytes = STANDARD.decode(value).map_err(|_| "EINVAL")?;
    String::from_utf8(bytes).map_err(|_| "EINVAL")
}

impl Transfer {
    fn append(
        &mut self,
        packet: Packet<'_>,
    ) -> Result<(), &'static str> {
        let mime = decode(packet.mime.ok_or("EINVAL")?)?;
        if !mime::valid_name(&mime) {
            return Err("EINVAL");
        }
        if packet.payload.len() > MAX_PACKET {
            return Err("EFBIG");
        }
        self.deadline = Instant::now() + PAYLOAD_IDLE_TIMEOUT;
        if packet.action == b"walias" {
            for alias in decode(packet.payload)?.split_ascii_whitespace() {
                if !mime::valid_name(alias) {
                    return Err("EINVAL");
                }
                if self.aliases.len() + self.parts.len() >= MAX_TYPES {
                    return Err("EFBIG");
                }
                self.aliases.push((mime.clone(), alias.into()));
            }
            return Ok(());
        }
        self.encoded += packet.payload.len();
        // Padding is per representation, not per packet.
        if self.encoded > MAX_BYTES.div_ceil(3) * 4 + 4 * MAX_TYPES {
            return Err("EFBIG");
        }
        if !self.parts.last().is_some_and(|(last, _)| *last == mime) {
            if self.parts.len() + self.aliases.len() >= MAX_TYPES {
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

    fn finish(&mut self) -> Result<Operation, &'static str> {
        let mut parts = Formats::new();
        let mut remaining = MAX_BYTES;
        for (mime, payload) in self.parts.drain(..) {
            let bytes = STANDARD.decode(payload).map_err(|_| "EINVAL")?;
            remaining = remaining.checked_sub(bytes.len()).ok_or("EFBIG")?;
            parts.push((mime, bytes.into()));
        }
        let originals = parts.len();
        for (target, alias) in self.aliases.drain(..) {
            if parts.iter().any(|(n, _)| *n == alias) {
                return Err("EINVAL");
            }
            let (_, data) = parts[..originals]
                .iter()
                .find(|(n, _)| *n == target)
                .ok_or("EINVAL")?;
            remaining = remaining.checked_sub(data.len()).ok_or("EFBIG")?;
            parts.push((alias, data.clone()));
        }
        let operation = Operation::Write(parts);
        operation.valid().then_some(operation).ok_or("EINVAL")
    }
}

#[derive(Default)]
struct Packet<'a> {
    password: Option<&'a [u8]>,
    name: Option<&'a [u8]>,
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
            b"pw" => packet.password = Some(value),
            b"name" => packet.name = Some(value),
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
                Ok(operation) => {
                    clipboard::submit_kitty(term, effects, transfer.kind, operation, transfer.reply)
                }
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
    let reply = Reply {
        mode,
        operation,
        id: packet.id,
        primary: packet.location == b"primary",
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
            aliases: Vec::new(),
        });
        return;
    }
    let Ok(types) = decode(packet.payload) else {
        return;
    };
    let operation = if types == "." {
        Operation::List
    } else {
        let mut names = Vec::new();
        for name in types.split_ascii_whitespace() {
            if !mime::valid_name(name) {
                return;
            }
            if !names.iter().any(|n| n == name) {
                if names.len() >= MAX_TYPES {
                    return;
                }
                names.push(name.to_owned());
            }
        }
        if names.is_empty() {
            return;
        }
        Operation::Read(names)
    };
    #[cfg(feature = "native-session")]
    if let Operation::Read(names) = &operation
        && names.len() == 1
        && mime::is_text(&names[0])
        && packet
            .name
            .is_some_and(|name| decode(name).is_ok_and(|name| !name.is_empty()))
        && let Some(grant) = term.protocol.paste_grant.take_if(|grant| {
            grant.kind == kind && packet.password == Some(grant.password.as_bytes())
        })
    {
        if grant.deadline <= Instant::now()
            || grant.foreground.0.process_group() != Some(grant.foreground.1)
        {
            return reply.status(out, "EPERM");
        }
        return clipboard::submit_paste(
            term,
            effects,
            kind,
            reply,
            grant.foreground,
            vec![(names[0].clone(), grant.text)],
        );
    }
    clipboard::submit_kitty(term, effects, kind, operation, reply);
}
