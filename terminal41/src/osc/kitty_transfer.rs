use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use flate2::Decompress;
use flate2::FlushDecompress;
use flate2::Status;
use utils41::Instant;

use super::ProtocolInstance;
use super::ProtocolRevision;
use crate::ItermDownload;
use crate::MAX_PERMISSION_REQUESTS;
use crate::TerminalEffects;
use crate::processing::PAYLOAD_IDLE_TIMEOUT;
use crate::processing::TerminalAccess;

mod archive;

const MAX_CHUNK_BYTES: usize = 4096;

#[derive(Debug, Default)]
pub(crate) struct Transfers {
    sessions: HashMap<String, Session>,
    partial_chunks: HashMap<u64, PartialChunkClaim>,
    instance: ProtocolInstance,
    revision: u64,
    reset_revision: u64,
    reserved_bytes: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct PartialChunkClaim {
    target: ChunkTarget<String>,
    revision: ProtocolRevision,
}

#[derive(Debug)]
enum ChunkTarget<Id> {
    Transfer,
    Session(Id),
    File { id: Id, fid: Id },
}

impl<Id> ChunkTarget<Id> {
    fn from_ids(
        id: Option<Id>,
        fid: Option<Id>,
    ) -> Self {
        match (id, fid) {
            (Some(id), Some(fid)) => Self::File { id, fid },
            (Some(id), None) => Self::Session(id),
            (None, _) => Self::Transfer,
        }
    }
}

impl ChunkTarget<&str> {
    fn into_owned(self) -> ChunkTarget<String> {
        match self {
            Self::Transfer => ChunkTarget::Transfer,
            Self::Session(id) => ChunkTarget::Session(id.to_owned()),
            Self::File { id, fid } => ChunkTarget::File {
                id: id.to_owned(),
                fid: fid.to_owned(),
            },
        }
    }
}

impl PartialChunkClaim {
    fn has_live_target(
        &self,
        sessions: &HashMap<String, Session>,
    ) -> bool {
        let revision = self.revision.revision;
        let covers_file = |file: &Incoming| file.revision <= revision;
        let covers_session = |session: &Session| session.files.values().any(covers_file);
        match &self.target {
            ChunkTarget::Transfer => sessions.values().any(covers_session),
            ChunkTarget::Session(id) => sessions.get(id).is_some_and(covers_session),
            ChunkTarget::File { id, fid } => sessions
                .get(id)
                .and_then(|session| session.files.get(fid))
                .is_some_and(covers_file),
        }
    }

    fn covers_file(
        &self,
        id: &str,
        fid: &str,
        revision: u64,
    ) -> bool {
        revision <= self.revision.revision
            && match &self.target {
                ChunkTarget::Transfer => true,
                ChunkTarget::Session(session) => session == id,
                ChunkTarget::File {
                    id: session,
                    fid: file,
                } => session == id && file == fid,
            }
    }
}

struct ArchiveJob<'a> {
    members: ArchiveMembers,
    id: &'a str,
    fid: &'a str,
    quiet: u8,
    reset_token: ProtocolRevision,
}

struct ArchiveMembers {
    session: Session,
    // Drop the member buffers before returning their reservation.
    _reservation: DownloadReservation,
}

#[derive(Debug)]
struct Session {
    revision: u64,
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
    revision: u64,
    kind: Kind,
    complete: bool,
    deadline: Instant,
    name: String,
    expected: Option<usize>,
    data: IncomingData,
    decoding: Option<Arc<()>>,
}

struct DownloadReservation {
    instance: ProtocolInstance,
    total: Arc<AtomicUsize>,
    bytes: usize,
}

impl DownloadReservation {
    fn new(
        instance: ProtocolInstance,
        total: &Arc<AtomicUsize>,
        bytes: usize,
    ) -> Self {
        total.fetch_add(bytes, Relaxed);
        Self {
            instance,
            total: Arc::clone(total),
            bytes,
        }
    }
}

impl Drop for DownloadReservation {
    fn drop(&mut self) {
        // Each handle owns a reference to the counter it charged, even if
        // the terminal has since replaced its protocol state.
        self.total.fetch_sub(self.bytes, Relaxed);
    }
}

