use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;

use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use flate2::Decompress;
use flate2::FlushDecompress;
use flate2::Status;
use utils41::Instant;

use crate::ItermDownload;
use crate::MAX_PERMISSION_REQUESTS;
use crate::TerminalEffects;
use crate::processing::PAYLOAD_IDLE_TIMEOUT;
use crate::processing::TerminalAccess;

mod archive;

#[derive(Debug, Default)]
pub(crate) struct Transfers {
    sessions: HashMap<String, Session>,
    // Replacing the transfer state on reset invalidates detached archives.
    reset_token: Option<Arc<()>>,
}

struct ArchiveJob<'a> {
    session: Session,
    id: &'a str,
    fid: &'a str,
    quiet: u8,
    reset_token: Arc<()>,
}

#[derive(Debug)]
struct Session {
    quiet: u8,
    deadline: Instant,
    files: HashMap<String, Incoming>,
    archive: bool,
    failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Regular,
    Directory,
    HardLink,
    Symlink,
}

#[derive(Debug)]
struct Incoming {
    kind: Kind,
    complete: bool,
    deadline: Instant,
    name: String,
    expected: Option<usize>,
    encoded: usize,
    bytes: Vec<u8>,
    inflater: Option<Decompress>,
    stream_end: bool,
}

fn append_bytes(
    bytes: &mut Vec<u8>,
    chunk: &[u8],
    max: usize,
) -> Result<(), &'static str> {
    let required = bytes.len().checked_add(chunk.len()).ok_or("EFBIG")?;
    if required > max {
        return Err("EFBIG");
    }
    if required > bytes.capacity() {
        // Spare capacity also consumes the shared budget. Keep geometric
        // growth, but never reserve past the space left by sibling files.
        let target = bytes.capacity().saturating_mul(2).max(required).min(max);
        bytes.reserve_exact(target - bytes.len());
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

fn decode(value: &str) -> Result<Vec<u8>, &'static str> {
    osc41::decode_base64(value.as_bytes()).ok_or("EINVAL")
}

fn valid_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:./@-".contains(&byte))
}

#[derive(Default)]
struct Packet<'a> {
    id: Option<&'a str>,
    action: Option<&'a str>,
    file_id: Option<&'a str>,
    name: Option<&'a str>,
    kind: Option<&'a str>,
    transfer: Option<&'a str>,
    compression: Option<&'a str>,
    data: Option<&'a str>,
    size: Option<&'a str>,
    quiet: Option<&'a str>,
}

