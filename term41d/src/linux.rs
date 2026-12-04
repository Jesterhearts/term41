use std::io;
use std::time::Duration;
use std::time::Instant;

use protocol41::Capability;
use protocol41::LocalStream;
use protocol41::MAX_CONTROL_BYTES;
use protocol41::MAX_HELLO_BYTES;
use protocol41::accept_hello;
use protocol41::envelope::Body;
use protocol41::local::LocalListener;
use protocol41::local::runtime_directory;
use protocol41::local::with_deadline;
use protocol41::read_frame_with_limit;
use protocol41::write_frame_with_limit;

use super::sessions::Sessions;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn run() -> io::Result<()> {
    let mut instance_id = [0; 16];
    getrandom::fill(&mut instance_id).map_err(io::Error::other)?;
    let mut sessions = Sessions::new(instance_id)?;
    let listener = LocalListener::bind(&runtime_directory()?)?;
    eprintln!("term41d listening on {}", listener.path().display());
    loop {
        let mut peer = match listener.accept() {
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
        if let Err(error) = serve_connection(&mut peer, instance_id, &mut sessions) {
            eprintln!("term41d connection failed: {error}");
        }
    }
}

fn serve_connection(
    stream: &mut LocalStream,
    instance_id: [u8; 16],
    sessions: &mut Sessions,
) -> io::Result<()> {
    let mut handshake = with_deadline(stream, Instant::now() + HANDSHAKE_TIMEOUT);
    let Some(request) = read_frame_with_limit(&mut handshake, MAX_HELLO_BYTES)? else {
        return Ok(());
    };
    let reply = accept_hello(request, instance_id, &[Capability::SessionControl])?;
    let control = matches!(
        &reply.body,
        Some(Body::Welcome(welcome)) if welcome.capabilities.contains(&(Capability::SessionControl as i32))
    );
    write_frame_with_limit(&mut handshake, &reply, MAX_HELLO_BYTES)?;

    if control {
        // Each management connection carries one request after Hello.
        let mut request_stream = with_deadline(stream, Instant::now() + HANDSHAKE_TIMEOUT);
        if let Some(request) = read_frame_with_limit(&mut request_stream, MAX_CONTROL_BYTES)? {
            let reply = sessions.request(request)?;
            let mut reply_stream = with_deadline(stream, Instant::now() + HANDSHAKE_TIMEOUT);
            write_frame_with_limit(&mut reply_stream, &reply, MAX_CONTROL_BYTES)?;
        }
    }
    Ok(())
}
