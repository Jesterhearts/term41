//! Elect one window host and forward launches to it.

#[cfg(windows)]
mod windows;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
#[cfg(unix)]
use std::hash::Hash;
#[cfg(unix)]
use std::hash::Hasher;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::Ipv4Addr;
use std::net::Shutdown;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

const RETRY_INTERVAL: Duration = Duration::from_millis(25);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const PROOF_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const ELECTION_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(55);
const TOKEN_BYTES: usize = 16;
const MAX_CONNECTIONS: usize = 128;
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Launch {
    pub(crate) cwd: Option<OsString>,
    pub(crate) command: Option<Vec<OsString>>,
    pub(crate) environment: Vec<(OsString, OsString)>,
    #[serde(default)]
    pub(crate) umask: Option<u16>,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum LaunchReply {
    Opened,
    Failed(String),
    PossiblyStarted(String),
    Retry,
}

pub(crate) enum Election {
    Master(Master),
    Independent,
    Forwarded,
}

pub(crate) struct Master {
    endpoint_path: PathBuf,
    // All contenders must open the same file, even across master generations.
    _lock: File,
    _dir: PrivateDir,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct LaunchId {
    sequence: u64,
    pub(crate) deadline: Instant,
}

#[cfg(test)]
impl LaunchId {
    pub(crate) fn with_deadline(deadline: Instant) -> Self {
        Self {
            sequence: 0,
            deadline,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchStage {
    Queued,
    Preparing,
    Configuring,
    StartingSession,
    Presenting,
}

impl LaunchStage {
    fn timeout(self) -> LaunchReply {
        match self {
            Self::Queued | Self::Preparing | Self::Configuring => LaunchReply::Failed(
                "Timed out preparing the window before starting the command".into(),
            ),
            Self::StartingSession => {
                LaunchReply::PossiblyStarted("Timed out during session setup".into())
            }
            Self::Presenting => {
                LaunchReply::PossiblyStarted("Timed out waiting for the first frame".into())
            }
        }
    }
}

struct PendingLaunch {
    stage: LaunchStage,
    reply: mpsc::SyncSender<LaunchReply>,
}

struct Admission {
    closed: bool,
    next_id: u64,
    launch_timeout: Duration,
    pending: HashMap<LaunchId, PendingLaunch>,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            closed: false,
            next_id: 0,
            launch_timeout: LAUNCH_TIMEOUT,
            pending: HashMap::new(),
        }
    }
}

impl Admission {
    fn complete(
        &mut self,
        id: LaunchId,
        reply: Option<LaunchReply>,
        now: Instant,
    ) {
        let expired = now >= id.deadline;
        if (expired || reply.is_some())
            && let Some(pending) = self.pending.remove(&id)
        {
            let reply = if expired {
                pending.stage.timeout()
            } else {
                reply.unwrap()
            };
            let _ = pending.reply.send(reply);
        }
    }

    fn advance(
        &mut self,
        id: LaunchId,
        from: LaunchStage,
        to: LaunchStage,
        now: Instant,
    ) -> bool {
        self.complete(id, None, now);
        let Some(pending) = self
            .pending
            .get_mut(&id)
            .filter(|pending| pending.stage == from)
        else {
            return false;
        };
        pending.stage = to;
        true
    }
}

pub(crate) struct Server {
    shutdown: mio::Waker,
    admission: Arc<Mutex<Admission>>,
    worker: Option<thread::JoinHandle<()>>,
}

struct ClientWorker {
    thread: thread::JoinHandle<()>,
    unverified: Weak<Mutex<Option<TcpStream>>>,
}

fn unconfirmed_launch_message(error: impl std::fmt::Display) -> String {
    format!("The requested process may have run. Check its effects before retrying: {error}")
}

#[cfg(any(windows, test))]
fn windows_forwarding_scope(
    eligible: impl FnOnce() -> io::Result<bool>,
    scope: impl FnOnce() -> io::Result<String>,
) -> Option<String> {
    match eligible().and_then(|eligible| eligible.then(scope).transpose()) {
        Ok(scope) => scope,
        Err(error) => {
            warn!("Starting without launch forwarding: {error}");
            None
        }
    }
}

#[cfg(test)]
#[test]
fn windows_scope_lookup_failures_fall_back_to_independent_launch() {
    let failed = || Err(io::Error::other("lookup failed"));
    assert!(
        windows_forwarding_scope(failed, || panic!("scope lookup after token failure")).is_none()
    );
    assert!(
        windows_forwarding_scope(
            || Ok(false),
            || panic!("scope lookup for an ineligible token")
        )
        .is_none()
    );
    assert!(
        windows_forwarding_scope(
            || Ok(true),
            || Err(io::Error::other("session lookup failed"))
        )
        .is_none()
    );
    assert_eq!(
        windows_forwarding_scope(|| Ok(true), || Ok("session".into())).as_deref(),
        Some("session")
    );
}

pub(crate) fn elect(launch: &Launch) -> io::Result<Election> {
    #[cfg(unix)]
    let Some(scope) = display_scope(|name| std::env::var_os(name)) else {
        return Ok(Election::Independent);
    };
    #[cfg(windows)]
    let Some(scope) = windows_forwarding_scope(windows::can_forward_launch, windows::launch_scope)
    else {
        return Ok(Election::Independent);
    };
    #[cfg(unix)]
    let dir = dirs::runtime_dir().map_or_else(
        || {
            Path::new("/tmp").join(format!(
                "term41-{}-instance-{scope}",
                rustix::process::geteuid().as_raw()
            ))
        },
        |root| root.join(format!("term41-instance-{scope}")),
    );
    #[cfg(windows)]
    let dir = {
        let Some(root) = dirs::runtime_dir().or_else(dirs::cache_dir) else {
            warn!("Starting without launch forwarding: no term41 runtime directory");
            return Ok(Election::Independent);
        };
        root.join(format!("term41-instance-v2-{scope}"))
    };
    elect_in(&dir, launch)
}

#[cfg(unix)]
fn display_scope(get: impl Fn(&str) -> Option<OsString>) -> Option<String> {
    let var = |name| get(name).filter(|value| !value.is_empty());
    // Wayland uses the inherited connection ahead of the display name.
    // Its descriptor cannot identify the compositor across processes.
    if get("WAYLAND_SOCKET").is_some() {
        return None;
    }
    let mut hash = std::hash::DefaultHasher::new();
    if let Some(display) = var("WAYLAND_DISPLAY") {
        "wayland".hash(&mut hash);
        display.hash(&mut hash);
    } else if let Some(display) = var("DISPLAY") {
        "x11".hash(&mut hash);
        display.hash(&mut hash);
    } else {
        var("SECURITYSESSIONID")
            .or_else(|| var("XDG_SESSION_ID"))
            .hash(&mut hash);
    }
    Some(format!("{:016x}", hash.finish()))
}

fn elect_in(
    dir: &Path,
    launch: &Launch,
) -> io::Result<Election> {
    elect_before(dir, launch, Instant::now() + ELECTION_TIMEOUT)
}

fn elect_before(
    dir: &Path,
    launch: &Launch,
    deadline: Instant,
) -> io::Result<Election> {
    let private_dir = match create_private_dir(dir) {
        Ok(private_dir) => private_dir,
        Err(error) => return Ok(election_setup_failed(dir, error)),
    };
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("master.lock"));
    let lock = match lock {
        Ok(lock) => lock,
        Err(error) => return Ok(election_setup_failed(dir, error)),
    };
    #[cfg(unix)]
    let endpoint_path = dir.join("endpoint-v1");
    #[cfg(windows)]
    let endpoint_path = dir.join("endpoint-v2");
    loop {
        match lock.try_lock() {
            Ok(()) => {
                return Ok(Election::Master(Master {
                    endpoint_path,
                    _lock: lock,
                    _dir: private_dir,
                }));
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Ok(election_setup_failed(dir, error)),
        }
        let connection_error = match connect(&endpoint_path) {
            Ok(mut stream) => {
                write_frame(&mut stream, launch, MAX_REQUEST_BYTES)?;
                // After authentication, only an explicit rejection is safe to
                // retry. A lost reply could mean the requested command already
                // ran.
                let reply =
                    read_frame(&mut stream, MAX_REPLY_BYTES, REPLY_TIMEOUT).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            unconfirmed_launch_message(format_args!(
                                "term41 master did not confirm the launch: {error}"
                            )),
                        )
                    })?;
                match reply {
                    LaunchReply::Opened => return Ok(Election::Forwarded),
                    LaunchReply::Failed(error) => return Err(io::Error::other(error)),
                    LaunchReply::PossiblyStarted(error) => {
                        return Err(io::Error::other(unconfirmed_launch_message(error)));
                    }
                    LaunchReply::Retry => {}
                }
                None
            }
            Err(error) => Some(error),
        };
        if Instant::now() >= deadline {
            let message = "timed out waiting for the term41 master";
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                connection_error
                    .map_or_else(|| message.to_owned(), |error| format!("{message}: {error}")),
            ));
        }
        thread::sleep(RETRY_INTERVAL);
    }
}