type TransferResult = Result<(&'static str, Option<usize>), &'static str>;

impl Incoming {
    fn new(
        packet: &Packet<'_>,
        limit: usize,
        deadline: Instant,
    ) -> Result<Self, &'static str> {
        let kind = match packet.kind.unwrap_or("regular") {
            "regular" => Kind::Regular,
            "directory" => Kind::Directory,
            "link" => Kind::HardLink,
            "symlink" => Kind::Symlink,
            _ => return Err("ENOTSUP"),
        };
        if !matches!(packet.transfer, None | Some("simple" | "rsync")) {
            return Err("ENOTSUP");
        }
        let inflater = match packet.compression {
            None | Some("none") => None,
            Some("zlib") => Some(Decompress::new(true)),
            _ => return Err("ENOTSUP"),
        };
        let expected = match packet.size {
            None | Some("-1") => None,
            Some(size) => Some(size.parse::<usize>().map_err(|_| "EINVAL")?),
        };
        if expected.is_some_and(|size| size > limit) {
            return Err("EFBIG");
        }
        let name =
            String::from_utf8(decode(packet.name.ok_or("EINVAL")?)?).map_err(|_| "EINVAL")?;
        if name.is_empty() || name.len() > 4096 || name.contains('\0') {
            return Err("EINVAL");
        }
        Ok(Self {
            kind,
            complete: kind == Kind::Directory,
            deadline,
            name,
            expected,
            encoded: 0,
            bytes: Vec::new(),
            inflater,
            stream_end: false,
        })
    }

    fn append(
        &mut self,
        data: &str,
        limit: usize,
        available: usize,
        last: bool,
    ) -> Result<(), &'static str> {
        self.encoded = self.encoded.checked_add(data.len()).ok_or("EFBIG")?;
        if self.encoded > limit {
            return Err("EFBIG");
        }
        let chunk = decode(data)?;
        if chunk.len() > 4096 {
            return Err("EFBIG");
        }
        let max = self.expected.unwrap_or(limit).min(limit).min(available);
        if let Some(inflater) = &mut self.inflater {
            let mut remaining = chunk.as_slice();
            let mut buffer = [0; 8192];
            while !remaining.is_empty() || (last && !self.stream_end) {
                if self.stream_end {
                    return Err("EINVAL");
                }
                let before = (inflater.total_in(), inflater.total_out());
                let status = inflater
                    .decompress(remaining, &mut buffer, FlushDecompress::None)
                    .map_err(|_| "EINVAL")?;
                let consumed = (inflater.total_in() - before.0) as usize;
                let written = (inflater.total_out() - before.1) as usize;
                self.stream_end = status == Status::StreamEnd;
                if consumed == 0 && written == 0 && !self.stream_end {
                    return Err("EINVAL");
                }
                remaining = &remaining[consumed..];
                append_bytes(&mut self.bytes, &buffer[..written], max)?;
            }
        } else {
            append_bytes(&mut self.bytes, &chunk, max)?;
        }
        if last && self.expected.is_some_and(|size| size != self.bytes.len()) {
            return Err("EINVAL");
        }
        Ok(())
    }
}

impl Transfers {
    pub(super) fn cancel_packet(
        &mut self,
        prefix: &[u8],
    ) {
        // An interrupted field may contain only part of an ID. Identify the
        // session from complete fields, or discard all sessions rather than
        // allow an incomplete download to finish.
        let id = prefix
            .iter()
            .rposition(|&byte| byte == b';')
            .and_then(|end| identifiable_session(&prefix[..end]));
        if let Some(id) = id {
            self.sessions.remove(id);
        } else {
            *self = Self::default();
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.sessions
            .values()
            .flat_map(|session| {
                std::iter::once(session.deadline).chain(
                    session
                        .files
                        .values()
                        .filter(|file| !file.complete)
                        .map(|file| file.deadline),
                )
            })
            .min()
    }

    pub(crate) fn expire(
        &mut self,
        now: Instant,
    ) {
        self.sessions.retain(|_, session| {
            let count = session.files.len();
            session
                .files
                .retain(|_, file| file.complete || file.deadline > now);
            session.failed |= session.files.len() != count;
            session.deadline > now
        });
    }

    fn apply<'a>(
        &mut self,
        payload: &'a [u8],
        limit: usize,
        mode: crate::C1Mode,
        effects: &mut TerminalEffects,
    ) -> Option<ArchiveJob<'a>> {
        let Some(
            packet @ Packet {
                id: Some(id),
                action: Some(action),
                ..
            },
        ) = parse(payload)
        else {
            if let Some(id) = identifiable_session(payload) {
                self.sessions.remove(id);
            }
            return None;
        };
        let fid = packet.file_id.unwrap_or_default();
        let now = Instant::now();
        self.expire(now);
        let deadline = now + PAYLOAD_IDLE_TIMEOUT;
        let quiet = match action {
            "send" | "receive" => match packet.quiet {
                None | Some("0") => 0,
                Some("1") => 1,
                Some("2") => 2,
                _ => return None,
            },
            _ => self.sessions.get(id)?.quiet,
        };
        let result = match action {
            "receive" => Err("EPERM"),
            "send" => self.begin_session(id, quiet, deadline),
            "finish" => return self.finish_session(id, fid),
            "cancel" => {
                self.sessions.remove(id);
                Ok(("CANCELED", None))
            }
            "file" if !fid.is_empty() => {
                let count = self
                    .sessions
                    .values()
                    .filter(|session| !session.archive)
                    .map(|session| session.files.len())
                    .sum();
                self.sessions
                    .get_mut(id)?
                    .begin_file(fid, &packet, limit, count, deadline)
            }
            "data" | "end_data" if !fid.is_empty() => {
                let available = self.available_bytes(limit, id, fid);
                self.sessions.get_mut(id)?.append_file(
                    fid,
                    packet.data.unwrap_or_default(),
                    (limit, available),
                    action == "end_data",
                    deadline,
                    effects,
                )
            }
            "status" => return None,
            _ => {
                self.sessions.remove(id);
                Err("EINVAL")
            }
        };
        if result.is_err()
            && let Some(session) = self.sessions.get_mut(id)
        {
            session.failed = true;
        }
        reply(effects, mode, quiet, id, fid, result);
        None
    }

    fn begin_session(
        &mut self,
        id: &str,
        quiet: u8,
        deadline: Instant,
    ) -> TransferResult {
        if self.sessions.len() >= MAX_PERMISSION_REQUESTS && !self.sessions.contains_key(id) {
            return Err("EBUSY");
        }
        self.sessions.insert(
            id.to_owned(),
            Session {
                quiet,
                deadline,
                files: HashMap::new(),
                archive: false,
                failed: false,
            },
        );
        Ok(("OK", None))
    }

    fn finish_session<'a>(
        &mut self,
        id: &'a str,
        fid: &'a str,
    ) -> Option<ArchiveJob<'a>> {
        let session = self.sessions.remove(id)?;
        if !session.archive {
            return None;
        }
        Some(ArchiveJob {
            quiet: session.quiet,
            session,
            id,
            fid,
            reset_token: self.reset_token.get_or_insert_with(Arc::default).clone(),
        })
    }

    fn available_bytes(
        &self,
        limit: usize,
        id: &str,
        fid: &str,
    ) -> usize {
        // Completed archive entries still consume the shared budget.
        self.sessions
            .iter()
            .fold(limit, |available, (session_id, session)| {
                session
                    .files
                    .iter()
                    .filter(|(file_id, _)| session_id != id || *file_id != fid)
                    .fold(available, |remaining, (_, file)| {
                        remaining.saturating_sub(file.bytes.capacity())
                    })
            })
    }
}

