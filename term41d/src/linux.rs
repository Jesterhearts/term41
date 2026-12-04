use std::io;
use std::io::Read;
use std::time::Duration;
use std::time::Instant;

use protocol41::LocalStream;
use protocol41::LocalStreamExt as _;
use protocol41::accept_hello;
use protocol41::local::LocalListener;
use protocol41::local::runtime_directory;
use protocol41::read_frame_with_limit;
use protocol41::write_frame;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HELLO_BYTES: usize = 4 * 1024;

pub(super) fn run() -> io::Result<()> {
    let mut instance_id = [0; 16];
    getrandom::fill(&mut instance_id).map_err(io::Error::other)?;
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
        if let Err(error) = reply_to_hello(&mut peer, instance_id, HANDSHAKE_TIMEOUT) {
            eprintln!("term41d handshake failed: {error}");
        }
    }
}

fn reply_to_hello(
    stream: &mut LocalStream,
    instance_id: [u8; 16],
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut reader = HandshakeReader { stream, deadline };
    if let Some(request) = read_frame_with_limit(&mut reader, MAX_HELLO_BYTES)? {
        let reply = accept_hello(request, instance_id)?;
        stream.set_send_timeout(Some(time_remaining(deadline)?))?;
        write_frame(stream, &reply)?;
    }
    Ok(())
}

struct HandshakeReader<'a> {
    stream: &'a LocalStream,
    deadline: Instant,
}

impl Read for HandshakeReader<'_> {
    fn read(
        &mut self,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        // A socket timeout is per read. Recompute it to bound the total
        // handshake even when the peer keeps sending partial data.
        self.stream
            .set_recv_timeout(Some(time_remaining(self.deadline)?))?;
        match self.stream.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Handshake timed out",
            )),
            result => result,
        }
    }
}

fn time_remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Handshake timed out",
        ));
    }
    Ok(remaining)
}