#[derive(Debug, Default)]
struct IncomingData {
    encoded: usize,
    bytes: Vec<u8>,
    inflater: Option<Decompress>,
    stream_end: bool,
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

#[derive(Default, Debug, PartialEq)]
pub(super) struct Packet<'a> {
    id: Option<&'a str>,
    action: Option<&'a str>,
    file_id: Option<&'a str>,
    name: Option<Result<String, &'static str>>,
    kind: Option<&'a str>,
    transfer: Option<&'a str>,
    compression: Option<&'a str>,
    data: Option<&'a str>,
    size: Option<&'a str>,
    quiet: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
pub(super) enum TransferPacket<'a> {
    Valid(Packet<'a>),
    Invalid {
        id: Option<&'a str>,
        fid: Option<&'a str>,
        data: bool,
    },
}

#[derive(Clone, Copy)]
enum PacketField {
    Action,
    Id,
    FileId,
    Name,
    Kind,
    Transfer,
    Compression,
    Data,
    Size,
    Quiet,
}

impl PacketField {
    fn from_key(key: &[u8]) -> Option<Self> {
        Some(match key {
            b"ac" => Self::Action,
            b"id" => Self::Id,
            b"fid" => Self::FileId,
            b"n" => Self::Name,
            b"ft" => Self::Kind,
            b"tt" => Self::Transfer,
            b"zip" => Self::Compression,
            b"d" => Self::Data,
            b"sz" => Self::Size,
            b"q" => Self::Quiet,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
struct Chunk<'a> {
    id: &'a str,
    fid: &'a str,
    encoded: &'a str,
    last: bool,
}

impl<'a> Chunk<'a> {
    fn from_packet(packet: &TransferPacket<'a>) -> Option<Self> {
        let TransferPacket::Valid(Packet {
            id: Some(id),
            action: Some(action @ ("data" | "end_data")),
            file_id: Some(fid),
            data,
            ..
        }) = *packet
        else {
            return None;
        };
        Some(Self {
            id,
            fid,
            encoded: data.unwrap_or_default(),
            last: action == "end_data",
        })
    }

    fn makes_progress(self) -> bool {
        self.last || !self.encoded.is_empty()
    }
}

enum ChunkApplication<'a> {
    Applied(TransferResult),
    Decode(ChunkJob<'a>),
}

struct ChunkJob<'a> {
    chunk: Chunk<'a>,
    revision: Arc<()>,
    // Drop the detached buffer before returning its reservation.
    data: IncomingData,
    expected: Option<usize>,
    limit: usize,
    reservation: DownloadReservation,
    deadline: Instant,
}

type TransferResult = Result<(&'static str, Option<usize>), &'static str>;

impl Incoming {
    fn new(
        packet: &Packet<'_>,
        limit: usize,
        deadline: Instant,
        revision: u64,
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
        let name = packet
            .name
            .as_ref()
            .ok_or("EINVAL")?
            .as_ref()
            .map_err(|&error| error)?
            .clone();
        Ok(Self {
            revision,
            kind,
            complete: kind == Kind::Directory,
            deadline,
            name,
            expected,
            data: IncomingData {
                inflater,
                ..Default::default()
            },
            decoding: None,
        })
    }

    fn decode_capacity(
        &self,
        chunk: Chunk<'_>,
        available: usize,
    ) -> usize {
        let max = self.expected.unwrap_or(available).min(available);
        let capacity = self.data.bytes.capacity();
        if self.data.inflater.is_some() {
            // Zlib can expand to the remaining limit even for a small packet.
            return capacity.max(max);
        }
        // Base64 has a bounded expansion. Keep the normal geometric growth
        // policy without claiming the whole shared budget for one packet.
        let decoded = chunk.encoded.len().div_ceil(4) * 3;
        let required = self.data.bytes.len().saturating_add(decoded);
        if required <= capacity {
            capacity
        } else {
            capacity.max(capacity.saturating_mul(2).max(required).min(max))
        }
    }
}

impl IncomingData {
    fn append(
        &mut self,
        chunk: Chunk<'_>,
        expected: Option<usize>,
        limit: usize,
        available: usize,
    ) -> Result<(), &'static str> {
        self.encoded = self
            .encoded
            .checked_add(chunk.encoded.len())
            .ok_or("EFBIG")?;
        if self.encoded > limit {
            return Err("EFBIG");
        }
        let bytes = decode(chunk.encoded)?;
        if bytes.len() > MAX_CHUNK_BYTES {
            return Err("EFBIG");
        }
        let max = expected.unwrap_or(limit).min(limit).min(available);
        if let Some(inflater) = &mut self.inflater {
            let mut remaining = bytes.as_slice();
            let mut buffer = [0; 8192];
            while !remaining.is_empty() || (chunk.last && !self.stream_end) {
                if self.stream_end {
                    return Err("EINVAL");
                }
                let before = (inflater.total_in(), inflater.total_out());
                // One extra byte lets us distinguish a trailer from output
                // that exceeds the limit, even when the file buffer is full.
                let output_limit = max.saturating_sub(self.bytes.len()).saturating_add(1);
                let output = buffer.len().min(output_limit);
                let status = inflater
                    .decompress(remaining, &mut buffer[..output], FlushDecompress::None)
                    .map_err(|_| "EINVAL")?;
                let consumed = (inflater.total_in() - before.0) as usize;
                let written = (inflater.total_out() - before.1) as usize;
                self.stream_end = status == Status::StreamEnd;
                if consumed == 0 && written == 0 && !self.stream_end {
                    return Err("EINVAL");
                }
                remaining = &remaining[consumed..];
                if !utils41::append_bounded(&mut self.bytes, &buffer[..written], max) {
                    return Err("EFBIG");
                }
            }
        } else if !utils41::append_bounded(&mut self.bytes, &bytes, max) {
            return Err("EFBIG");
        }
        if chunk.last && expected.is_some_and(|size| size != self.bytes.len()) {
            return Err("EINVAL");
        }
        if self.bytes.capacity() > available {
            return Err("EFBIG");
        }
        Ok(())
    }
}

impl Transfers {
    pub(crate) fn clear(&mut self) {
        self.sessions.clear();
        self.partial_chunks.clear();
        self.revision += 1;
        self.reset_revision = self.revision;
    }

    pub(super) fn revision(&self) -> ProtocolRevision {
        ProtocolRevision {
            instance: self.instance,
            revision: self.revision,
        }
    }

    fn reset_token(&self) -> ProtocolRevision {
        ProtocolRevision {
            instance: self.instance,
            revision: self.reset_revision,
        }
    }

    pub(super) fn accepts_split_packet(
        &self,
        payload: &[u8],
        revision: ProtocolRevision,
    ) -> bool {
        if !self.accepts_revision(revision) {
            return false;
        }
        let TransferPacket::Valid(packet) = parse_transfer(payload) else {
            return true;
        };
        let fid = match packet.action {
            Some("file" | "data" | "end_data") if packet.file_id.is_some() => packet.file_id,
            Some("receive" | "send" | "finish" | "cancel" | "status") => None,
            // Malformed packets invalidate only files old enough to be
            // affected.
            _ => return true,
        };
        packet
            .id
            .is_none_or(|id| self.target_not_replaced_since(id, fid, revision.revision))
    }

    fn accepts_revision(
        &self,
        revision: ProtocolRevision,
    ) -> bool {
        self.instance == revision.instance && self.reset_revision <= revision.revision
    }

    fn target_not_replaced_since(
        &self,
        id: &str,
        fid: Option<&str>,
        revision: u64,
    ) -> bool {
        self.sessions.get(id).is_none_or(|session| {
            session.revision <= revision
                && match fid {
                    Some(fid) => session
                        .files
                        .get(fid)
                        .is_none_or(|file| file.revision <= revision),
                    None => session.files.values().all(|file| file.revision <= revision),
                }
        })
    }

    pub(super) fn cancel_packet(
        &mut self,
        prefix: &[u8],
        payload_complete: bool,
        revision: Option<ProtocolRevision>,
    ) {
        self.invalidate_target(resolve_chunk_target(prefix, payload_complete), revision);
    }

    fn invalidate_target(
        &mut self,
        target: ChunkTarget<impl AsRef<str>>,
        revision: Option<ProtocolRevision>,
    ) {
        let (id, fid) = match target {
            ChunkTarget::Transfer => return self.invalidate_files(None, revision),
            ChunkTarget::Session(id) => return self.invalidate_files(Some(id.as_ref()), revision),
            ChunkTarget::File { id, fid } => (id, fid),
        };
        let (id, fid) = (id.as_ref(), fid.as_ref());
        if let Some(revision) = revision
            && (!self.accepts_revision(revision)
                || !self.target_not_replaced_since(id, Some(fid), revision.revision))
        {
            return;
        }
        if let Some(session) = self.sessions.get_mut(id) {
            session.failed |= session.files.remove(fid).is_some();
        }
        self.prune_partial_claims();
    }

    fn invalidate_files(
        &mut self,
        id: Option<&str>,
        revision: Option<ProtocolRevision>,
    ) {
        if revision.is_some_and(|revision| !self.accepts_revision(revision)) {
            return;
        }
        let Some(revision) = revision.filter(|revision| revision.revision < self.revision) else {
            if let Some(id) = id {
                self.sessions.remove(id);
                self.prune_partial_claims();
            } else {
                self.clear();
            }
            return;
        };
        let revision = revision.revision;
        if let Some(id) = id {
            if self
                .sessions
                .get_mut(id)
                .is_some_and(|session| !session.keep_newer_files(revision))
            {
                self.sessions.remove(id);
            }
        } else {
            self.sessions
                .retain(|_, session| session.keep_newer_files(revision));
        }
        self.prune_partial_claims();
    }

    fn prune_partial_claims(&mut self) {
        let sessions = &self.sessions;
        self.partial_chunks
            .retain(|_, claim| claim.has_live_target(sessions));
    }

    pub(super) fn refresh_partial_chunk(
        &mut self,
        payload: &[u8],
        payload_complete: bool,
        revision: ProtocolRevision,
        owner: u64,
        deadline: Instant,
    ) -> bool {
        // The same packet can narrow or widen its scope as fields arrive.
        self.release_partial_chunk(owner);
        if self.sessions.is_empty() || !self.accepts_revision(revision) {
            return false;
        }
        let Some(PartialChunk {
            target,
            makes_progress,
        }) = partial_chunk(payload, payload_complete)
        else {
            return false;
        };
        if makes_progress
            && let ChunkTarget::File { id, fid } = target
            && let Some(session) = self.sessions.get_mut(id)
            && let Some(file) = session.files.get_mut(fid)
            && file.revision <= revision.revision
            && !file.complete
            && file.decoding.is_none()
            && !self
                .partial_chunks
                .values()
                .any(|claim| claim.covers_file(id, fid, file.revision))
        {
            file.deadline = file.deadline.max(deadline);
            session.deadline = session.deadline.max(deadline);
        }
        self.partial_chunks.insert(
            owner,
            PartialChunkClaim {
                target: target.into_owned(),
                revision,
            },
        );
        self.prune_partial_claims();
        self.partial_chunks.contains_key(&owner)
    }

    pub(super) fn release_partial_chunk(
        &mut self,
        owner: u64,
    ) {
        self.partial_chunks.remove(&owner);
    }

    pub(super) fn abort_partial_chunk(
        &mut self,
        owner: u64,
    ) {
        if let Some(PartialChunkClaim { target, revision }) = self.partial_chunks.remove(&owner) {
            self.invalidate_target(target, Some(revision));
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
        self.prune_partial_claims();
    }

    fn apply<'a>(
        &mut self,
        parsed: TransferPacket<'a>,
        limit: usize,
        mode: crate::C1Mode,
        effects: &mut TerminalEffects,
        revision: Option<ProtocolRevision>,
    ) -> Option<ArchiveJob<'a>> {
        let packet = match parsed {
            TransferPacket::Valid(packet) => packet,
            TransferPacket::Invalid { id, fid, data } => {
                if data {
                    self.invalidate_target(ChunkTarget::from_ids(id, fid), revision);
                } else if id.is_some() {
                    self.invalidate_files(id, revision);
                }
                return None;
            }
        };
        let (Some(id), Some(action)) = (packet.id, packet.action) else {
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
                self.prune_partial_claims();
                Ok(("CANCELED", None))
            }
            "file" if !fid.is_empty() => {
                let revision = self.revision + 1;
                let count = self
                    .sessions
                    .values()
                    .filter(|session| !session.archive)
                    .map(|session| session.files.len())
                    .sum();
                let result = self
                    .sessions
                    .get_mut(id)?
                    .begin_file(fid, &packet, limit, count, deadline, revision);
                if result.is_ok() {
                    self.revision = revision;
                } else {
                    self.prune_partial_claims();
                }
                result
            }
            "status" => return None,
            _ => {
                if revision.is_some_and(|revision| {
                    !self.accepts_revision(revision)
                        || self.sessions[id].revision > revision.revision
                }) {
                    return None;
                }
                // Invalidation marks a surviving session as failed only if it
                // lost a file.
                self.invalidate_files(Some(id), revision);
                reply(effects, mode, quiet, id, fid, Err("EINVAL"));
                return None;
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
        self.revision += 1;
        let replaced = self.sessions.insert(
            id.to_owned(),
            Session {
                revision: self.revision,
                quiet,
                deadline,
                files: HashMap::new(),
                archive: false,
                failed: false,
            },
        );
        if replaced.is_some() {
            self.prune_partial_claims();
        }
        Ok(("OK", None))
    }

    fn finish_session<'a>(
        &mut self,
        id: &'a str,
        fid: &'a str,
    ) -> Option<ArchiveJob<'a>> {
        let session = self.sessions.remove(id)?;
        self.prune_partial_claims();
        if !session.archive {
            return None;
        }
        let bytes = session
            .files
            .values()
            .map(|file| file.data.bytes.capacity())
            .sum();
        let reservation = DownloadReservation::new(self.instance, &self.reserved_bytes, bytes);
        Some(ArchiveJob {
            quiet: session.quiet,
            members: ArchiveMembers {
                session,
                _reservation: reservation,
            },
            id,
            fid,
            reset_token: self.reset_token(),
        })
    }