impl Session {
    fn begin_file(
        &mut self,
        fid: &str,
        packet: &Packet<'_>,
        limit: usize,
        count: usize,
        deadline: Instant,
    ) -> TransferResult {
        if self.files.remove(fid).is_some() {
            return Err("EINVAL");
        }
        if self.files.len() >= 128
            || (!self.archive
                && count >= MAX_PERMISSION_REQUESTS
                && packet.kind != Some("directory"))
        {
            return Err("EBUSY");
        }
        let file = Incoming::new(packet, limit, deadline)?;
        if matches!(file.kind, Kind::HardLink | Kind::Symlink) && !self.archive {
            return Err("ENOTSUP");
        }
        let directory = file.kind == Kind::Directory;
        self.archive |= directory;
        self.deadline = deadline;
        self.files.insert(fid.to_owned(), file);
        Ok((if directory { "OK" } else { "STARTED" }, None))
    }

    fn append_file(
        &mut self,
        fid: &str,
        data: &str,
        (limit, available): (usize, usize),
        last: bool,
        deadline: Instant,
        effects: &mut TerminalEffects,
    ) -> TransferResult {
        // A paused file can expire while its session remains active.
        let file = self.files.get_mut(fid).ok_or("ENOENT")?;
        if file.complete {
            return Err("EINVAL");
        }
        if let Err(error) = file.append(data, limit, available, last) {
            self.files.remove(fid);
            return Err(error);
        }
        let size = file.bytes.len();
        if !last {
            if !data.is_empty() {
                file.deadline = deadline;
                self.deadline = deadline;
            }
            return Ok(("PROGRESS", Some(size)));
        }
        self.deadline = deadline;
        if self.archive {
            file.complete = true;
            file.inflater = None;
        } else {
            let file = self.files.remove(fid).expect("the file is still open");
            if !effects.offer_download(ItermDownload {
                suggested_name: Some(file.name),
                bytes: file.bytes,
            }) {
                return Err("EBUSY");
            }
        }
        Ok(("OK", Some(size)))
    }
}

