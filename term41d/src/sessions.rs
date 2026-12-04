use std::ffi::OsString;
use std::io;
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;

use config41::Config;
use config41::PermissionPolicy;
use protocol41::Attach;
use protocol41::Attached;
use protocol41::CellMetrics;
use protocol41::Close;
use protocol41::Closed;
use protocol41::Create;
use protocol41::Created;
use protocol41::ErrorCode;
use protocol41::ProtocolError;
use protocol41::SessionId;
use protocol41::SessionList;
use protocol41::SessionSummary;
use protocol41::envelope::Body;
use terminal41::pane::CellSize;
use terminal41::pane::ChildEnvironment;
use terminal41::pane::PaneRequest;

use super::pane::Pane;

const MAX_SESSIONS: usize = 16;
const MAX_SCROLLBACK_LINES: u32 = 5_000;
const MAX_GRAPHICS_BYTES: usize = 4 * 1024 * 1024;
const INITIAL_COLS: u32 = 80;
const INITIAL_ROWS: u32 = 24;

pub(super) struct Sessions {
    instance_id: [u8; 16],
    config: Config,
    next_session_number: u64,
    next_attachment_id: u64,
    entries: Vec<Session>,
}

struct Session {
    id: SessionId,
    create_id: [u8; 16],
    pane: Pane,
    controller: Weak<()>,
}

/// The connection owns the only strong reference to its control lease.
pub(super) struct Attachment {
    pub(super) id: u64,
    session_id: SessionId,
    lease: Arc<()>,
}

impl Session {
    fn is_attached(&self) -> bool {
        self.controller.strong_count() != 0
    }

    fn summary(&self) -> SessionSummary {
        let (title, exit, reply_delivery_failed) = self.pane.status();
        SessionSummary {
            session_id: Some(self.id.clone()),
            create_id: self.create_id.to_vec(),
            title,
            exit,
            reply_delivery_failed,
            attached: self.is_attached(),
        }
    }
}

impl Sessions {
    pub(super) fn new(instance_id: [u8; 16]) -> io::Result<Self> {
        let mut config = config41::load_config()?;
        config.scrollback_lines = config.scrollback_lines.min(MAX_SCROLLBACK_LINES);
        config.limits.kitty_graphics_storage_bytes = config
            .limits
            .kitty_graphics_storage_bytes
            .min(MAX_GRAPHICS_BYTES);
        config.limits.kitty_graphics_payload_bytes = config
            .limits
            .kitty_graphics_payload_bytes
            .min(MAX_GRAPHICS_BYTES);
        config.limits.inline_graphics_decoded_bytes = config
            .limits
            .inline_graphics_decoded_bytes
            .min(MAX_GRAPHICS_BYTES);
        config.limits.inline_graphics_payload_bytes = config
            .limits
            .inline_graphics_payload_bytes
            .min(MAX_GRAPHICS_BYTES);
        // The daemon does not have desktop or approval callbacks.
        config.feature_permissions.clipboard.read = PermissionPolicy::Deny;
        config.feature_permissions.clipboard.write = PermissionPolicy::Deny;
        config.feature_permissions.kitty_graphics_files = PermissionPolicy::Deny;

        Ok(Self {
            instance_id,
            config,
            next_session_number: 1,
            next_attachment_id: 1,
            entries: Vec::new(),
        })
    }

    pub(super) fn request(
        &mut self,
        body: Option<Body>,
    ) -> Body {
        match body {
            Some(Body::Create(create)) => match self.create(create) {
                Ok(created) => Body::Created(created),
                Err(error) => Body::Error(error),
            },
            Some(Body::List(_)) => Body::SessionList(self.list()),
            Some(Body::Close(close)) => match self.close(close, None) {
                Ok(closed) => Body::Closed(closed),
                Err(error) => Body::Error(error),
            },
            _ => Body::Error(protocol_error(
                ErrorCode::InvalidRequest,
                "Expected Create, List, or Close",
            )),
        }
    }

    pub(super) fn attach(
        &mut self,
        request: Attach,
    ) -> Result<(Attached, Attachment), ProtocolError> {
        let session_id = request.session_id.ok_or_else(|| {
            protocol_error(ErrorCode::InvalidRequest, "Attach requires a session ID")
        })?;
        let session = self
            .entries
            .iter_mut()
            .find(|session| session.id == session_id)
            .ok_or_else(|| protocol_error(ErrorCode::NotFound, "Session not found"))?;
        if session.is_attached() {
            return Err(session_busy());
        }

        let id = self.next_attachment_id;
        self.next_attachment_id = id.checked_add(1).ok_or_else(|| {
            protocol_error(ErrorCode::ResourceLimit, "No attachment IDs are available")
        })?;
        let lease = Arc::new(());
        session.controller = Arc::downgrade(&lease);
        Ok((
            Attached {
                attachment_id: id,
                session: Some(session.summary()),
            },
            Attachment {
                id,
                session_id,
                lease,
            },
        ))
    }