    fn available_bytes(
        &self,
        limit: usize,
        chunk: Chunk<'_>,
        own_reservation: usize,
    ) -> usize {
        // Detached buffers and completed archive entries still count.
        let reserved = self.reserved_bytes.load(Relaxed) - own_reservation;
        self.sessions.iter().fold(
            limit.saturating_sub(reserved),
            |available, (session_id, session)| {
                session
                    .files
                    .iter()
                    .filter(|(file_id, _)| session_id != chunk.id || *file_id != chunk.fid)
                    .fold(available, |remaining, (_, file)| {
                        remaining.saturating_sub(file.data.bytes.capacity())
                    })
            },
        )
    }
}

impl Session {
    fn keep_newer_files(
        &mut self,
        revision: u64,
    ) -> bool {
        if self.revision > revision {
            return true;
        }
        let count = self.files.len();
        self.files.retain(|_, file| file.revision > revision);
        self.failed |= self.files.len() != count;
        !self.files.is_empty()
    }

    fn begin_file(
        &mut self,
        fid: &str,
        packet: &Packet<'_>,
        limit: usize,
        count: usize,
        deadline: Instant,
        revision: u64,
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
        let file = Incoming::new(packet, limit, deadline, revision)?;
        if matches!(file.kind, Kind::HardLink | Kind::Symlink) && !self.archive {
            return Err("ENOTSUP");
        }
        let directory = file.kind == Kind::Directory;
        self.archive |= directory;
        self.deadline = self.deadline.max(deadline);
        self.files.insert(fid.to_owned(), file);
        Ok((if directory { "OK" } else { "STARTED" }, None))
    }