pub(super) fn apply(
    payload: &[u8],
    access: &mut TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
) {
    let terminal = access.terminal();
    let limit = terminal.protocol.limits.inline_graphics_payload_bytes;
    let mode = terminal.modes.c1_mode;
    let Some(ArchiveJob {
        session,
        id,
        fid,
        quiet,
        reset_token,
    }) = terminal
        .protocol
        .kitty_transfers
        .apply(payload, limit, mode, effects)
    else {
        return;
    };

    let download = access.without_lock(move || archive::build(session, limit));
    let terminal = access.terminal();
    let Some(error) = offer_archive(&terminal.protocol, &reset_token, effects, download) else {
        return;
    };
    reply(effects, mode, quiet, id, fid, Err(error));
}

fn offer_archive(
    protocol: &crate::TerminalProtocolState,
    reset_token: &Arc<()>,
    effects: &mut TerminalEffects,
    download: Result<ItermDownload, &'static str>,
) -> Option<&'static str> {
    let current = protocol.kitty_transfers.reset_token.as_ref()?;
    if !Arc::ptr_eq(current, reset_token) {
        return None;
    }
    match download {
        Ok(download) if download.bytes.len() > protocol.limits.inline_graphics_payload_bytes => {
            Some("EFBIG")
        }
        Ok(download) => (!effects.offer_download(download)).then_some("EBUSY"),
        Err(error) => Some(error),
    }
}

fn reply(
    effects: &mut TerminalEffects,
    mode: crate::C1Mode,
    quiet: u8,
    id: &str,
    fid: &str,
    result: TransferResult,
) {
    if quiet == 2 || (quiet == 1 && result.is_ok()) {
        return;
    }
    let (status, size) = result.unwrap_or_else(|error| (error, None));
    let out = &mut effects.host_bytes;
    crate::conformance::push_osc_prefix(out, mode);
    write!(out, "5113;ac=status;id={id}").expect("writing to a Vec");
    if !fid.is_empty() {
        write!(out, ";fid={fid}").expect("writing to a Vec");
    }
    write!(
        out,
        ";st={}",
        Base64Display::new(status.as_bytes(), &STANDARD)
    )
    .expect("writing to a Vec");
    if let Some(size) = size {
        write!(out, ";sz={size}").expect("writing to a Vec");
    }
    crate::conformance::push_st(out, mode);
}

fn identifiable_session(payload: &[u8]) -> Option<&str> {
    let mut ids = payload
        .split(|&byte| byte == b';')
        .filter_map(|field| field.strip_prefix(b"id="));
    let candidate = ids.next()?;
    // A malformed field can precede the ID. Inspect all ID fields so a
    // conflicting ID cannot cancel an unrelated transfer.
    if !ids.all(|id| id == candidate) {
        return None;
    }
    let id = std::str::from_utf8(candidate).ok()?;
    valid_id(id).then_some(id)
}