fn election_setup_failed(
    dir: &Path,
    error: io::Error,
) -> Election {
    tracing::warn!(
        "Starting without launch forwarding: {}: {error}",
        dir.display()
    );
    Election::Independent
}

#[cfg(windows)]
use windows::PrivateDir;
#[cfg(windows)]
use windows::create_private_dir;

#[cfg(unix)]
struct PrivateDir;

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<PrivateDir> {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::MetadataExt;

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(dir)?;
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other(format!(
            "term41 runtime directory is not private: {}",
            dir.display()
        )));
    }
    Ok(PrivateDir)
}

impl Master {
    pub(crate) fn listen_or_release(
        self,
        notify: impl Fn(LaunchId, Launch) -> bool + Send + Sync + 'static,
    ) -> Option<Server> {
        let endpoint_path = self.endpoint_path.clone();
        match listen_at(&endpoint_path, notify, move || drop(self)) {
            Ok(server) => Some(server),
            Err(error) => {
                warn!("Could not publish launch listener; opening locally: {error}");
                None
            }
        }
    }

    #[cfg(test)]
    fn listen(
        &self,
        notify: impl Fn(LaunchId, Launch) -> bool + Send + Sync + 'static,
    ) -> io::Result<Server> {
        listen_at(&self.endpoint_path, notify, || {})
    }
}