    fn create(
        &mut self,
        request: Create,
    ) -> Result<Created, ProtocolError> {
        let create_id: [u8; 16] = request.create_id.try_into().map_err(|_| {
            protocol_error(
                ErrorCode::InvalidRequest,
                "Create requires a 16-byte create ID",
            )
        })?;
        if self
            .entries
            .iter()
            .any(|session| session.create_id == create_id)
        {
            return Err(protocol_error(
                ErrorCode::DuplicateCreate,
                "Create ID already exists",
            ));
        }
        let replacement = if self.entries.len() == MAX_SESSIONS {
            Some(
                self.entries
                    .iter()
                    .position(|session| !session.is_attached() && session.pane.is_finished())
                    .ok_or_else(|| {
                        protocol_error(
                            ErrorCode::ResourceLimit,
                            "Session limit reached and no detached, exited session can be \
                             reclaimed",
                        )
                    })?,
            )
        } else {
            None
        };
        let number = self.next_session_number;
        let next = number.checked_add(1).ok_or_else(|| {
            protocol_error(ErrorCode::ResourceLimit, "No session IDs are available")
        })?;
        let cwd = PathBuf::from(OsString::from_vec(request.cwd));
        if !cwd.is_absolute() || cwd.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(protocol_error(
                ErrorCode::InvalidRequest,
                "Create requires an absolute working directory",
            ));
        }
        if request.argv.first().is_some_and(String::is_empty)
            || request
                .argv
                .iter()
                .any(|argument| argument.as_bytes().contains(&0))
        {
            return Err(protocol_error(
                ErrorCode::InvalidRequest,
                "Invalid child arguments",
            ));
        }
        let environment = ChildEnvironment::new(request.environment.into_iter().map(|entry| {
            (
                OsString::from_vec(entry.name),
                OsString::from_vec(entry.value),
            )
        }))
        .map_err(|error| protocol_error(ErrorCode::InvalidRequest, error.to_string()))?;
        let cell_size = initial_cell_size(request.cell_metrics)?;
        let pane = Pane::spawn(
            PaneRequest {
                cols: INITIAL_COLS,
                rows: INITIAL_ROWS,
                cwd: Some(cwd),
                command: (!request.argv.is_empty()).then_some(request.argv),
                environment: Some(environment),
            },
            &self.config,
            cell_size,
        )
        .map_err(|error| protocol_error(ErrorCode::SpawnFailed, error.to_string()))?;

        let id = SessionId {
            daemon_instance_id: self.instance_id.to_vec(),
            number,
        };
        if let Some(index) = replacement {
            self.entries.remove(index);
        }
        self.next_session_number = next;
        self.entries.push(Session {
            id: id.clone(),
            create_id,
            pane,
            controller: Weak::new(),
        });
        Ok(Created {
            session_id: Some(id),
        })
    }

    pub(super) fn close(
        &mut self,
        request: Close,
        attachment: Option<&Attachment>,
    ) -> Result<Closed, ProtocolError> {
        let id = request.session_id.ok_or_else(|| {
            protocol_error(ErrorCode::InvalidRequest, "Close requires a session ID")
        })?;
        let index = self
            .entries
            .iter()
            .position(|session| session.id == id)
            .ok_or_else(|| protocol_error(ErrorCode::NotFound, "Session not found"))?;
        let session = &self.entries[index];
        if let Some(attachment) = attachment {
            if attachment.session_id != id
                || !session
                    .controller
                    .ptr_eq(&Arc::downgrade(&attachment.lease))
            {
                return Err(protocol_error(
                    ErrorCode::StaleAttachment,
                    "Connection does not control this session",
                ));
            }
        } else if session.is_attached() {
            return Err(session_busy());
        }
        session
            .pane
            .close()
            .map_err(|error| protocol_error(ErrorCode::CloseFailed, error.to_string()))?;
        self.entries.remove(index);
        Ok(Closed {
            session_id: Some(id),
        })
    }

    fn list(&self) -> SessionList {
        SessionList {
            sessions: self.entries.iter().map(Session::summary).collect(),
        }
    }
}

fn initial_cell_size(metrics: Option<CellMetrics>) -> Result<CellSize, ProtocolError> {
    let CellMetrics {
        width_px,
        height_px,
    } = metrics.unwrap_or(CellMetrics {
        width_px: 8,
        height_px: 16,
    });
    let error = || {
        protocol_error(
            ErrorCode::InvalidRequest,
            "Cell metrics must be positive and fit the initial PTY window size",
        )
    };
    let width_px = NonZeroU32::new(width_px).ok_or_else(error)?;
    let height_px = NonZeroU32::new(height_px).ok_or_else(error)?;
    let max_pixels = u32::from(u16::MAX);
    if width_px.get() > max_pixels / INITIAL_COLS || height_px.get() > max_pixels / INITIAL_ROWS {
        return Err(error());
    }
    Ok(CellSize {
        width_px,
        height_px,
    })
}

fn session_busy() -> ProtocolError {
    protocol_error(ErrorCode::Busy, "Session already has a controller")
}

pub(super) fn protocol_error(
    code: ErrorCode,
    message: impl Into<String>,
) -> ProtocolError {
    ProtocolError {
        code: code as i32,
        message: message.into(),
    }
}