    fn complete_chunk(
        &mut self,
        chunk: Chunk<'_>,
        result: Result<(), &'static str>,
        deadline: Instant,
        effects: &mut TerminalEffects,
    ) -> TransferResult {
        if let Err(error) = result {
            self.files.remove(chunk.fid);
            return Err(error);
        }
        let file = self.files.get_mut(chunk.fid).expect("active file");
        let size = file.data.bytes.len();
        if !chunk.last {
            if chunk.makes_progress() {
                file.deadline = file.deadline.max(deadline);
                self.deadline = self.deadline.max(deadline);
            }
            return Ok(("PROGRESS", Some(size)));
        }
        self.deadline = self.deadline.max(deadline);
        if self.archive {
            file.complete = true;
            file.data.inflater = None;
        } else {
            let file = self.files.remove(chunk.fid).expect("completed file");
            if !effects.offer_download(ItermDownload {
                suggested_name: Some(file.name),
                bytes: file.data.bytes,
            }) {
                return Err("EBUSY");
            }
        }
        Ok(("OK", Some(size)))
    }
}

fn stage_chunk<'a>(
    transfers: &mut Transfers,
    chunk: Chunk<'a>,
    limit: usize,
    now: Instant,
    effects: &mut TerminalEffects,
) -> Option<(u8, ChunkApplication<'a>)> {
    transfers.expire(now);
    let available = transfers.available_bytes(limit, chunk, 0);
    let session = transfers.sessions.get_mut(chunk.id)?;
    let quiet = session.quiet;
    let deadline = now + PAYLOAD_IDLE_TIMEOUT;
    let result = match session.files.get_mut(chunk.fid) {
        None => Err("ENOENT"),
        Some(file) if file.complete => Err("EINVAL"),
        Some(file)
            if file.decoding.is_some()
                || transfers
                    .partial_chunks
                    .values()
                    .any(|claim| claim.covers_file(chunk.id, chunk.fid, file.revision)) =>
        {
            // A lost chunk would leave a gap even when the file has no expected
            // size.
            session.files.remove(chunk.fid);
            Err("EINVAL")
        }
        Some(file)
            if chunk.encoded.len() > super::OFF_LOCK_THRESHOLD || file.data.inflater.is_some() =>
        {
            let reserve = file.decode_capacity(chunk, available);
            if reserve > available {
                session.complete_chunk(chunk, Err("EFBIG"), deadline, effects)
            } else {
                if chunk.makes_progress() {
                    file.deadline = file.deadline.max(deadline);
                    session.deadline = session.deadline.max(deadline);
                }
                let job = ChunkJob::begin(
                    file,
                    chunk,
                    limit,
                    DownloadReservation::new(
                        transfers.instance,
                        &transfers.reserved_bytes,
                        reserve,
                    ),
                    deadline,
                );
                return Some((quiet, ChunkApplication::Decode(job)));
            }
        }
        Some(file) => {
            let result = file.data.append(chunk, file.expected, limit, available);
            session.complete_chunk(chunk, result, deadline, effects)
        }
    };
    session.failed |= result.is_err();
    if result.is_err() || (chunk.last && !session.archive) {
        transfers.prune_partial_claims();
    }
    Some((quiet, ChunkApplication::Applied(result)))
}

impl<'a> ChunkJob<'a> {
    fn begin(
        file: &mut Incoming,
        chunk: Chunk<'a>,
        limit: usize,
        reservation: DownloadReservation,
        deadline: Instant,
    ) -> Self {
        // Cancellation can remove the file while the job still owns its buffer.
        // Keep the reservation with the job until that buffer is dropped or
        // restored.
        let revision = Arc::new(());
        file.decoding = Some(revision.clone());
        Self {
            chunk,
            revision,
            expected: file.expected,
            data: std::mem::take(&mut file.data),
            limit,
            reservation,
            deadline,
        }
    }

    fn decode(&mut self) -> Result<(), &'static str> {
        self.data.append(
            self.chunk,
            self.expected,
            self.limit,
            self.reservation.bytes,
        )
    }
}

fn apply_data_chunk(
    access: &mut TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    chunk: Chunk<'_>,
) {
    let terminal = access.pane();
    let limit = terminal.protocol.limits.inline_graphics_payload_bytes;
    let mode = terminal.modes.c1_mode;
    let transfers = &mut terminal.protocol.kitty_transfers;
    let Some((quiet, application)) = stage_chunk(transfers, chunk, limit, Instant::now(), effects)
    else {
        return;
    };
    let result = match application {
        ChunkApplication::Applied(result) => result,
        ChunkApplication::Decode(mut job) => {
            let result = access.without_lock(|| job.decode());
            let protocol = &mut access.pane().protocol;
            let limit = protocol.limits.inline_graphics_payload_bytes;
            let Some(result) =
                restore_chunk(&mut protocol.kitty_transfers, job, result, limit, effects)
            else {
                return;
            };
            result
        }
    };
    reply(effects, mode, quiet, chunk.id, chunk.fid, result);
}

fn restore_chunk(
    transfers: &mut Transfers,
    job: ChunkJob<'_>,
    result: Result<(), &'static str>,
    limit: usize,
    effects: &mut TerminalEffects,
) -> Option<TransferResult> {
    if job.reservation.instance != transfers.instance {
        return None;
    }
    let chunk = job.chunk;
    let available = transfers.available_bytes(limit, chunk, job.reservation.bytes);
    let session = transfers.sessions.get_mut(chunk.id)?;
    let file = session.files.get_mut(chunk.fid)?;
    if !file
        .decoding
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &job.revision))
    {
        return None;
    }
    if transfers
        .partial_chunks
        .values()
        .any(|claim| claim.covers_file(chunk.id, chunk.fid, file.revision))
    {
        // A partial packet can claim this file while its decode runs off-lock.
        session.files.remove(chunk.fid);
        session.failed = true;
        transfers.prune_partial_claims();
        return None;
    }
    let ChunkJob {
        data,
        reservation,
        deadline,
        ..
    } = job;
    let result = result.and_then(|()| {
        if data.encoded > limit || data.bytes.capacity() > available {
            return Err("EFBIG");
        }
        file.decoding = None;
        file.data = data;
        Ok(())
    });
    let result = session.complete_chunk(chunk, result, deadline, effects);
    drop(reservation);
    session.failed |= result.is_err();
    if result.is_err() || (chunk.last && !session.archive) {
        transfers.prune_partial_claims();
    }
    Some(result)
}