fn listen_at(
    endpoint_path: &Path,
    notify: impl Fn(LaunchId, Launch) -> bool + Send + Sync + 'static,
    listener_stopped: impl FnOnce() + Send + 'static,
) -> io::Result<Server> {
    let mut listener = mio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    let mut poll = mio::Poll::new()?;
    poll.registry()
        .register(&mut listener, mio::Token(0), mio::Interest::READABLE)?;
    let shutdown = mio::Waker::new(poll.registry(), mio::Token(1))?;
    let addr = listener.local_addr()?;
    // Each side proves it read the private endpoint file. An old port
    // can be reused by an unrelated process after a master crashes.
    let mut endpoint = [0; 2 + 2 * TOKEN_BYTES];
    endpoint[..2].copy_from_slice(&addr.port().to_be_bytes());
    getrandom::fill(&mut endpoint[2..]).map_err(|error| io::Error::other(error.to_string()))?;
    let client_token = endpoint[2..2 + TOKEN_BYTES].try_into().unwrap();
    let server_token = endpoint[2 + TOKEN_BYTES..].try_into().unwrap();
    match fs::remove_file(endpoint_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    File::create_new(endpoint_path)?.write_all(&endpoint)?;
    #[cfg(windows)]
    windows::create_endpoint(endpoint_path)?.write_all(&endpoint)?;
    let admission = Arc::new(Mutex::new(Admission::default()));
    let worker_admission = admission.clone();
    let worker = thread::Builder::new()
        .name("instance-listener".into())
        .spawn(move || {
            serve(
                move |ready| poll.poll(ready, Some(Duration::from_secs(1))),
                listener,
                client_token,
                server_token,
                worker_admission,
                notify,
                listener_stopped,
            )
        })?;
    let server = Server {
        shutdown,
        admission,
        worker: Some(worker),
    };
    Ok(server)
}

impl Drop for Master {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.endpoint_path);
    }
}

fn connect(path: &Path) -> io::Result<TcpStream> {
    let endpoint: [u8; 2 + 2 * TOKEN_BYTES] = fs::read(path)?
        .try_into()
        .map_err(|_| io::Error::other("incomplete term41 endpoint"))?;
    let port = u16::from_be_bytes([endpoint[0], endpoint[1]]);
    let mut stream =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), CONNECT_TIMEOUT)?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.write_all(&endpoint[2..2 + TOKEN_BYTES])?;
    let mut proof = [0; TOKEN_BYTES];
    read_before(&mut stream, &mut proof, Instant::now() + HANDSHAKE_TIMEOUT)?;
    if proof != endpoint[2 + TOKEN_BYTES..] {
        return Err(io::Error::other("unrecognized term41 master"));
    }
    Ok(stream)
}

