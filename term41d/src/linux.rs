use std::io;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use protocol41::Capability;
use protocol41::Detached;
use protocol41::Envelope;
use protocol41::ErrorCode;
use protocol41::LocalStream;
use protocol41::LocalStreamExt as _;
use protocol41::MAX_CONTROL_BYTES;
use protocol41::MAX_HELLO_BYTES;
use protocol41::accept_hello;
use protocol41::envelope::Body;
use protocol41::local::LocalListener;
use protocol41::local::runtime_directory;
use protocol41::local::with_deadline;
use protocol41::read_frame_with_limit;
use protocol41::write_frame_with_limit;

use super::sessions::Attachment;
use super::sessions::Sessions;
use super::sessions::protocol_error;

const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
// At most 16 of these slots can be held by idle controllers.
const MAX_CONNECTIONS: usize = 32;
const CAPABILITIES: [Capability; 2] = [Capability::SessionControl, Capability::SessionAttachment];

pub(super) fn run() -> io::Result<()> {
    let mut instance_id = [0; 16];
    getrandom::fill(&mut instance_id).map_err(io::Error::other)?;
    let sessions = Arc::new(Mutex::new(Sessions::new(instance_id)?));
    let connections = Arc::new(AtomicUsize::new(0));
    let listener = LocalListener::bind(&runtime_directory()?)?;
    eprintln!("term41d listening on {}", listener.path().display());
    loop {
        let peer = match listener.accept() {
            Ok(peer) => peer,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                eprintln!("term41d rejected connection: {error}");
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(slot) = ConnectionSlot::acquire(&connections) else {
            continue;
        };
        let sessions = sessions.clone();
        if let Err(error) = thread::Builder::new()
            .name("term41d-client".into())
            .spawn(move || {
                let _slot = slot;
                if let Err(error) = serve_connection(&peer, instance_id, &sessions) {
                    eprintln!("term41d connection failed: {error}");
                }
            })
        {
            eprintln!("term41d could not start a connection worker: {error}");
        }
    }
}

struct ConnectionSlot(Arc<AtomicUsize>);

impl ConnectionSlot {
    fn acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        if active.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(Self(active.clone()))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn serve_connection(
    stream: &LocalStream,
    instance_id: [u8; 16],
    sessions: &Mutex<Sessions>,
) -> io::Result<()> {
    let mut handshake = with_deadline(stream, Instant::now() + FRAME_TIMEOUT);
    let Some(request) = read_frame_with_limit(&mut handshake, MAX_HELLO_BYTES)? else {
        return Ok(());
    };
    let reply = accept_hello(request, instance_id, &CAPABILITIES)?;
    write_frame_with_limit(&mut handshake, &reply, MAX_HELLO_BYTES)?;

    let Some(Body::Welcome(welcome)) = reply.body else {
        return Ok(());
    };
    let control = welcome
        .capabilities
        .contains(&(Capability::SessionControl as i32));
    let attach = welcome
        .capabilities
        .contains(&(Capability::SessionAttachment as i32));
    if !control && !attach {
        return Ok(());
    }
    let mut request_stream = with_deadline(stream, Instant::now() + FRAME_TIMEOUT);
    let Some(request) = read_frame_with_limit(&mut request_stream, MAX_CONTROL_BYTES)? else {
        return Ok(());
    };
    let request_id = request_id(&request)?;
    match request.body {
        Some(Body::Attach(request)) if attach => {
            let result = sessions.lock().attach(request);
            match result {
                Ok((attached, attachment)) => {
                    write_reply(stream, request_id, Body::Attached(attached))?;
                    serve_attachment(stream, sessions, attachment)
                }
                Err(error) => write_reply(stream, request_id, Body::Error(error)),
            }
        }
        body if control => {
            let reply = sessions.lock().request(body);
            write_reply(stream, request_id, reply)
        }
        _ => write_reply(stream, request_id, invalid_request("Expected Attach")),
    }
}

fn serve_attachment(
    stream: &LocalStream,
    sessions: &Mutex<Sessions>,
    attachment: Attachment,
) -> io::Result<()> {
    while let Some(request) = read_attachment_request(stream)? {
        let request_id = request_id(&request)?;
        let reply = match request.body {
            Some(Body::Detach(detach)) if detach.attachment_id == attachment.id => {
                let detached = Detached {
                    attachment_id: attachment.id,
                };
                drop(attachment);
                return write_reply(stream, request_id, Body::Detached(detached));
            }
            Some(Body::Detach(_)) => Body::Error(protocol_error(
                ErrorCode::StaleAttachment,
                "Attachment ID does not match this connection",
            )),
            Some(Body::Close(close)) => {
                let result = sessions.lock().close(close, Some(&attachment));
                match result {
                    Ok(closed) => {
                        drop(attachment);
                        return write_reply(stream, request_id, Body::Closed(closed));
                    }
                    Err(error) => Body::Error(error),
                }
            }
            _ => invalid_request("Expected Detach or Close on the attachment connection"),
        };
        write_reply(stream, request_id, reply)?;
    }
    Ok(())
}

fn read_attachment_request(mut stream: &LocalStream) -> io::Result<Option<Envelope>> {
    // Idle attachments have no deadline. Once a frame starts, its remaining
    // bytes share one deadline, so an incomplete command releases the lease.
    stream.set_recv_timeout(None)?;
    let mut first = [0];
    if let Err(error) = stream.read_exact(&mut first) {
        return if error.kind() == io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let mut reader = first
        .as_slice()
        .chain(with_deadline(stream, Instant::now() + FRAME_TIMEOUT));
    read_frame_with_limit(&mut reader, MAX_CONTROL_BYTES)
}

fn request_id(request: &Envelope) -> io::Result<u64> {
    if request.request_id == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Control requests require a nonzero ID",
        ));
    }
    Ok(request.request_id)
}

fn invalid_request(message: &'static str) -> Body {
    Body::Error(protocol_error(ErrorCode::InvalidRequest, message))
}

fn write_reply(
    stream: &LocalStream,
    request_id: u64,
    body: Body,
) -> io::Result<()> {
    let mut reply_stream = with_deadline(stream, Instant::now() + FRAME_TIMEOUT);
    write_frame_with_limit(
        &mut reply_stream,
        &Envelope {
            request_id,
            body: Some(body),
        },
        MAX_CONTROL_BYTES,
    )
}