fn parse(payload: &[u8]) -> Option<Packet<'_>> {
    if payload.len() > osc41::MAX_KITTY_TRANSFER_PACKET_BYTES {
        return None;
    }
    let mut packet = Packet::default();
    for field in std::str::from_utf8(payload).ok()?.split(';') {
        let (key, value) = field.split_once('=')?;
        if matches!(key, "id" | "fid") && !valid_id(value) {
            return None;
        }
        let slot = match key {
            "ac" => &mut packet.action,
            "id" => &mut packet.id,
            "fid" => &mut packet.file_id,
            "n" => &mut packet.name,
            "ft" => &mut packet.kind,
            "tt" => &mut packet.transfer,
            "zip" => &mut packet.compression,
            "d" => &mut packet.data,
            "sz" => &mut packet.size,
            "q" => &mut packet.quiet,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    Some(packet)
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;

    fn send(
        term: &mut TestTerm,
        command: &str,
    ) {
        term.process(format!("\x1b]5113;id=test;ac={command}\x1b\\").as_bytes());
    }

    #[test]
    fn archive_budget_includes_member_padding_and_end_blocks() {
        // Two headers, one padded data block and two tar end blocks.
        for limit in [2559, 2560] {
            let mut t = TestTerm::new_80x24();
            t.protocol.limits.inline_graphics_payload_bytes = limit;
            for command in [
                "send;q=1",
                "file;fid=r;ft=directory;n=ZA==",
                "file;fid=x;n=ZC94",
                "end_data;fid=x;d=YQ==",
                "finish",
            ] {
                send(&mut t, command);
            }
            assert_eq!(t.take_pending_output().is_empty(), limit == 2560);
            assert_eq!(
                t.effects.iterm_downloads.first().map(|d| d.bytes.len()),
                (limit == 2560).then_some(2560)
            );
        }
    }

    #[test]
    fn detached_archives_respect_limit_changes_and_reset() {
        for reset in [false, true] {
            let mut t = TestTerm::new_80x24();
            send(&mut t, "send;q=1");
            directory(&mut t, 0, "d");
            let limit = t.protocol.limits.inline_graphics_payload_bytes;
            let mode = t.modes.c1_mode;
            let mut effects = crate::TerminalEffects::default();
            let job = t
                .protocol
                .kitty_transfers
                .apply(b"id=test;ac=finish", limit, mode, &mut effects)
                .unwrap();
            let download = super::archive::build(job.session, limit).unwrap();
            if reset {
                t.process(b"\x1bc");
            } else {
                crate::settings::set_terminal_limits(
                    &mut t.protocol,
                    crate::TerminalLimits {
                        inline_graphics_payload_bytes: download.bytes.len() - 1,
                        ..crate::TerminalLimits::default()
                    },
                );
            }
            assert_eq!(
                super::offer_archive(&t.protocol, &job.reset_token, &mut effects, Ok(download)),
                (!reset).then_some("EFBIG")
            );
            assert!(effects.iterm_downloads.is_empty());
        }
    }

    fn directory(
        t: &mut TestTerm,
        id: usize,
        name: &str,
    ) {
        use base64::Engine;
        send(
            t,
            &format!(
                "file;fid={id};ft=directory;n={}",
                super::STANDARD.encode(name)
            ),
        );
    }

    #[test]
    fn archive_member_and_path_limits_include_the_root() {
        for count in [128, 129] {
            let mut t = TestTerm::new_80x24();
            send(&mut t, "send;q=1");
            directory(&mut t, 0, "/tmp/d/");
            for index in 1..count {
                directory(&mut t, index, &format!("/tmp/d/{index}"));
            }
            send(&mut t, "finish");
            assert_eq!(t.effects.iterm_downloads.len(), usize::from(count == 128));
        }
        for length in [100, 101] {
            let mut t = TestTerm::new_80x24();
            send(&mut t, "send;q=1");
            directory(&mut t, 0, "/tmp/d");
            directory(&mut t, 1, "/tmp/d/a/");
            directory(&mut t, 2, &format!("/tmp/d/a/{}", "x".repeat(length - 4)));
            send(&mut t, "finish");
            assert_eq!(t.effects.iterm_downloads.len(), usize::from(length == 100));
        }
        let mut t = TestTerm::new_80x24();
        send(&mut t, "send;q=1");
        directory(&mut t, 0, "d");
        directory(&mut t, 1, "d/");
        send(&mut t, "finish");
        assert!(t.effects.iterm_downloads.is_empty());
        assert!(!t.take_pending_output().is_empty());
    }

    #[test]
    fn completed_archive_members_hold_budget_until_cancel() {
        let mut t = TestTerm::new_80x24();
        t.protocol.limits.inline_graphics_payload_bytes = 8;
        send(&mut t, "send;q=2");
        directory(&mut t, 0, "d");
        send(&mut t, "file;fid=x;n=ZC94");
        send(&mut t, "end_data;fid=x;d=YWJjZGVm");
        let other = b"\x1b]5113;id=other;ac=send;q=2\x07\x1b]5113;id=other;ac=file;fid=2;n=Yg==\x07\x1b]5113;id=other;ac=end_data;fid=2;d=YWJj\x07";
        t.process(other);
        assert!(t.effects.iterm_downloads.is_empty());
        send(&mut t, "cancel");
        t.process(other);
        assert_eq!(t.effects.iterm_downloads[0].bytes, b"abc");
    }

    #[test]
    fn directory_is_one_archive_and_links_stay_inside_it() {
        use std::io::Read;
        let mut term = TestTerm::new_80x24();
        for request in [
            "send;q=1",
            "file;fid=root;ft=directory;n=L3RtcC9k",
            "file;fid=a;n=L3RtcC9kL2E=",
            "file;fid=b;ft=symlink;n=L3RtcC9kL2I=",
            "file;fid=c;ft=link;n=L3RtcC9kL2M=",
            "end_data;fid=b;d=ZmlkOmE=",
            "end_data;fid=c;d=YQ==",
            "end_data;fid=a;d=YWJj",
        ] {
            send(&mut term, request);
        }
        assert!(term.effects.iterm_downloads.is_empty());
        send(&mut term, "finish");
        assert!(term.take_pending_output().is_empty());
        let download = term.effects.iterm_downloads.pop().unwrap();
        assert_eq!(download.suggested_name.as_deref(), Some("d.tar"));
        let mut archive = tar::Archive::new(download.bytes.as_slice());
        let mut entries = archive.entries().unwrap().map(Result::unwrap);
        assert!(entries.next().unwrap().header().entry_type().is_dir());
        let mut data = String::new();
        entries.next().unwrap().read_to_string(&mut data).unwrap();
        assert_eq!(data, "abc");
        for name in ["a", "d/a"] {
            assert_eq!(
                entries
                    .next()
                    .unwrap()
                    .link_name()
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                std::path::Path::new(name)
            );
        }
        assert!(entries.next().is_none());
    }

    #[test]
    fn directory_rejects_traversal_missing_data_and_external_links() {
        for (name, kind, data) in [
            ("d/../x", "regular", Some("YQ==")),
            ("d/x", "regular", None),
            ("d/x", "symlink", Some("cGF0aDovYQ==")),
        ] {
            use base64::Engine;
            let mut t = TestTerm::new_80x24();
            send(&mut t, "send;q=1");
            send(&mut t, "file;fid=r;ft=directory;n=ZA==");
            send(
                &mut t,
                &format!("file;fid=x;ft={kind};n={}", super::STANDARD.encode(name)),
            );
            if let Some(data) = data {
                send(&mut t, &format!("end_data;fid=x;d={data}"));
            }
            send(&mut t, "finish");
            assert!(!t.take_pending_output().is_empty());
            assert!(t.effects.iterm_downloads.is_empty());
        }
    }

    #[test]
    fn kitty_download_replies_and_offers_completed_files_only() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send");
        send(&mut term, "file;fid=1;n=YS50eHQ=;sz=3;mod=123");
        send(&mut term, "data;fid=1;d=YQ==");
        assert!(term.effects.iterm_downloads.is_empty());
        for byte in b"\x1b]5113;ac=end_data;fid=1;id=test;d=YmM=\x1b\\" {
            term.process(&[*byte]);
        }
        send(&mut term, "finish");
        assert_eq!(
            term.take_pending_output(),
            concat!(
                "\x1b]5113;ac=status;id=test;st=T0s=\x1b\\",
                "\x1b]5113;ac=status;id=test;fid=1;st=U1RBUlRFRA==\x1b\\",
                "\x1b]5113;ac=status;id=test;fid=1;st=UFJPR1JFU1M=;sz=1\x1b\\",
                "\x1b]5113;ac=status;id=test;fid=1;st=T0s=;sz=3\x1b\\",
            )
            .as_bytes()
        );
        let downloads = &term.effects.iterm_downloads;
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].suggested_name.as_deref(), Some("a.txt"));
        assert_eq!(downloads[0].bytes, b"abc");
    }

    #[test]
    fn kitty_download_interleaves_zlib_and_empty_files() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ;zip=zlib;sz=5");
        send(&mut term, "data;fid=1;d=eJzLSM3J");
        send(&mut term, "file;fid=2;n=Yg==;sz=0");
        send(&mut term, "end_data;fid=2");
        send(&mut term, "end_data;fid=1;d=yQcABiwCFQ==");
        assert!(term.take_pending_output().is_empty());
        assert!(term.effects.iterm_downloads[0].bytes.is_empty());
        assert_eq!(term.effects.iterm_downloads[1].bytes, b"hello");
    }

    #[test]
    fn kitty_download_rejects_uploads_and_incomplete_or_invalid_files() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "receive;q=1");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5113;ac=status;id=test;st=RVBFUk0=\x1b\\"
        );
        for (extra, data) in [
            (";ft=symlink", "YQ=="),
            (";zip=zlib", "eJzLSM3J"),
            (";sz=2", "YQ=="),
            ("", "!"),
        ] {
            send(&mut term, "send;q=1");
            send(&mut term, &format!("file;fid=1;n=YQ=={extra}"));
            send(&mut term, &format!("data;fid=1;d={data}"));
            send(&mut term, "end_data;fid=1");
            assert!(!term.take_pending_output().is_empty());
        }
        for interrupt in [
            "\x1bc",
            "\x1b]5113;ac=data\x18",
            "\x1b]5113;id=test;ac=cancel\x07",
            "\x1b]5113;id=test;ac=finish\x07",
        ] {
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=1;n=YQ==");
            term.process(interrupt.as_bytes());
            send(&mut term, "end_data;fid=1");
        }
        assert!(term.effects.iterm_downloads.is_empty());
    }

    #[test]
    fn unknown_file_reports_an_error_unless_the_session_is_silent() {
        for quiet in [0, 1, 2] {
            let mut term = TestTerm::new_80x24();
            send(&mut term, &format!("send;q={quiet}"));
            let _ = term.take_pending_output();
            send(&mut term, "end_data;fid=1");
            let reply = term.take_pending_output();
            if quiet == 2 {
                assert!(reply.is_empty());
            } else {
                assert_eq!(
                    reply,
                    b"\x1b]5113;ac=status;id=test;fid=1;st=RU5PRU5U\x1b\\"
                );
            }
        }
    }

    #[test]
    fn idle_files_expire_independently_and_late_data_cannot_complete_them() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==");
        send(&mut term, "data;fid=1;d=YQ==");
        send(&mut term, "file;fid=2;n=Yg==");
        let transfers = &mut term.inner.protocol.kitty_transfers;
        let now = utils41::Instant::now();
        transfers
            .sessions
            .get_mut("test")
            .unwrap()
            .files
            .get_mut("1")
            .unwrap()
            .deadline = now;
        assert_eq!(transfers.deadline(), Some(now));
        transfers.expire(now);
        assert_eq!(transfers.sessions["test"].files.len(), 1);
        send(&mut term, "end_data;fid=1");
        send(&mut term, "end_data;fid=2;d=Yg==");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        assert_eq!(term.effects.iterm_downloads[0].bytes, b"b");
        let transfers = &mut term.inner.protocol.kitty_transfers;
        transfers.expire(transfers.deadline().unwrap());
        assert_eq!(transfers.deadline(), None);
    }

    #[test]
    fn compressed_output_counts_against_space_reserved_by_other_files() {
        let mut term = TestTerm::new_80x24();
        term.inner.protocol.limits.inline_graphics_payload_bytes = 20;
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==");
        send(&mut term, "data;fid=1;d=YWJjZGVmZ2g=");
        send(&mut term, "data;fid=1;d=aQ==");
        // File 1 holds nine bytes and has reserved sixteen. The compressed
        // input fits its wire budget, but "hello" needs five more bytes.
        send(&mut term, "file;fid=2;n=Yg==;zip=zlib");
        send(&mut term, "end_data;fid=2;d=eJzLSM3JyQcABiwCFQ==");
        assert!(term.effects.iterm_downloads.is_empty());
        send(&mut term, "end_data;fid=1");
        send(&mut term, "file;fid=2;n=Yg==;zip=zlib");
        send(&mut term, "end_data;fid=2;d=eJzLSM3JyQcABiwCFQ==");
        assert_eq!(term.effects.iterm_downloads[1].bytes, b"hello");
    }

    #[test]
    fn concurrent_sessions_share_the_decoded_payload_limit() {
        let mut term = TestTerm::new_80x24();
        term.inner.protocol.limits.inline_graphics_payload_bytes = 8;
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==");
        send(&mut term, "data;fid=1;d=YWJjZGVm");
        term.process(
            b"\x1b]5113;id=other;ac=send;q=2\x07\x1b]5113;id=other;ac=file;fid=2;n=Yg==\x07",
        );
        term.process(b"\x1b]5113;id=other;ac=end_data;fid=2;d=YWJj\x07");
        assert!(term.effects.iterm_downloads.is_empty());
        send(&mut term, "end_data;fid=1");
        assert_eq!(term.effects.iterm_downloads[0].bytes, b"abcdef");
        term.process(b"\x1b]5113;id=other;ac=file;fid=2;n=Yg==\x07\x1b]5113;id=other;ac=end_data;fid=2;d=YWJj\x07");
        assert_eq!(term.effects.iterm_downloads[1].bytes, b"abc");
    }

    #[test]
    fn malformed_fields_cancel_only_an_identifiable_session() {
        for (malformed, cancels_test) in [
            (&b"bad;id=test;ac=data"[..], true),
            (b"ac=data;fid=!;id=test", true),
            (b"ac=data;d=\xff;id=test", true),
            (b"ac=data;d=YQ==;d=Yg==;id=test", true),
            (b"id=test;ac=data;id=test", true),
            (b"id=test;ac=data;id=other", false),
            (b"id=!;ac=data", false),
            (b"ac=data", false),
        ] {
            let mut term = TestTerm::new_80x24();
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=1;n=YQ==");
            term.process(
                b"\x1b]5113;id=other;ac=send;q=2\x07\x1b]5113;id=other;ac=file;fid=1;n=Yg==\x07",
            );
            term.process(&[b"\x1b]5113;", malformed, b"\x1b\\"].concat());
            term.process(b"\x1b]5113;id=other;ac=end_data;fid=1;d=Yg==\x07");
            send(&mut term, "end_data;fid=1;d=YQ==");
            let downloads = &term.effects.iterm_downloads;
            assert_eq!(downloads.len(), if cancels_test { 1 } else { 2 });
            assert_eq!(downloads[0].bytes, b"b");
            if !cancels_test {
                assert_eq!(downloads[1].bytes, b"a");
            }
            assert!(term.take_pending_output().is_empty());
        }
    }

    #[test]
    fn kitty_download_shares_iterm_limits_and_queue() {
        let mut term = TestTerm::new_80x24();
        term.inner.protocol.limits.inline_graphics_payload_bytes = 4;
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==");
        send(&mut term, "data;fid=1;d=YQ==");
        send(&mut term, "end_data;fid=1;d=Yg==");
        assert!(term.effects.iterm_downloads.is_empty());
        term.process(b"\x1b]1337;File=:YQ==\x07");
        for index in 1..=4 {
            send(&mut term, &format!("file;fid={index};n=Yg=="));
            send(&mut term, &format!("end_data;fid={index};d=Yg=="));
        }
        assert_eq!(term.effects.iterm_downloads.len(), 4);
        assert_eq!(term.effects.dropped_iterm_downloads, 1);
    }
}