pub(super) fn apply(
    parsed: TransferPacket<'_>,
    access: &mut TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    revision: Option<ProtocolRevision>,
) {
    if let Some(chunk) = Chunk::from_packet(&parsed) {
        return apply_data_chunk(access, effects, chunk);
    }
    let terminal = access.pane();
    let limit = terminal.protocol.limits.inline_graphics_payload_bytes;
    let mode = terminal.modes.c1_mode;
    let Some(ArchiveJob {
        members,
        id,
        fid,
        quiet,
        reset_token,
    }) = terminal
        .protocol
        .kitty_transfers
        .apply(parsed, limit, mode, effects, revision)
    else {
        return;
    };

    let download = access.without_lock(move || archive::build(members, limit));
    let terminal = access.pane();
    let Some(error) = offer_archive(&terminal.protocol, reset_token, effects, download) else {
        return;
    };
    reply(effects, mode, quiet, id, fid, Err(error));
}

fn offer_archive(
    protocol: &crate::TerminalProtocolState,
    reset_token: ProtocolRevision,
    effects: &mut TerminalEffects,
    download: Result<ItermDownload, &'static str>,
) -> Option<&'static str> {
    if protocol.kitty_transfers.reset_token() != reset_token {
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

fn identifiable_id<'a>(
    payload: &'a [u8],
    field_prefix: &[u8],
) -> Option<&'a str> {
    let mut ids = payload
        .split(|&byte| byte == b';')
        .filter_map(|field| field.strip_prefix(field_prefix));
    let candidate = ids.next()?;
    // Narrow cancellation only when every occurrence names the same target.
    if !ids.all(|id| id == candidate) {
        return None;
    }
    parse_id(candidate)
}

fn parse_id(bytes: &[u8]) -> Option<&str> {
    let value = std::str::from_utf8(bytes).ok()?;
    valid_id(value).then_some(value)
}

fn resolve_chunk_target(
    payload: &[u8],
    payload_complete: bool,
) -> ChunkTarget<&str> {
    // A partial or discarded payload can end in the middle of an ID.
    let fields = if payload_complete {
        payload
    } else {
        payload
            .iter()
            .rposition(|&byte| byte == b';')
            .map_or(&[][..], |end| &payload[..end])
    };
    ChunkTarget::from_ids(
        identifiable_id(fields, b"id="),
        identifiable_id(fields, b"fid="),
    )
}

struct PartialChunk<'a> {
    target: ChunkTarget<&'a str>,
    makes_progress: bool,
}

fn partial_chunk(
    payload: &[u8],
    payload_complete: bool,
) -> Option<PartialChunk<'_>> {
    let (mut is_data, mut is_end, mut has_data) = (false, false, false);
    let mut seen = 0_u16;
    let mut malformed = payload_complete && payload.ends_with(b";");
    for field in payload.split_inclusive(|&byte| byte == b';') {
        let delimited = field.strip_suffix(b";");
        let complete = payload_complete || delimited.is_some();
        let Some((key, value)) = osc41::split_key_value(delimited.unwrap_or(field)) else {
            malformed |= complete;
            continue;
        };
        let Some(field) = PacketField::from_key(key) else {
            continue;
        };
        let flag = 1 << (field as u8);
        let duplicate = seen & flag != 0;
        malformed |= duplicate;
        seen |= flag;
        match (field, complete) {
            // Data can count as activity before the whole value has arrived.
            (PacketField::Data, _) => has_data |= !value.is_empty(),
            (PacketField::Action, true) => {
                is_data |= matches!(value, b"data" | b"end_data");
                is_end |= value == b"end_data";
            }
            _ => {}
        }
    }
    if !is_data {
        return None;
    }
    let target = resolve_chunk_target(payload, payload_complete);
    let invalid_text = std::str::from_utf8(payload)
        .is_err_and(|error| payload_complete || error.error_len().is_some());
    let makes_progress = matches!(target, ChunkTarget::File { .. })
        && !malformed
        && !invalid_text
        && (has_data || (payload_complete && is_end));
    Some(PartialChunk {
        target,
        makes_progress,
    })
}

pub(super) fn parse_transfer(payload: &[u8]) -> TransferPacket<'_> {
    match parse_packet(payload) {
        Some(packet) if packet.id.is_some() && packet.action.is_some() => {
            TransferPacket::Valid(packet)
        }
        _ => {
            let data = payload
                .split(|&byte| byte == b';')
                .any(|field| matches!(field, b"ac=data" | b"ac=end_data"));
            TransferPacket::Invalid {
                id: identifiable_id(payload, b"id="),
                fid: data.then(|| identifiable_id(payload, b"fid=")).flatten(),
                data,
            }
        }
    }
}