fn serve(
    mut wait_for_connections: impl FnMut(&mut mio::Events) -> io::Result<()>,
    listener: mio::net::TcpListener,
    client_token: [u8; TOKEN_BYTES],
    server_token: [u8; TOKEN_BYTES],
    admission: Arc<Mutex<Admission>>,
    notify: impl Fn(LaunchId, Launch) -> bool + Send + Sync + 'static,
    listener_stopped: impl FnOnce(),
) {
    let notify = Arc::new(notify);
    let mut workers: Vec<ClientWorker> = Vec::new();
    let mut ready = mio::Events::with_capacity(2);
    while !admission.lock().closed {
        match listener.accept() {
            Ok((stream, _)) => {
                let stream = TcpStream::from(stream);
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                workers.retain(|worker| !worker.thread.is_finished());
                if workers.len() == MAX_CONNECTIONS && !cancel_unverified_client(&mut workers) {
                    continue;
                }
                // Neither an incomplete handshake nor a pending GUI reply
                // should hold up accepting the next client.
                let admission = admission.clone();
                let notify = notify.clone();
                let Ok(cancel_handle) = stream.try_clone() else {
                    continue;
                };
                let proof = Arc::new(Mutex::new(Some(cancel_handle)));
                let unverified = Arc::downgrade(&proof);
                if let Ok(thread) =
                    thread::Builder::new()
                        .name("instance-client".into())
                        .spawn(move || {
                            let _ = serve_launch(
                                stream,
                                &client_token,
                                &server_token,
                                &proof,
                                &admission,
                                &*notify,
                            );
                        })
                {
                    workers.push(ClientWorker { thread, unverified });
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // Bound the wait even if the shutdown waker itself fails.
                if let Err(error) = wait_for_connections(&mut ready)
                    && error.kind() != io::ErrorKind::Interrupted
                {
                    warn!("Could not wait for instance connections: {error}");
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(error) => {
                warn!("Could not accept an instance connection: {error}");
                thread::sleep(RETRY_INTERVAL);
            }
        }
    }
    drop(listener);
    admission.lock().closed = true;
    // Keep pending replies alive while letting a later launcher elect a master.
    listener_stopped();
    for worker in workers {
        let _ = worker.thread.join();
    }
}

fn cancel_unverified_client(workers: &mut Vec<ClientWorker>) -> bool {
    // Give a new client a slot even if unverified sockets fill the limit.
    // A peer that already proved it can read the endpoint file keeps its slot.
    let candidate = workers.iter().enumerate().find_map(|(index, worker)| {
        let proof = worker.unverified.upgrade()?;
        let stream = proof.lock().take()?;
        Some((index, stream))
    });
    let Some((index, stream)) = candidate else {
        return false;
    };
    let _ = stream.shutdown(Shutdown::Both);
    let _ = workers.remove(index).thread.join();
    true
}

fn serve_launch(
    mut stream: TcpStream,
    client_token: &[u8; TOKEN_BYTES],
    server_token: &[u8; TOKEN_BYTES],
    unverified: &Mutex<Option<TcpStream>>,
    admission: &Mutex<Admission>,
    notify: &impl Fn(LaunchId, Launch) -> bool,
) -> io::Result<()> {
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut proof = [0; TOKEN_BYTES];
    read_before(&mut stream, &mut proof, Instant::now() + PROOF_TIMEOUT)?;
    if &proof != client_token || unverified.lock().take().is_none() {
        return Ok(());
    }
    stream.write_all(server_token)?;
    let launch = read_frame(&mut stream, MAX_REQUEST_BYTES, HANDSHAKE_TIMEOUT)?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let id = {
        // Shutdown and accepting a request must have a single order. Once
        // queued, the event loop stays alive until it handles the request.
        let mut state = admission.lock();
        if state.closed {
            drop(state);
            return write_frame(&mut stream, &LaunchReply::Retry, MAX_REPLY_BYTES);
        }
        let id = LaunchId {
            sequence: state.next_id,
            deadline: Instant::now() + state.launch_timeout,
        };
        state.next_id += 1;
        state.pending.insert(
            id,
            PendingLaunch {
                stage: LaunchStage::Queued,
                reply: reply_tx,
            },
        );
        if !notify(id, launch) {
            state.pending.remove(&id);
            state.closed = true;
            drop(state);
            return write_frame(&mut stream, &LaunchReply::Retry, MAX_REPLY_BYTES);
        }
        id
    };
    let stopped = || io::Error::other("term41 stopped during launch");
    let mut reply = loop {
        let remaining = id.deadline.saturating_duration_since(Instant::now());
        match reply_rx.recv_timeout(remaining) {
            Ok(reply) => break reply,
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= id.deadline => {
                admission.lock().complete(id, None, Instant::now());
                break reply_rx.try_recv().map_err(|_| stopped())?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(stopped()),
        }
    };
    if let LaunchReply::Failed(message) | LaunchReply::PossiblyStarted(message) = &mut reply {
        // JSON can use six bytes for a single control byte.
        let limit = (MAX_REPLY_BYTES - 128) / 6;
        if message.len() > limit {
            message.truncate(message.floor_char_boundary(limit));
            message.push_str(" [diagnostic shortened]");
        }
    }
    write_frame(&mut stream, &reply, MAX_REPLY_BYTES)
}

impl Server {
    pub(crate) fn complete(
        &self,
        id: LaunchId,
        reply: LaunchReply,
    ) {
        self.admission
            .lock()
            .complete(id, Some(reply), Instant::now());
    }

    pub(crate) fn expire(
        &self,
        id: LaunchId,
        now: Instant,
    ) {
        self.admission.lock().complete(id, None, now);
    }

    pub(crate) fn advance(
        &self,
        id: LaunchId,
        from: LaunchStage,
        to: LaunchStage,
    ) -> bool {
        self.admission.lock().advance(id, from, to, Instant::now())
    }

    pub(crate) fn close_if_idle(&self) -> bool {
        let mut admission = self.admission.lock();
        if !admission.pending.is_empty() {
            return false;
        }
        admission.closed = true;
        true
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        {
            let mut admission = self.admission.lock();
            admission.closed = true;
            admission.pending.clear();
        }
        let _ = self.shutdown.wake();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn write_frame(
    stream: &mut TcpStream,
    value: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > limit {
        return Err(io::Error::other("term41 message too large"));
    }
    // Send the size and body together to avoid a delayed ACK on small writes.
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);
    stream.write_all(&frame)
}

fn read_frame<T: DeserializeOwned>(
    stream: &mut TcpStream,
    limit: usize,
    timeout: Duration,
) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    let mut size = [0; 4];
    read_before(stream, &mut size, deadline)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > limit {
        return Err(io::Error::other("term41 message too large"));
    }
    let mut bytes = vec![0; size];
    read_before(stream, &mut bytes, deadline)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn read_before(
    stream: &mut TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(remaining))?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Barrier;

    use super::*;

    pub(super) struct TestDir(pub(super) PathBuf);

    impl TestDir {
        pub(super) fn new() -> Self {
            let dir = Self::unused_path();
            create_private_dir(&dir.0).unwrap();
            dir
        }

        pub(super) fn unused_path() -> Self {
            let mut random = [0; 8];
            getrandom::fill(&mut random).unwrap();
            let dir = std::env::temp_dir().join(format!(
                "term41-instance-test-{:016x}",
                u64::from_ne_bytes(random)
            ));
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn launch(id: usize) -> Launch {
        Launch {
            cwd: Some(OsString::from(format!("directory {id}"))),
            command: Some(vec![format!("command {id}").into(), OsString::new()]),
            environment: vec![("TERM41_TEST".into(), id.to_string().into())],
            umask: Some(0o077),
        }
    }

    #[cfg(unix)]
    #[test]
    fn simultaneous_displays_elect_distinct_masters() {
        let dir = TestDir::new();
        let scope = |display: &str| {
            display_scope(|name| match name {
                "WAYLAND_DISPLAY" => Some(display.into()),
                "DISPLAY" => Some(":0".into()),
                _ => None,
            })
            .unwrap()
        };
        let first = elect_in(&dir.0.join(scope("wayland-1")), &launch(1)).unwrap();
        let second = elect_in(&dir.0.join(scope("wayland-2")), &launch(2)).unwrap();
        assert!(matches!(first, Election::Master(_)));
        assert!(matches!(second, Election::Master(_)));
    }

    #[cfg(unix)]
    #[test]
    fn inherited_wayland_connections_do_not_use_the_named_display_broker() {
        let scope = |socket: Option<&str>| {
            display_scope(|name| match name {
                "WAYLAND_DISPLAY" => Some("wayland-2".into()),
                "WAYLAND_SOCKET" => socket.map(OsString::from),
                _ => None,
            })
        };
        assert_eq!(scope(Some("4")), None);
        assert_eq!(scope(Some("9")), None);
        assert!(scope(None).is_some());
    }

    #[test]
    fn election_timeout_reports_the_invalid_endpoint() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, &launch(0)).unwrap() else {
            panic!("fresh election did not elect a master");
        };
        fs::write(&master.endpoint_path, b"short").unwrap();
        let Err(error) = elect_before(&dir.0, &launch(1), Instant::now()) else {
            panic!("invalid endpoint unexpectedly accepted");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("incomplete term41 endpoint"));
    }

    #[test]
    fn an_unusable_election_directory_does_not_prevent_startup() {
        let dir = TestDir::new();
        let blocked = dir.0.join("instance");
        fs::write(&blocked, b"not a directory").unwrap();
        assert!(matches!(
            elect_in(&blocked, &launch(0)).unwrap(),
            Election::Independent
        ));
        assert_eq!(fs::read(&blocked).unwrap(), b"not a directory");
    }

    #[test]
    fn a_publication_failure_releases_the_elected_lock() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, &launch(0)).unwrap() else {
            panic!("fresh election did not elect a master");
        };
        fs::create_dir(&master.endpoint_path).unwrap();
        assert!(
            master
                .listen_or_release(|_, _| panic!("no endpoint published"))
                .is_none()
        );
        assert!(matches!(
            elect_in(&dir.0, &launch(1)).unwrap(),
            Election::Master(_)
        ));
    }

    #[test]
    fn fatal_listener_failure_allows_another_master_to_receive_a_launch() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, &launch(0)).unwrap() else {
            panic!("expected an initial master");
        };
        let listener =
            mio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        serve(
            |_| Err(io::Error::other("injected poll failure")),
            listener,
            [0; TOKEN_BYTES],
            [0; TOKEN_BYTES],
            Arc::new(Mutex::new(Admission::default())),
            |_, _| panic!("the failed listener accepted a launch"),
            move || drop(master),
        );
        let Election::Master(replacement) = elect_in(&dir.0, &launch(1)).unwrap() else {
            panic!("the failed listener still owns the election");
        };
        let (send, received) = mpsc::channel();
        let server = replacement
            .listen_or_release(move |id, launch| send.send((id, launch)).is_ok())
            .unwrap();
        thread::scope(|scope| {
            let forwarded = scope.spawn(|| elect_in(&dir.0, &launch(2)));
            let (id, _) = received.recv_timeout(ELECTION_TIMEOUT).unwrap();
            server.complete(id, LaunchReply::Opened);
            assert!(matches!(
                forwarded.join().unwrap().unwrap(),
                Election::Forwarded
            ));
        });
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn an_unusable_election_lock_does_not_prevent_startup() {
        let dir = TestDir::new();
        let lock = dir.0.join("master.lock");
        fs::create_dir(&lock).unwrap();
        assert!(matches!(
            elect_in(&dir.0, &launch(0)).unwrap(),
            Election::Independent
        ));
        assert!(lock.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_launch_preserves_the_named_display_environment() {
        let dir = TestDir::new();
        let mut requested = launch(0);
        requested
            .environment
            .push(("WAYLAND_DISPLAY".into(), "wayland-2".into()));
        let Election::Master(master) = elect_in(&dir.0, &requested).unwrap() else {
            panic!("expected a cold start");
        };
        let (send, received) = mpsc::channel();
        let server = master
            .listen(move |id, launch| send.send((id, launch)).is_ok())
            .unwrap();
        thread::scope(|scope| {
            let forwarding = scope.spawn(|| elect_in(&dir.0, &requested));
            let (id, forwarded) = received.recv_timeout(ELECTION_TIMEOUT).unwrap();
            server.complete(id, LaunchReply::Opened);
            assert!(matches!(
                forwarding.join().unwrap().unwrap(),
                Election::Forwarded
            ));
            assert_eq!(forwarded.environment, requested.environment);
        });
    }

    #[test]
    fn idle_server_shuts_down_without_a_client_connection() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, &launch(0)).unwrap() else {
            panic!("expected a cold start");
        };
        let server = master.listen(|_, _| panic!("unexpected launch")).unwrap();
        let (send, stopped) = mpsc::channel();
        thread::spawn(move || {
            drop(server);
            send.send(()).unwrap();
        });
        stopped.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn concurrent_cold_launches_elect_one_master_and_forward_each_request() {
        let count = 8;
        let dir = TestDir::new();
        let barrier = Barrier::new(count);
        let (master_tx, master_rx) = mpsc::channel();
        let (launch_tx, launch_rx) = mpsc::channel();
        let (server, master) = thread::scope(|scope| {
            for id in 0..count {
                let master_tx = master_tx.clone();
                let barrier = &barrier;
                let dir = &dir.0;
                scope.spawn(move || {
                    barrier.wait();
                    if let Election::Master(master) = elect_in(dir, &launch(id)).unwrap() {
                        assert!(master_tx.send((id, master)).is_ok());
                    }
                });
            }
            let (master_id, master) = master_rx.recv_timeout(ELECTION_TIMEOUT).unwrap();
            let server = master
                .listen(move |id, launch| launch_tx.send((id, launch)).is_ok())
                .unwrap();
            let mut received = HashSet::from([master_id]);
            for _ in 1..count {
                let (launch_id, request) = launch_rx.recv_timeout(ELECTION_TIMEOUT).unwrap();
                let id = request.environment[0].1.to_str().unwrap().parse().unwrap();
                assert!(received.insert(id));
                assert_eq!(request.cwd, launch(id).cwd);
                assert_eq!(request.command, launch(id).command);
                assert!(!server.close_if_idle());
                server.complete(launch_id, LaunchReply::Opened);
            }
            // Keep the lock until every launcher has read its acknowledgement.
            (server, master)
        });
        assert!(master_rx.try_recv().is_err());
        drop(server);
        drop(master);
    }

    #[test]
    fn authenticated_launch_retries_when_last_window_shutdown_wins() {
        let dir = TestDir::new();
        let request = launch(0);
        let Election::Master(master) = elect_in(&dir.0, &request).unwrap() else {
            panic!("expected a cold start");
        };
        let server = master
            .listen(|_, _| panic!("launch admitted after shutdown"))
            .unwrap();
        let mut stream = connect(&master.endpoint_path).unwrap();
        assert!(server.close_if_idle());
        write_frame(&mut stream, &request, MAX_REQUEST_BYTES).unwrap();
        assert!(matches!(
            read_frame(&mut stream, MAX_REPLY_BYTES, HANDSHAKE_TIMEOUT).unwrap(),
            LaunchReply::Retry
        ));
        drop(server);
        drop(master);
        assert!(matches!(
            elect_in(&dir.0, &request).unwrap(),
            Election::Master(_)
        ));
    }

    #[test]
    fn lost_reply_to_an_admitted_launch_does_not_retry() {
        let dir = TestDir::new();
        let request = launch(0);
        let Election::Master(master) = elect_in(&dir.0, &request).unwrap() else {
            panic!("expected a cold start");
        };
        let (launch_tx, launch_rx) = mpsc::channel();
        let server = master
            .listen(move |_, launch| launch_tx.send(launch).is_ok())
            .unwrap();
        thread::scope(|scope| {
            let launcher = scope.spawn(|| elect_in(&dir.0, &request));
            launch_rx.recv_timeout(ELECTION_TIMEOUT).unwrap();
            drop(server);
            drop(master);
            let Err(error) = launcher.join().unwrap() else {
                panic!("launcher retried after the master stopped during an admitted launch");
            };
            assert!(error.to_string().contains("did not confirm the launch"));
            assert!(error.to_string().contains("may have run"));
        });
    }

    #[test]
    fn deadline_before_session_setup_prevents_any_late_start() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let id = LaunchId::with_deadline(deadline);
        let (reply, result) = mpsc::sync_channel(1);
        let mut admission = Admission::default();
        admission.pending.insert(
            id,
            PendingLaunch {
                stage: LaunchStage::Configuring,
                reply,
            },
        );

        assert!(!admission.advance(
            id,
            LaunchStage::Configuring,
            LaunchStage::StartingSession,
            deadline
        ));
        assert!(!admission.advance(
            id,
            LaunchStage::Configuring,
            LaunchStage::StartingSession,
            deadline
        ));
        admission.complete(id, Some(LaunchReply::Opened), deadline);
        assert!(
            matches!(result.try_recv(), Ok(LaunchReply::Failed(error)) if error.contains("before starting"))
        );
        assert!(matches!(
            result.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn completion_at_the_deadline_uses_the_current_stage_and_cannot_retry() {
        for (stage, detail) in [
            (LaunchStage::StartingSession, "session setup"),
            (LaunchStage::Presenting, "first frame"),
        ] {
            let before = Instant::now();
            let deadline = before + Duration::from_secs(1);
            let id = LaunchId::with_deadline(deadline);
            let (reply, result) = mpsc::sync_channel(1);
            let mut admission = Admission::default();
            admission.pending.insert(
                id,
                PendingLaunch {
                    stage: LaunchStage::Configuring,
                    reply,
                },
            );
            assert!(admission.advance(
                id,
                LaunchStage::Configuring,
                LaunchStage::StartingSession,
                before
            ));
            assert!(!admission.advance(
                id,
                LaunchStage::Configuring,
                LaunchStage::StartingSession,
                before
            ));
            if stage == LaunchStage::Presenting {
                assert!(admission.advance(
                    id,
                    LaunchStage::StartingSession,
                    LaunchStage::Presenting,
                    before
                ));
            }
            admission.complete(id, Some(LaunchReply::Opened), deadline);
            assert!(
                matches!(result.try_recv(), Ok(LaunchReply::PossiblyStarted(error)) if error.contains(detail))
            );
            assert!(admission.pending.is_empty());
        }
    }

    #[test]
    fn a_reply_committed_before_the_deadline_survives_later_expiration() {
        let before = Instant::now();
        let deadline = before + Duration::from_secs(1);
        let id = LaunchId::with_deadline(deadline);
        let (reply, result) = mpsc::sync_channel(1);
        let mut admission = Admission::default();
        admission.pending.insert(
            id,
            PendingLaunch {
                stage: LaunchStage::Presenting,
                reply,
            },
        );
        admission.complete(id, Some(LaunchReply::Opened), before);
        admission.complete(id, None, deadline);
        assert!(matches!(result.try_recv(), Ok(LaunchReply::Opened)));
        assert!(matches!(
            result.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn a_silent_gui_releases_the_client_and_pending_admission() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, &launch(0)).unwrap() else {
            panic!("expected a cold start");
        };
        let (launch_tx, launch_rx) = mpsc::channel();
        let server = master
            .listen(move |id, _| launch_tx.send(id).is_ok())
            .unwrap();
        server.admission.lock().launch_timeout = Duration::from_millis(50);

        let mut stream = connect(&master.endpoint_path).unwrap();
        write_frame(&mut stream, &launch(1), MAX_REQUEST_BYTES).unwrap();
        let id = launch_rx.recv_timeout(HANDSHAKE_TIMEOUT).unwrap();
        assert!(matches!(
            read_frame(&mut stream, MAX_REPLY_BYTES, HANDSHAKE_TIMEOUT).unwrap(),
            LaunchReply::Failed(_)
        ));
        assert!(server.close_if_idle());
        server.complete(id, LaunchReply::Opened);
        assert!(!server.advance(id, LaunchStage::Queued, LaunchStage::Preparing));
    }

    #[test]
    fn stalled_client_and_pending_launch_do_not_block_new_requests() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, &launch(0)).unwrap() else {
            panic!("expected a cold start");
        };
        let (launch_tx, launch_rx) = mpsc::channel();
        let server = master
            .listen(move |id, _| launch_tx.send(id).is_ok())
            .unwrap();
        let mut first = connect(&master.endpoint_path).unwrap();
        write_frame(&mut first, &launch(1), MAX_REQUEST_BYTES).unwrap();
        let first_id = launch_rx.recv_timeout(HANDSHAKE_TIMEOUT).unwrap();

        // Complete this handshake without sending a request, as if the client
        // stalled.
        let stalled = connect(&master.endpoint_path).unwrap();
        let mut second = connect(&master.endpoint_path).unwrap();
        write_frame(&mut second, &launch(2), MAX_REQUEST_BYTES).unwrap();
        let second_id = launch_rx.recv_timeout(HANDSHAKE_TIMEOUT / 2).unwrap();
        assert_ne!(first_id, second_id);
        server.complete(second_id, LaunchReply::Opened);
        assert!(!server.close_if_idle());
        server.complete(first_id, LaunchReply::Failed("test failure".into()));
        assert!(matches!(
            read_frame(&mut second, MAX_REPLY_BYTES, HANDSHAKE_TIMEOUT).unwrap(),
            LaunchReply::Opened
        ));
        assert!(matches!(
            read_frame(&mut first, MAX_REPLY_BYTES, HANDSHAKE_TIMEOUT).unwrap(),
            LaunchReply::Failed(error) if error == "test failure"
        ));
        drop(stalled);
        assert!(server.close_if_idle());
    }
}
