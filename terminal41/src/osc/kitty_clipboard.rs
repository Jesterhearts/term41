//! Kitty OSC 5522 framing and bounded assembly of MIME representations.

use std::sync::Arc;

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
use utils41::Instant;

use crate::PaneCore;
use crate::TerminalEffects;
#[cfg(feature = "native-session")]
use crate::io::clipboard::ForegroundGuard;
use crate::io::clipboard::wire::KittyReply;
#[cfg(feature = "native-session")]
use crate::io::clipboard::wire::announce;
use crate::io::clipboard::{
    self,
};
use crate::processing::PAYLOAD_IDLE_TIMEOUT;

const MAX_PACKET: usize = 4096_usize.div_ceil(3) * 4;

pub(crate) struct PasteGrant {
    pub(crate) deadline: Instant,
    #[cfg(feature = "native-session")]
    kind: ClipboardKind,
    #[cfg(feature = "native-session")]
    password: String,
    #[cfg(feature = "native-session")]
    parts: mime::Formats,
    #[cfg(feature = "native-session")]
    foreground: ForegroundGuard,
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
impl PaneCore {
    /// Announce a user paste. A fresh random nonce authorizes one read of
    /// the captured formats, even if the system clipboard changes.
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
        if let (Some(foreground), Some(nonce)) = (recipient.map(ForegroundGuard::from), nonce)
            && Operation::Write(formats.parts.clone()).valid()
            && foreground.is_current()
        {
            // The protocol password is itself a UTF-8 string.
            let password = STANDARD.encode(STANDARD.encode(nonce));
            self.protocol.paste_grant = Some(PasteGrant {
                kind,
                foreground,
                parts: formats.parts,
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

#[derive(Debug, Default)]
pub(crate) struct ClipboardTransfer {
    state: WriteState,
    instance: super::ProtocolInstance,
    revision: u64,
}

#[derive(Debug, Default)]
enum WriteState {
    #[default]
    Idle,
    Receiving(Transfer),
    Decoding {
        reply: Arc<KittyReply>,
        deadline: Instant,
    },
}

impl ClipboardTransfer {
    pub(crate) fn deadline(&self) -> Option<Instant> {
        match &self.state {
            WriteState::Idle => None,
            WriteState::Receiving(transfer) => Some(transfer.deadline),
            WriteState::Decoding { deadline, .. } => Some(*deadline),
        }
    }

    pub(crate) fn cancel(&mut self) {
        self.state = WriteState::Idle;
        self.revision += 1;
    }

    pub(super) fn revision(&self) -> super::ProtocolRevision {
        super::ProtocolRevision {
            instance: self.instance,
            revision: self.revision,
        }
    }

    pub(super) fn refresh_partial_write(
        &mut self,
        payload: &[u8],
        payload_complete: bool,
        revision: super::ProtocolRevision,
        owner: u64,
        deadline: Instant,
    ) -> bool {
        if self.revision() != revision || (!payload_complete && !payload.contains(&b';')) {
            return false;
        }
        let Some(packet) = parse_clipboard(payload).filter(Packet::is_write_part) else {
            return false;
        };
        match &mut self.state {
            WriteState::Receiving(transfer) if packet.matches_write(&transfer.reply) => {
                if transfer.partial_owner.is_some_and(|held| held != owner) {
                    self.cancel();
                    return false;
                }
                transfer.partial_owner = Some(owner);
                if packet.action == b"wdata"
                    && (!packet.payload.is_empty()
                        || (payload_complete
                            && (packet.is_write_end()
                                || (packet.mime.is_some()
                                    && !packet.repeats_empty_data(transfer.parts.last())))))
                {
                    transfer.deadline = transfer.deadline.max(deadline);
                }
                true
            }
            WriteState::Decoding { reply, .. } if packet.matches_write(reply) => {
                self.cancel();
                false
            }
            _ => false,
        }
    }

    pub(super) fn abort_partial_write(
        &mut self,
        owner: u64,
    ) {
        if matches!(&self.state, WriteState::Receiving(transfer) if transfer.partial_owner == Some(owner))
        {
            self.cancel();
        }
    }

    fn begin_part(
        &mut self,
        packet: &Packet<'_>,
        owner: Option<u64>,
        now: Instant,
        effects: &mut TerminalEffects,
    ) -> Option<Transfer> {
        let mut transfer = match std::mem::take(&mut self.state) {
            WriteState::Idle => return None,
            WriteState::Receiving(transfer) => transfer,
            WriteState::Decoding { reply, .. } => {
                self.cancel();
                reply.status(&mut effects.host_bytes, "EINVAL");
                return None;
            }
        };
        if transfer.deadline <= now {
            self.cancel();
            return None;
        }
        if !packet.matches_write(&transfer.reply)
            || transfer
                .partial_owner
                .is_some_and(|held| Some(held) != owner)
        {
            self.cancel();
            transfer.reply.status(&mut effects.host_bytes, "EINVAL");
            return None;
        }
        transfer.partial_owner = None;
        if packet.repeats_empty_data(transfer.parts.last()) {
            self.state = WriteState::Receiving(transfer);
            return None;
        }
        if !packet.is_alias() {
            transfer.deadline = transfer.deadline.max(now + PAYLOAD_IDLE_TIMEOUT);
        }
        self.state = WriteState::Decoding {
            reply: Arc::clone(&transfer.reply),
            deadline: transfer.deadline,
        };
        Some(transfer)
    }
}

#[derive(Debug)]
struct Transfer {
    pub(crate) deadline: Instant,
    partial_owner: Option<u64>,
    revision: super::ProtocolRevision,
    kind: ClipboardKind,
    reply: Arc<KittyReply>,
    remaining: usize,
    parts: Vec<Part>,
    aliases: Vec<(String, String)>,
}

struct Part {
    name: String,
    data: Vec<u8>,
    tail: Vec<u8>,
}

impl std::fmt::Debug for Part {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("Part")
            .field("name", &self.name)
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl Part {
    fn append(
        &mut self,
        payload: &[u8],
        remaining: &mut usize,
    ) -> Result<(), &'static str> {
        // The sender may split a quartet anywhere. Keep the final quartet
        // until the end so padding can only occur at the end of a format.
        self.tail.extend_from_slice(payload);
        let complete = self.tail.len().saturating_sub(1) / 4 * 4;
        if self.tail[..complete].contains(&b'=') {
            return Err("EINVAL");
        }
        *remaining = remaining.checked_sub(complete / 4 * 3).ok_or("EFBIG")?;
        STANDARD
            .decode_vec(&self.tail[..complete], &mut self.data)
            .map_err(|_| "EINVAL")?;
        self.tail.drain(..complete);
        Ok(())
    }
}

#[test]
fn split_quartets_charge_decoded_bytes_and_reject_early_padding() {
    let part = || Part {
        name: mime::TEXT.into(),
        data: Vec::new(),
        tail: Vec::new(),
    };
    let mut valid = part();
    let mut remaining = 3;
    valid.append(b"YW", &mut remaining).unwrap();
    valid.append(b"JjZA==", &mut remaining).unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(valid.data, b"abc");
    assert_eq!(valid.tail, b"ZA==");
    assert_eq!(valid.append(b"YQ==", &mut remaining), Err("EINVAL"));
    assert_eq!(part().append(b"YWJjZA==", &mut remaining), Err("EFBIG"));
}

fn decode(value: &[u8]) -> Result<String, &'static str> {
    let bytes = STANDARD.decode(value).map_err(|_| "EINVAL")?;
    String::from_utf8(bytes).map_err(|_| "EINVAL")
}

impl Transfer {
    fn decode_part(
        &mut self,
        packet: Packet<'_>,
    ) -> Result<Option<Operation>, &'static str> {
        if packet.is_write_end() {
            self.finish().map(Some)
        } else {
            self.append(packet).map(|()| None)
        }
    }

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
        if packet.is_alias() {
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
        if !self.parts.last().is_some_and(|part| part.name == mime) {
            if self.parts.len() + self.aliases.len() >= MAX_TYPES {
                return Err("EFBIG");
            }
            if self.parts.iter().any(|part| part.name == mime) {
                return Err("EINVAL");
            }
            self.parts.push(Part {
                name: mime,
                data: Vec::new(),
                tail: Vec::new(),
            });
        }
        self.parts
            .last_mut()
            .unwrap()
            .append(packet.payload, &mut self.remaining)
    }

    fn finish(&mut self) -> Result<Operation, &'static str> {
        let mut parts = Formats::new();
        let mut remaining = self.remaining;
        for mut part in self.parts.drain(..) {
            let bytes = STANDARD.decode(part.tail).map_err(|_| "EINVAL")?;
            remaining = remaining.checked_sub(bytes.len()).ok_or("EFBIG")?;
            part.data.extend(bytes);
            parts.push((part.name, part.data.into()));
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

#[derive(PartialEq)]
pub(super) struct Packet<'a> {
    password: Option<&'a [u8]>,
    #[cfg(feature = "native-session")]
    name: Option<&'a [u8]>,
    action: &'a [u8],
    mime: Option<&'a [u8]>,
    location: &'a [u8],
    id: String,
    payload: &'a [u8],
}

struct ReadRequest {
    operation: Operation,
    #[cfg(feature = "native-session")]
    has_name: bool,
}

struct ReadRevision {
    instance: super::ProtocolInstance,
    permissions: config41::ClipboardPermissions,
}

impl ReadRevision {
    fn capture(term: &PaneCore) -> Self {
        Self {
            instance: term.protocol.kitty_clipboard.instance,
            permissions: term.protocol.feature_permissions.clipboard.clone(),
        }
    }

    fn is_current(
        &self,
        term: &PaneCore,
    ) -> bool {
        self.instance == term.protocol.kitty_clipboard.instance
            && self.permissions == term.protocol.feature_permissions.clipboard
    }
}

impl Packet<'_> {
    pub(super) fn is_write(&self) -> bool {
        self.action == b"write" || self.is_write_part()
    }

    fn is_write_part(&self) -> bool {
        matches!(self.action, b"wdata" | b"walias")
    }

    fn is_alias(&self) -> bool {
        self.action == b"walias"
    }

    fn is_write_end(&self) -> bool {
        self.action == b"wdata" && self.mime.is_none() && self.payload.is_empty()
    }

    fn matches_write(
        &self,
        reply: &KittyReply,
    ) -> bool {
        self.id.is_empty() || self.id == reply.id
    }

    fn repeats_empty_data(
        &self,
        last: Option<&Part>,
    ) -> bool {
        // STANDARD accepts only canonical encodings, so an empty packet
        // for the current MIME name needs no decoding.
        self.action == b"wdata"
            && self.payload.is_empty()
            && self
                .mime
                .zip(last)
                .is_some_and(|(mime, part)| STANDARD.encode(&part.name).as_bytes() == mime)
    }

    fn read_len(&self) -> usize {
        #[cfg(feature = "native-session")]
        return self.payload.len() + self.name.map_or(0, <[u8]>::len);
        #[cfg(not(feature = "native-session"))]
        self.payload.len()
    }

    fn decode_read(&self) -> Option<ReadRequest> {
        Some(ReadRequest {
            operation: parse_read(self.payload)?,
            #[cfg(feature = "native-session")]
            has_name: self
                .name
                .is_some_and(|name| decode(name).is_ok_and(|name| !name.is_empty())),
        })
    }
}

pub(super) fn parse_clipboard(data: &[u8]) -> Option<Packet<'_>> {
    let mut fields = data.splitn(2, |&b| b == b';');
    let metadata = fields.next().unwrap_or_default();
    let payload = fields.next().unwrap_or_default();
    let mut packet = Packet {
        password: None,
        #[cfg(feature = "native-session")]
        name: None,
        action: &[],
        mime: None,
        location: &[],
        id: String::new(),
        payload,
    };
    for field in metadata.split(|&b| b == b':') {
        let Some((key, value)) = osc41::split_key_value(field) else {
            continue;
        };
        match key {
            b"pw" => packet.password = Some(value),
            #[cfg(feature = "native-session")]
            b"name" => packet.name = Some(value),
            // A PTY with echo enabled can send our replies back to us.
            b"status" => return None,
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
    Some(packet)
}

impl std::fmt::Debug for Packet<'_> {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("ClipboardPacket")
            .field("payload_bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}

fn parse_read(payload: &[u8]) -> Option<Operation> {
    let types = decode(payload).ok()?;
    if types == "." {
        return Some(Operation::List);
    }
    let mut names = Vec::new();
    for name in types.split_ascii_whitespace() {
        if !mime::valid_name(name) {
            return None;
        }
        if !names.iter().any(|n| n == name) {
            if names.len() >= MAX_TYPES {
                return None;
            }
            names.push(name.to_owned());
        }
    }
    (!names.is_empty()).then_some(Operation::Read(names))
}

fn apply_write_part(
    packet: Packet<'_>,
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    owner: Option<u64>,
) {
    let state = &mut access.pane().protocol.kitty_clipboard;
    let now = Instant::now();
    let Some(mut transfer) = state.begin_part(&packet, owner, now, effects) else {
        return;
    };
    let aliases_before = transfer.aliases.len();
    let result = access.without_lock(|| transfer.decode_part(packet));
    if result.is_ok() && transfer.aliases.len() > aliases_before {
        transfer.deadline = transfer.deadline.max(now + PAYLOAD_IDLE_TIMEOUT);
    }
    complete_write_part(access.pane(), transfer, result, effects);
}

fn complete_write_part(
    term: &mut crate::PaneCore,
    transfer: Transfer,
    result: Result<Option<Operation>, &'static str>,
    effects: &mut TerminalEffects,
) {
    let state = &mut term.protocol.kitty_clipboard;
    if transfer.revision != state.revision()
        || !matches!(&state.state, WriteState::Decoding { reply, .. } if Arc::ptr_eq(reply, &transfer.reply))
    {
        return;
    }
    if !matches!(result, Ok(None)) {
        state.cancel();
    }
    match result {
        Ok(Some(operation)) => clipboard::submit_kitty(
            &term.clipboard,
            &mut term.pending_clipboard_read,
            &term.protocol.feature_permissions.clipboard,
            effects,
            transfer.kind,
            operation,
            Arc::unwrap_or_clone(transfer.reply),
        ),
        Ok(None) => state.state = WriteState::Receiving(transfer),
        Err(status) => transfer.reply.status(&mut effects.host_bytes, status),
    }
}

#[test]
fn pending_clipboard_decode_refreshes_the_idle_deadline() {
    use crate::processing::TerminalProcessor;
    use crate::test_support::TestTerm;

    let mut term = TestTerm::new_80x24();
    term.pane.clipboard = clip41::Clipboard::in_memory();
    term.pane.protocol.feature_permissions.clipboard.write = config41::PermissionPolicy::Allow;
    term.process(b"\x1b]5522;type=write:id=clip\x07");
    let packet = parse_clipboard(b"type=wdata:mime=dGV4dC9wbGFpbg==;YWJj").unwrap();
    let state = &mut term.inner.pane.protocol.kitty_clipboard;
    let original = state.deadline().unwrap();
    let activity = original - std::time::Duration::from_secs(1);
    let mut transfer = state
        .begin_part(&packet, None, activity, &mut term.effects)
        .unwrap();
    let mut processor = TerminalProcessor::new();
    processor.expire_payloads(&mut term.inner, original);
    let refreshed = activity + PAYLOAD_IDLE_TIMEOUT;
    assert_eq!(processor.payload_deadline(&term.inner), Some(refreshed));

    let result = transfer.decode_part(packet);
    complete_write_part(&mut term.inner.pane, transfer, result, &mut term.effects);
    assert_eq!(processor.payload_deadline(&term.inner), Some(refreshed));
    term.process(b"\x1b]5522;type=wdata\x07");
    assert_eq!(
        term.take_pending_output(),
        b"\x1b]5522;type=write:status=DONE:id=clip\x1b\\"
    );
    assert_eq!(
        term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
        Some("abc")
    );
}

#[test]
fn interleaved_write_parts_fail_without_replacing_clipboard_data() {
    use config41::PermissionPolicy;

    use crate::test_support::TestTerm;

    let mut term = TestTerm::new_80x24();
    term.pane.clipboard = clip41::Clipboard::in_memory();
    term.pane
        .clipboard
        .set(ClipboardKind::Clipboard, "original");
    term.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Allow;
    term.process(b"\x1b]5522;type=write:id=clip\x07");

    let first = parse_clipboard(b"type=wdata:mime=dGV4dC9wbGFpbg==;YWJj").unwrap();
    let mut transfer = term
        .inner
        .pane
        .protocol
        .kitty_clipboard
        .begin_part(&first, None, Instant::now(), &mut term.effects)
        .unwrap();

    term.process(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;ZA==\x07");
    let result = transfer.decode_part(first);
    assert!(matches!(result, Ok(None)));
    complete_write_part(&mut term.inner.pane, transfer, result, &mut term.effects);
    term.process(b"\x1b]5522;type=wdata\x07");

    assert_eq!(
        term.take_pending_output(),
        b"\x1b]5522;type=write:status=EINVAL:id=clip\x1b\\"
    );
    assert_eq!(
        term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
        Some("original")
    );
}

pub(super) fn apply(
    mut packet: Packet<'_>,
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    owner: Option<u64>,
) {
    if packet.is_write_part() {
        return apply_write_part(packet, access, effects, owner);
    }
    let term = access.pane();
    let permissions = &term.protocol.feature_permissions.clipboard;
    let mode = term.modes.c1_mode;
    let out = &mut effects.host_bytes;
    let (operation, policy) = match packet.action {
        b"write" => {
            term.protocol.kitty_clipboard.cancel();
            term.pending_clipboard_read.cancel_kitty_write();
            ("write", permissions.write)
        }
        b"read" => ("read", permissions.read),
        _ => return,
    };
    let reply = KittyReply {
        mode,
        operation,
        id: std::mem::take(&mut packet.id),
        primary: packet.location == b"primary",
    };
    let kind = match packet.location {
        b"" | b"clipboard" => ClipboardKind::Clipboard,
        b"primary" => ClipboardKind::Primary,
        _ => return reply.status(out, "ENOSYS"),
    };
    if !clipboard::clipboard_permitted(policy, true) {
        return reply.status(out, "EPERM");
    }
    if operation == "write" {
        if packet.mime.is_some() || !packet.payload.is_empty() {
            return reply.status(out, "EINVAL");
        }
        term.protocol.kitty_clipboard.state = WriteState::Receiving(Transfer {
            deadline: Instant::now() + PAYLOAD_IDLE_TIMEOUT,
            partial_owner: None,
            revision: term.protocol.kitty_clipboard.revision(),
            kind,
            reply: Arc::new(reply),
            remaining: MAX_BYTES,
            parts: Vec::new(),
            aliases: Vec::new(),
        });
        return;
    }
    let (read, revision) = if packet.read_len() > super::OFF_LOCK_THRESHOLD {
        let revision = ReadRevision::capture(term);
        (access.without_lock(|| packet.decode_read()), Some(revision))
    } else {
        (packet.decode_read(), None)
    };
    let Some(read) = read else { return };
    apply_decoded_read(access.pane(), read, revision, packet, kind, reply, effects);
}

fn apply_decoded_read(
    term: &mut PaneCore,
    read: ReadRequest,
    revision: Option<ReadRevision>,
    packet: Packet<'_>,
    kind: ClipboardKind,
    reply: KittyReply,
    effects: &mut TerminalEffects,
) {
    if revision.is_some_and(|revision| !revision.is_current(term)) {
        return;
    }
    #[cfg(not(feature = "native-session"))]
    let _ = packet;
    let operation = read.operation;
    #[cfg(feature = "native-session")]
    if let Operation::Read(names) = &operation
        && (term.paste_scope() == mime::PasteScope::All
            || names.iter().all(|name| mime::is_text(name)))
        && read.has_name
        && let Some(grant) = term.protocol.paste_grant.as_ref().filter(|grant| {
            grant.kind == kind && packet.password == Some(grant.password.as_bytes())
        })
    {
        let out = &mut effects.host_bytes;
        if grant.deadline <= Instant::now() || !grant.foreground.is_current() {
            term.protocol.paste_grant = None;
            return reply.status(out, "EPERM");
        }
        let mut parts = mime::Formats::new();
        let mut remaining = MAX_BYTES;
        for name in names {
            let part = grant.parts.iter().find(|(n, _)| n == name).or_else(|| {
                grant
                    .parts
                    .iter()
                    .find(|(n, _)| mime::is_text(n) && mime::is_text(name))
            });
            if let Some((_, data)) = part {
                let Some(left) = remaining.checked_sub(data.len()) else {
                    return reply.status(out, "EBUSY");
                };
                remaining = left;
                parts.push((name.clone(), data.clone()));
            }
        }
        if term.pending_clipboard_read.is_full() {
            return reply.status(out, "EBUSY");
        }
        let grant = term
            .protocol
            .paste_grant
            .take()
            .expect("matched paste grant");
        return clipboard::submit_paste(
            &term.clipboard,
            &mut term.pending_clipboard_read,
            &term.protocol.feature_permissions.clipboard,
            effects,
            clipboard::PasteRead {
                kind,
                reply,
                foreground: grant.foreground,
                parts,
            },
        );
    }
    clipboard::submit_kitty(
        &term.clipboard,
        &mut term.pending_clipboard_read,
        &term.protocol.feature_permissions.clipboard,
        effects,
        kind,
        operation,
        reply,
    );
}

#[test]
fn off_lock_clipboard_read_checks_the_instance_after_decoding() {
    use config41::PermissionPolicy;

    use crate::test_support::TestTerm;

    for replace in [false, true] {
        let mut term = TestTerm::new_80x24();
        term.pane.clipboard = clip41::Clipboard::in_memory();
        term.pane
            .clipboard
            .set(ClipboardKind::Clipboard, "replacement");
        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Allow;
        term.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Allow;
        let payload = STANDARD.encode(format!("text/plain{}", " ".repeat(3300)));
        let bytes = format!("type=read;{payload}");
        let packet = parse_clipboard(bytes.as_bytes()).unwrap();
        assert!(packet.read_len() > super::OFF_LOCK_THRESHOLD);
        let revision = ReadRevision::capture(&term.pane);

        let read = packet.decode_read().unwrap();
        if replace {
            let permissions = term.pane.protocol.feature_permissions.clipboard.clone();
            term.pane.protocol = Default::default();
            term.pane.protocol.feature_permissions.clipboard = permissions;
        } else {
            term.process(b"\x1b]5522;type=write\x07");
        }
        let reply = KittyReply {
            mode: term.pane.modes.c1_mode,
            operation: "read",
            primary: false,
            id: String::new(),
        };
        apply_decoded_read(
            &mut term.inner.pane,
            read,
            Some(revision),
            packet,
            ClipboardKind::Clipboard,
            reply,
            &mut term.effects,
        );
        term.effects.encode_clipboard_replies();
        if replace {
            assert!(term.effects.host_bytes.is_empty());
        } else {
            let encoded = STANDARD.encode("replacement");
            assert!(
                term.effects
                    .host_bytes
                    .windows(encoded.len())
                    .any(|bytes| bytes == encoded.as_bytes())
            );
        }
    }
}

#[test]
fn a_partial_write_invalidates_an_off_lock_final_write() {
    use config41::PermissionPolicy;

    use crate::TerminalProcessor;
    use crate::test_support::TestTerm;

    let mut term = TestTerm::new_80x24();
    term.pane.clipboard = clip41::Clipboard::in_memory();
    term.pane
        .clipboard
        .set(ClipboardKind::Clipboard, "original");
    term.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Allow;
    term.process(b"\x1b]5522;type=write\x07\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QUFB\x07");
    let final_packet = parse_clipboard(b"type=wdata").unwrap();
    let mut transfer = term
        .inner
        .pane
        .protocol
        .kitty_clipboard
        .begin_part(&final_packet, None, Instant::now(), &mut term.effects)
        .unwrap();
    let mut other = TerminalProcessor::new();
    other.process_bytes(
        &mut term.inner,
        b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;Qk",
    );
    let result = transfer.decode_part(final_packet);
    assert!(matches!(result, Ok(Some(_))));
    complete_write_part(&mut term.inner.pane, transfer, result, &mut term.effects);
    let late = other.process_bytes(&mut term.inner, b"JC\x07\x1b]5522;type=wdata\x07");
    assert!(late.host_bytes.is_empty());
    assert!(term.take_pending_output().is_empty());
    assert_eq!(
        term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
        Some("original")
    );
}