fn parse_packet(payload: &[u8]) -> Option<Packet<'_>> {
    if payload.len() > osc41::MAX_KITTY_TRANSFER_PACKET_BYTES {
        return None;
    }
    let mut packet = Packet::default();
    let mut name = None;
    for field in std::str::from_utf8(payload).ok()?.split(';') {
        let (key, value) = field.split_once('=')?;
        if matches!(key, "id" | "fid") && !valid_id(value) {
            return None;
        }
        let slot = match PacketField::from_key(key.as_bytes()) {
            Some(PacketField::Action) => &mut packet.action,
            Some(PacketField::Id) => &mut packet.id,
            Some(PacketField::FileId) => &mut packet.file_id,
            Some(PacketField::Name) => &mut name,
            Some(PacketField::Kind) => &mut packet.kind,
            Some(PacketField::Transfer) => &mut packet.transfer,
            Some(PacketField::Compression) => &mut packet.compression,
            Some(PacketField::Data) => &mut packet.data,
            Some(PacketField::Size) => &mut packet.size,
            Some(PacketField::Quiet) => &mut packet.quiet,
            None => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    if packet.action == Some("file") {
        packet.name = name.map(parse_filename);
    }
    Some(packet)
}

fn parse_filename(encoded: &str) -> Result<String, &'static str> {
    const MAX_NAME_BYTES: usize = 4096;
    if encoded.len() > MAX_NAME_BYTES.div_ceil(3) * 4 {
        return Err("EINVAL");
    }
    let name = String::from_utf8(decode(encoded)?).map_err(|_| "EINVAL")?;
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.contains('\0') {
        return Err("EINVAL");
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use base64::Engine;

    use super::Chunk;
    use super::ChunkApplication;
    use super::Instant;
    use super::PAYLOAD_IDLE_TIMEOUT;
    use crate::test_support::TestTerm;

    fn send(
        term: &mut TestTerm,
        command: &str,
    ) {
        term.process(format!("\x1b]5113;id=test;ac={command}\x1b\\").as_bytes());
    }

    fn stage_packet<'a>(
        term: &mut TestTerm,
        payload: &'a str,
    ) -> ChunkApplication<'a> {
        stage_packet_at(term, payload, Instant::now())
    }

    fn stage_packet_at<'a>(
        term: &mut TestTerm,
        payload: &'a str,
        now: Instant,
    ) -> ChunkApplication<'a> {
        let packet = super::parse_transfer(payload.as_bytes());
        let chunk = Chunk::from_packet(&packet).unwrap();
        let limit = term.pane.protocol.limits.inline_graphics_payload_bytes;
        let (_, application) = super::stage_chunk(
            &mut term.inner.pane.protocol.kitty_transfers,
            chunk,
            limit,
            now,
            &mut term.effects,
        )
        .unwrap();
        application
    }

    #[test]
    fn a_partial_chunk_invalidates_an_off_lock_final_chunk() {
        for prefix in [
            b"\x1b]5113;id=test;ac=data;fid=f;d=Q".as_slice(),
            b"\x1b]5113;id=test;ac=data;broken;fid=f;",
            b"\x1b]5113;id=test;ac=data;broken;",
            b"\x1b]5113;ac=data;broken;",
        ] {
            let mut term = TestTerm::new_80x24();
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=f;n=YQ==");
            send(&mut term, "data;fid=f;d=QQ==");
            let end = format!("id=test;ac=end_data;fid=f;d={}", "Q0ND".repeat(1100));
            let ChunkApplication::Decode(job) = stage_packet(&mut term, &end) else {
                panic!("expected final file chunk to decode off-lock");
            };
            let mut other = crate::TerminalProcessor::new();
            other.process_bytes(&mut term.inner, prefix);
            assert_eq!(finish_decode(&mut term, job), None, "prefix {prefix:?}");
            let late = other.process_bytes(
                &mut term.inner,
                b"g==\x07\x1b]5113;id=test;ac=end_data;fid=f\x07",
            );
            assert!(late.iterm_downloads.is_empty(), "prefix {prefix:?}");
            assert!(term.effects.iterm_downloads.is_empty(), "prefix {prefix:?}");
        }
    }

    #[test]
    fn abandoned_partial_claims_are_pruned_when_their_files_expire_or_are_canceled() {
        #[derive(Clone, Copy, Debug)]
        enum Removal {
            Expire,
            CancelSession,
            CancelFile,
        }

        let prefixes = [
            b"\x1b]5113;id=test;ac=data;broken;fid=f;".as_slice(),
            b"\x1b]5113;id=test;ac=data;broken;",
            b"\x1b]5113;ac=data;broken;",
        ];
        for removal in [Removal::Expire, Removal::CancelSession, Removal::CancelFile] {
            let mut term = TestTerm::new_80x24();
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=f;n=YQ==");
            let deadline = term.pane.protocol.kitty_transfers.deadline().unwrap();
            for index in 0..100 {
                let mut processor = crate::TerminalProcessor::new();
                processor.process_bytes(&mut term.inner, prefixes[index % prefixes.len()]);
            }
            assert_eq!(term.pane.protocol.kitty_transfers.partial_chunks.len(), 100);

            match removal {
                Removal::Expire => term.pane.protocol.kitty_transfers.expire(deadline),
                Removal::CancelSession => send(&mut term, "cancel"),
                Removal::CancelFile => {
                    send(&mut term, "file;fid=new;n=Yg==");
                    term.process(b"\x1b]5113;id=test;ac=data;fid=f;\x18");
                }
            }
            assert_eq!(
                term.pane.protocol.kitty_transfers.partial_chunks.len(),
                0,
                "{removal:?}"
            );
            if matches!(removal, Removal::CancelFile) {
                send(&mut term, "end_data;fid=new;d=Qg==");
                assert_eq!(term.effects.iterm_downloads[0].bytes, b"B");
            }
        }
    }

    fn finish_decode(
        term: &mut TestTerm,
        mut job: super::ChunkJob<'_>,
    ) -> Option<super::TransferResult> {
        let result = job.decode();
        assert_eq!(result, Ok(()));
        let limit = term.pane.protocol.limits.inline_graphics_payload_bytes;
        super::restore_chunk(
            &mut term.inner.pane.protocol.kitty_transfers,
            job,
            result,
            limit,
            &mut term.effects,
        )
    }

    #[test]
    fn detached_decodes_share_the_download_budget_and_release_it() {
        const LIMIT: usize = 24;
        const FIFTEEN_BYTES: &str = "id=test;ac=end_data;fid=1;d=eJxzdEQBAB6HA9A=";
        const TWELVE_BYTES: &str = "id=test;ac=end_data;fid=2;d=eJxzdEQAABPaAw0=";
        for replacement in ["keep", "cancel", "reset"] {
            let cancel = replacement != "keep";
            let mut term = TestTerm::new_80x24();
            term.pane.protocol.limits.inline_graphics_payload_bytes = LIMIT;
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=1;n=YQ==;zip=zlib;sz=15");
            let ChunkApplication::Decode(mut first) = stage_packet(&mut term, FIFTEEN_BYTES) else {
                panic!("expected the first file to decode off-lock");
            };
            assert_eq!(first.decode(), Ok(()));
            assert_eq!(first.data.bytes.len(), 15);
            match replacement {
                "cancel" => send(&mut term, "cancel"),
                "reset" => term.process(b"\x1bc"),
                _ => {}
            }
            if cancel {
                send(&mut term, "send;q=2");
            }
            send(&mut term, "file;fid=2;n=Yg==;zip=zlib;sz=12");
            let ChunkApplication::Decode(mut second) = stage_packet(&mut term, TWELVE_BYTES) else {
                panic!("expected the second file to decode off-lock");
            };
            let result = second.decode();
            assert_eq!(result, Err("EFBIG"));
            assert!(first.data.bytes.capacity() + second.data.bytes.capacity() <= LIMIT);
            let transfers = &mut term.inner.pane.protocol.kitty_transfers;
            assert_eq!(
                super::restore_chunk(transfers, second, result, LIMIT, &mut term.effects),
                Some(Err("EFBIG"))
            );
            assert_eq!(transfers.reserved_bytes.load(super::Relaxed), 15);
            assert_eq!(
                super::restore_chunk(transfers, first, Ok(()), LIMIT, &mut term.effects),
                (!cancel).then_some(Ok(("OK", Some(15))))
            );
            assert_eq!(transfers.reserved_bytes.load(super::Relaxed), 0);

            send(&mut term, "file;fid=2;n=Yg==;zip=zlib;sz=12");
            send(&mut term, "end_data;fid=2;d=eJxzdEQAABPaAw0=");
            assert_eq!(
                term.effects.iterm_downloads.len(),
                if cancel { 1 } else { 2 }
            );
            assert_eq!(
                term.effects.iterm_downloads.last().unwrap().bytes,
                b"AAAAAAAAAAAA"
            );
        }
    }

    #[test]
    fn replacing_protocol_state_rejects_a_detached_decode() {
        const OLD: &str = "id=test;ac=end_data;fid=1;d=eJxzdEQBAB6HA9A=";
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==;zip=zlib;sz=15");
        let ChunkApplication::Decode(job) = stage_packet(&mut term, OLD) else {
            panic!("expected the file to decode off-lock");
        };

        term.pane.protocol = Default::default();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==");
        assert_eq!(finish_decode(&mut term, job), None);
        assert!(term.effects.iterm_downloads.is_empty());
        send(&mut term, "end_data;fid=1;d=Qg==");
        assert_eq!(term.effects.iterm_downloads[0].bytes, b"B");
    }

    #[test]
    fn empty_compressed_chunks_do_not_extend_idle_expiration() {
        const EMPTY: &str = "id=test;ac=data;fid=1;d=";
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==;zip=zlib;sz=15");
        send(&mut term, "data;fid=1;d=eJxzdEQBAB6HA9A=");
        let original = term.pane.protocol.kitty_transfers.deadline().unwrap();
        for seconds_left in [3, 2, 1] {
            let now = original - std::time::Duration::from_secs(seconds_left);
            let ChunkApplication::Decode(job) = stage_packet_at(&mut term, EMPTY, now) else {
                panic!("expected the compressed chunk to decode off-lock");
            };
            assert_eq!(
                term.pane.protocol.kitty_transfers.deadline(),
                Some(original)
            );
            assert_eq!(
                finish_decode(&mut term, job),
                Some(Ok(("PROGRESS", Some(15))))
            );
            assert_eq!(
                term.pane.protocol.kitty_transfers.deadline(),
                Some(original)
            );
        }
        term.pane.protocol.kitty_transfers.expire(original);
        assert_eq!(term.pane.protocol.kitty_transfers.deadline(), None);
        send(&mut term, "end_data;fid=1");
        assert!(term.effects.iterm_downloads.is_empty());
    }

    #[test]
    fn continuing_a_file_returns_unused_decode_capacity_to_the_shared_budget() {
        let mut term = TestTerm::new_80x24();
        term.pane.protocol.limits.inline_graphics_payload_bytes = 24;
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==;zip=zlib");
        let ChunkApplication::Decode(job) =
            stage_packet(&mut term, "id=test;ac=data;fid=1;d=eJzLSM3JyQcABiwCFQ==")
        else {
            panic!("expected zlib to decode off-lock");
        };
        assert_eq!(job.reservation.bytes, 24);
        assert_eq!(
            finish_decode(&mut term, job),
            Some(Ok(("PROGRESS", Some(5))))
        );

        send(&mut term, "file;fid=2;n=Yg==;zip=zlib;sz=15");
        send(&mut term, "end_data;fid=2;d=eJxzdEQBAB6HA9A=");
        send(&mut term, "end_data;fid=1");
        assert_eq!(term.effects.iterm_downloads.len(), 2);
        assert_eq!(term.effects.iterm_downloads[0].bytes, b"AAAAAAAAAAAAAAA");
        assert_eq!(term.effects.iterm_downloads[1].bytes, b"hello");
    }

    #[test]
    fn pending_file_activity_refreshes_deadlines_and_old_results_keep_newer_deadlines() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==;zip=zlib;sz=5");
        send(&mut term, "file;fid=2;n=Yg==;zip=zlib;sz=5");
        let original = term.pane.protocol.kitty_transfers.deadline().unwrap();
        let first_seen = original - std::time::Duration::from_secs(2);
        let second_seen = original - std::time::Duration::from_secs(1);
        let ChunkApplication::Decode(first) = stage_packet_at(
            &mut term,
            "id=test;ac=data;fid=1;d=eJzLSM3JyQcABiwCFQ==",
            first_seen,
        ) else {
            panic!("expected the first file to decode off-lock");
        };
        let ChunkApplication::Decode(second) = stage_packet_at(
            &mut term,
            "id=test;ac=end_data;fid=2;d=eJzLSM3JyQcABiwCFQ==",
            second_seen,
        ) else {
            panic!("expected the second file to decode off-lock");
        };

        term.pane.protocol.kitty_transfers.expire(original);
        assert_eq!(finish_decode(&mut term, second), Some(Ok(("OK", Some(5)))));
        assert_eq!(
            finish_decode(&mut term, first),
            Some(Ok(("PROGRESS", Some(5))))
        );
        let session = &term.pane.protocol.kitty_transfers.sessions["test"];
        assert_eq!(session.deadline, second_seen + PAYLOAD_IDLE_TIMEOUT);
        assert_eq!(
            session.files["1"].deadline,
            first_seen + PAYLOAD_IDLE_TIMEOUT
        );
    }

    #[test]
    fn pending_decode_cannot_write_to_reused_transfer_or_file_ids() {
        let large = super::STANDARD.encode(vec![b'A'; 4096]);
        for (compression, data) in [("", large.as_str()), (";zip=zlib", "eJzLSM3JyQcABiwCFQ==")] {
            for replacement in ["cancel", "reset", "file"] {
                let mut term = TestTerm::new_80x24();
                send(&mut term, "send;q=2");
                send(&mut term, &format!("file;fid=1;n=b2xk{compression}"));
                let packet = format!("id=test;ac=end_data;fid=1;d={data}");
                let ChunkApplication::Decode(job) = stage_packet(&mut term, &packet) else {
                    panic!("expected the packet to wait for off-lock decoding");
                };

                match replacement {
                    "cancel" => send(&mut term, "cancel"),
                    "reset" => term.process(b"\x1bc"),
                    _ => send(&mut term, "file;fid=1;n=bmV3"),
                }
                if replacement != "file" {
                    send(&mut term, "send;q=2");
                }
                send(&mut term, "file;fid=1;n=bmV3");

                assert_eq!(finish_decode(&mut term, job), None);
                assert!(term.effects.iterm_downloads.is_empty());
                send(&mut term, "end_data;fid=1;d=Qg==");
                let [download] = term.effects.iterm_downloads.as_slice() else {
                    panic!("expected only the replacement file");
                };
                assert_eq!(download.suggested_name.as_deref(), Some("new"));
                assert_eq!(download.bytes, b"B");
            }
        }
    }

    #[test]
    fn interleaved_chunk_aborts_file_before_a_gapped_download_can_finish() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=1");
        send(&mut term, "file;fid=1;n=YQ==");
        let data = super::STANDARD.encode(vec![b'A'; 4096]);
        let packet = format!("id=test;ac=data;fid=1;d={data}");
        let ChunkApplication::Decode(job) = stage_packet(&mut term, &packet) else {
            panic!("expected A to wait for off-lock decoding");
        };

        send(&mut term, "data;fid=1;d=Qg==");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5113;ac=status;id=test;fid=1;st=RUlOVkFM\x1b\\"
        );
        assert_eq!(finish_decode(&mut term, job), None);
        send(&mut term, "end_data;fid=1;d=Qw==");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5113;ac=status;id=test;fid=1;st=RU5PRU5U\x1b\\"
        );
        assert!(term.effects.iterm_downloads.is_empty());
    }

    #[test]
    fn uncompressed_chunks_at_or_below_the_threshold_apply_in_lock() {
        for size in [16, 512, 3072] {
            let mut term = TestTerm::new_80x24();
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=1;n=YQ==");
            let bytes = vec![b'A'; size];
            let data = super::STANDARD.encode(&bytes);
            let packet = format!("id=test;ac=data;fid=1;d={data}");
            assert!(matches!(
                stage_packet(&mut term, &packet),
                ChunkApplication::Applied(Ok(("PROGRESS", Some(written)))) if written == size
            ));
            send(&mut term, "end_data;fid=1;d=Qg==");
            assert_eq!(
                term.effects.iterm_downloads[0].bytes,
                [bytes, vec![b'B']].concat()
            );
        }
    }

    #[test]
    fn archive_budget_includes_member_padding_and_end_blocks() {
        // Two headers, one padded data block and two tar end blocks.
        for limit in [2559, 2560] {
            let mut t = TestTerm::new_80x24();
            t.pane.protocol.limits.inline_graphics_payload_bytes = limit;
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
            let limit = t.pane.protocol.limits.inline_graphics_payload_bytes;
            let mode = t.pane.modes.c1_mode;
            let mut effects = crate::TerminalEffects::default();
            let job = t
                .pane
                .protocol
                .kitty_transfers
                .apply(
                    super::parse_transfer(b"id=test;ac=finish"),
                    limit,
                    mode,
                    &mut effects,
                    None,
                )
                .unwrap();
            let download = super::archive::build(job.members, limit).unwrap();
            if reset {
                t.process(b"\x1bc");
            } else {
                crate::settings::set_terminal_limits(
                    &mut t.pane.protocol,
                    crate::TerminalLimits {
                        inline_graphics_payload_bytes: download.bytes.len() - 1,
                        ..crate::TerminalLimits::default()
                    },
                );
            }
            assert_eq!(
                super::offer_archive(
                    &t.pane.protocol,
                    job.reset_token,
                    &mut effects,
                    Ok(download)
                ),
                (!reset).then_some("EFBIG")
            );
            assert!(effects.iterm_downloads.is_empty());
        }
    }

    #[test]
    fn detached_archive_members_share_the_download_budget_until_released() {
        const LIMIT: usize = 4096;
        for build in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.pane.protocol.limits.inline_graphics_payload_bytes = LIMIT;
            send(&mut term, "send;q=2");
            directory(&mut term, 0, "d");
            send(&mut term, "file;fid=1;n=ZC9h;sz=2000");
            let member = super::STANDARD.encode(vec![b'A'; 2000]);
            send(&mut term, &format!("end_data;fid=1;d={member}"));
            let mode = term.pane.modes.c1_mode;
            let job = term
                .pane
                .protocol
                .kitty_transfers
                .apply(
                    super::parse_transfer(b"id=test;ac=finish"),
                    LIMIT,
                    mode,
                    &mut crate::TerminalEffects::default(),
                    None,
                )
                .unwrap();

            send(&mut term, "send;q=1");
            send(&mut term, "file;fid=2;n=Yg==;sz=2300");
            let other = super::STANDARD.encode(vec![b'B'; 2300]);
            send(&mut term, &format!("data;fid=2;d={other}"));
            assert_eq!(
                term.take_pending_output(),
                b"\x1b]5113;ac=status;id=test;fid=2;st=RUZCSUc=\x1b\\"
            );

            if build {
                let download = super::archive::build(job.members, LIMIT).unwrap();
                assert_eq!(download.bytes.len(), LIMIT);
            } else {
                drop(job);
            }
            send(&mut term, "file;fid=2;n=Yg==;sz=2300");
            send(&mut term, &format!("data;fid=2;d={other}"));
            send(&mut term, "end_data;fid=2");
            assert_eq!(term.effects.iterm_downloads.len(), 1);
            assert_eq!(term.effects.iterm_downloads[0].bytes, vec![b'B'; 2300]);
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
        t.pane.protocol.limits.inline_graphics_payload_bytes = 8;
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
        let transfers = &mut term.inner.pane.protocol.kitty_transfers;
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
        let transfers = &mut term.inner.pane.protocol.kitty_transfers;
        transfers.expire(transfers.deadline().unwrap());
        assert_eq!(transfers.deadline(), None);
    }

    #[test]
    fn compressed_output_counts_against_space_reserved_by_other_files() {
        let mut term = TestTerm::new_80x24();
        term.inner
            .pane
            .protocol
            .limits
            .inline_graphics_payload_bytes = 20;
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
        term.inner
            .pane
            .protocol
            .limits
            .inline_graphics_payload_bytes = 8;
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
    fn malformed_fields_cancel_all_sessions_when_the_target_is_unknown() {
        for (malformed, remaining_bytes) in [
            (&b"bad;id=test;ac=data"[..], &b"b"[..]),
            (b"ac=data;fid=!;id=test", b"b"),
            (b"ac=data;d=\xff;id=test", b"b"),
            (b"ac=data;d=YQ==;d=Yg==;id=test", b"b"),
            (b"id=test;ac=data;id=test", b"b"),
            (b"id=test;ac=data;id=other", b""),
            (b"id=!;ac=data", b""),
            (b"ac=data", b""),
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
            let downloads: Vec<_> = term
                .effects
                .iterm_downloads
                .iter()
                .flat_map(|download| download.bytes.iter().copied())
                .collect();
            assert_eq!(downloads, remaining_bytes, "packet {malformed:?}");
            assert!(term.take_pending_output().is_empty());
        }
    }

    #[test]
    fn kitty_download_shares_iterm_limits_and_queue() {
        let mut term = TestTerm::new_80x24();
        term.inner
            .pane
            .protocol
            .limits
            .inline_graphics_payload_bytes = 4;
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
