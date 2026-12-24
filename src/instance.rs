//! Elect one window host and forward launches to it.

#[cfg(windows)]
mod windows;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream as Client;
use tokio::sync::Notify;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::session::unconfirmed_launch_message;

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
const REQUEST_FRAME_BUDGET: usize = 64 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ShellLaunch {
    pub(crate) cwd: Option<OsString>,
    pub(crate) environment: Vec<(OsString, OsString)>,
    #[serde(default)]
    pub(crate) umask: Option<u16>,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct ShellLaunchRef<'a> {
    pub(crate) cwd: Option<&'a OsStr>,
    #[serde(serialize_with = "serialize_launch_environment")]
    pub(crate) environment: Option<&'a [(OsString, OsString)]>,
    pub(crate) umask: Option<u16>,
}

fn serialize_launch_environment<S>(
    environment: &Option<&[(OsString, OsString)]>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match environment {
        Some(environment) => environment.serialize(serializer),
        // macOS windows launched here inherit their environment. Collect a
        // snapshot only when the broker forwards the launch to another process.
        None => std::env::vars_os()
            .collect::<Vec<_>>()
            .serialize(serializer),
    }
}

// Keep the old request shape for interoperability. Only the wire type can
// carry a command, so it cannot reach the app's forwarded window path.
#[derive(Serialize, Deserialize)]
struct WireLaunch<Shell> {
    #[serde(flatten)]
    shell: Shell,
    command: Option<Vec<OsString>>,
}

struct RequestFrame {
    bytes: Vec<u8>,
    _reservation: OwnedSemaphorePermit,
}

impl RequestFrame {
    fn decode(self) -> serde_json::Result<WireLaunch<ShellLaunch>> {
        serde_json::from_slice(&self.bytes)
    }
}

impl<'a> ShellLaunchRef<'a> {
    fn wire_request(self) -> WireLaunch<Self> {
        WireLaunch {
            shell: self,
            command: None,
        }
    }
}

#[cfg(test)]
impl ShellLaunch {
    fn borrowed(&self) -> ShellLaunchRef<'_> {
        ShellLaunchRef {
            cwd: self.cwd.as_deref(),
            environment: Some(&self.environment),
            umask: self.umask,
        }
    }

    fn wire_request(&self) -> WireLaunch<ShellLaunchRef<'_>> {
        self.borrowed().wire_request()
    }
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
    Independent { warning: Option<String> },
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
    reply: oneshot::Sender<LaunchReply>,
}

struct Admission {
    closed: bool,
    shutdown: Arc<Notify>,
    next_id: u64,
    launch_timeout: Duration,
    pending: HashMap<LaunchId, PendingLaunch>,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            closed: false,
            shutdown: Arc::default(),
            next_id: 0,
            launch_timeout: LAUNCH_TIMEOUT,
            pending: HashMap::new(),
        }
    }
}

impl Admission {
    fn close(&mut self) {
        self.closed = true;
        self.shutdown.notify_waiters();
    }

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
    admission: Arc<Mutex<Admission>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

struct ClientWorker {
    task: tokio::task::JoinHandle<()>,
    unverified: Arc<Mutex<bool>>,
}

impl ClientWorker {
    fn abort_if_unverified(&self) -> bool {
        // Exactly one of verification and cancellation can claim this slot.
        let unverified = std::mem::take(&mut *self.unverified.lock());
        if unverified {
            self.task.abort();
        }
        unverified
    }
}

#[cfg(any(windows, test))]
fn windows_forwarding_scope(
    eligible: impl FnOnce() -> io::Result<bool>,
    scope: impl FnOnce() -> io::Result<String>,
) -> io::Result<Option<String>> {
    eligible()?.then(scope).transpose()
}

#[cfg(test)]
#[test]
fn windows_scope_lookup_preserves_failures() {
    let failed = || Err(io::Error::other("lookup failed"));
    assert!(
        windows_forwarding_scope(failed, || panic!("scope lookup after token failure")).is_err()
    );
    assert!(
        windows_forwarding_scope(
            || Ok(false),
            || panic!("scope lookup for an ineligible token")
        )
        .unwrap()
        .is_none()
    );
    assert!(
        windows_forwarding_scope(
            || Ok(true),
            || Err(io::Error::other("session lookup failed"))
        )
        .is_err()
    );
    assert_eq!(
        windows_forwarding_scope(|| Ok(true), || Ok("session".into()))
            .unwrap()
            .as_deref(),
        Some("session")
    );
}

pub(crate) fn elect(launch: ShellLaunchRef<'_>) -> io::Result<Election> {
    match instance_dir() {
        Ok(Some(dir)) => elect_in(&dir, launch),
        Ok(None) => Ok(Election::Independent { warning: None }),
        Err(error) => Ok(Election::Independent {
            warning: Some(error.to_string()),
        }),
    }
}

#[cfg(unix)]
fn instance_dir() -> io::Result<Option<PathBuf>> {
    let Some(scope) = display_scope(|name| std::env::var_os(name)) else {
        return Ok(None);
    };
    let scope = profile_scope(scope, config41::profile_dir().as_deref());
    Ok(Some(dirs::runtime_dir().map_or_else(
        || {
            Path::new("/tmp").join(format!(
                "term41-{}-instance-{scope}",
                rustix::process::geteuid().as_raw()
            ))
        },
        |root| root.join(format!("term41-instance-{scope}")),
    )))
}

#[cfg(windows)]
fn instance_dir() -> io::Result<Option<PathBuf>> {
    let Some(scope) =
        windows_forwarding_scope(windows::can_forward_launch, windows::broker_dir_name)?
    else {
        return Ok(None);
    };
    let scope = profile_scope(scope, config41::profile_dir().as_deref());
    dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .map(|root| Some(root.join(scope)))
        .ok_or_else(|| io::Error::other("no term41 runtime directory"))
}

fn profile_scope(
    scope: String,
    profile: Option<&Path>,
) -> String {
    let Some(profile) = profile else { return scope };
    // Keep runtime paths short even when a profile path is long.
    format!("{scope}-{:016x}", scope_hash([profile.as_os_str()]))
}

fn scope_hash<'a>(parts: impl IntoIterator<Item = &'a OsStr>) -> u64 {
    // FNV-1a with a fixed little-endian length prefix for each OS string.
    // This starts a stable namespace separate from older DefaultHasher builds.
    let mut hash = 0xcbf29ce484222325u64;
    for part in parts {
        let bytes = part.as_encoded_bytes();
        for byte in (bytes.len() as u64)
            .to_le_bytes()
            .into_iter()
            .chain(bytes.iter().copied())
        {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    hash
}

#[cfg(unix)]
fn display_scope(get: impl Fn(&str) -> Option<OsString>) -> Option<String> {
    let var = |name| get(name).filter(|value| !value.is_empty());
    // Wayland uses the inherited connection ahead of the display name.
    // Its descriptor cannot identify the compositor across processes.
    if get("WAYLAND_SOCKET").is_some() {
        return None;
    }
    let hash = if let Some(display) = var("WAYLAND_DISPLAY") {
        scope_hash([OsStr::new("wayland"), display.as_os_str()])
    } else if let Some(display) = var("DISPLAY") {
        scope_hash([OsStr::new("x11"), display.as_os_str()])
    } else {
        let session = var("SECURITYSESSIONID").or_else(|| var("XDG_SESSION_ID"));
        scope_hash(std::iter::once(OsStr::new("session")).chain(session.as_deref()))
    };
    Some(format!("{hash:016x}"))
}

fn elect_in(
    dir: &Path,
    launch: ShellLaunchRef<'_>,
) -> io::Result<Election> {
    elect_before(dir, launch, Instant::now() + ELECTION_TIMEOUT)
}

fn elect_before(
    dir: &Path,
    launch: ShellLaunchRef<'_>,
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
                write_frame(&mut stream, &launch.wire_request(), MAX_REQUEST_BYTES)?;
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
    Election::Independent {
        warning: Some(format!("{}: {error}", dir.display())),
    }
}

#[cfg(windows)]
use windows::PrivateDir;
#[cfg(windows)]
use windows::create_private_dir;

#[cfg(unix)]
struct PrivateDir;

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<PrivateDir> {
    utils41::ensure_private_dir(dir, "term41 runtime directory")?;
    Ok(PrivateDir)
}

impl Master {
    pub(crate) fn listen_or_release(
        self,
        notify: impl Fn(LaunchId, ShellLaunch) -> bool + Send + Sync + 'static,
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
        notify: impl Fn(LaunchId, ShellLaunch) -> bool + Send + Sync + 'static,
    ) -> io::Result<Server> {
        listen_at(&self.endpoint_path, notify, || {})
    }
}

fn listen_at(
    endpoint_path: &Path,
    notify: impl Fn(LaunchId, ShellLaunch) -> bool + Send + Sync + 'static,
    listener_stopped: impl FnOnce() + Send + 'static,
) -> io::Result<Server> {
    let runtime = runtime41::io_runtime()?;
    let listener = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    listener.set_nonblocking(true)?;
    let listener = {
        let _guard = runtime.enter();
        tokio::net::TcpListener::from_std(listener)?
    };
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
    let worker = runtime.spawn(serve(
        async move || listener.accept().await.map(|(client, _)| client),
        client_token,
        server_token,
        worker_admission,
        notify,
        listener_stopped,
    ));
    let server = Server {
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

async fn serve(
    accept: impl AsyncFn() -> io::Result<Client>,
    client_token: [u8; TOKEN_BYTES],
    server_token: [u8; TOKEN_BYTES],
    admission: Arc<Mutex<Admission>>,
    notify: impl Fn(LaunchId, ShellLaunch) -> bool + Send + Sync + 'static,
    listener_stopped: impl FnOnce(),
) {
    let notify = Arc::new(notify);
    let shutdown = admission.lock().shutdown.clone();
    let closed = shutdown.notified();
    tokio::pin!(closed);
    let request_budget = Arc::new(Semaphore::new(REQUEST_FRAME_BUDGET));
    let mut workers: Vec<ClientWorker> = Vec::new();
    while !admission.lock().closed {
        let connection = tokio::select! {
            _ = &mut closed => break,
            connection = accept() => connection,
        };
        match connection {
            Ok(stream) => {
                workers.retain(|worker| !worker.task.is_finished());
                if workers.len() == MAX_CONNECTIONS && !cancel_unverified_client(&mut workers).await
                {
                    continue;
                }
                let admission = admission.clone();
                let notify = notify.clone();
                let request_budget = request_budget.clone();
                let unverified = Arc::new(Mutex::new(true));
                let proof = unverified.clone();
                let task = tokio::spawn(async move {
                    let _ = serve_launch(
                        stream,
                        &client_token,
                        &server_token,
                        &proof,
                        &request_budget,
                        &admission,
                        &*notify,
                    )
                    .await;
                });
                workers.push(ClientWorker { task, unverified });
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
                if matches!(
                    error.kind(),
                    io::ErrorKind::OutOfMemory | io::ErrorKind::WouldBlock
                ) || error.raw_os_error().is_some()
                {
                    tokio::time::sleep(RETRY_INTERVAL).await;
                } else {
                    break;
                }
            }
        }
    }
    drop(accept);
    admission.lock().close();
    // Keep pending replies alive while letting a later launcher elect a master.
    listener_stopped();
    for worker in &workers {
        worker.abort_if_unverified();
    }
    for worker in workers {
        let _ = worker.task.await;
    }
}

async fn cancel_unverified_client(workers: &mut Vec<ClientWorker>) -> bool {
    let Some(index) = workers.iter().position(ClientWorker::abort_if_unverified) else {
        return false;
    };
    let task = workers.remove(index).task;
    let _ = task.await;
    true
}

async fn serve_launch(
    mut stream: Client,
    client_token: &[u8; TOKEN_BYTES],
    server_token: &[u8; TOKEN_BYTES],
    unverified: &Mutex<bool>,
    request_budget: &Arc<Semaphore>,
    admission: &Mutex<Admission>,
    notify: &impl Fn(LaunchId, ShellLaunch) -> bool,
) -> io::Result<()> {
    let mut proof = [0; TOKEN_BYTES];
    timeout(PROOF_TIMEOUT, stream.read_exact(&mut proof)).await??;
    if &proof != client_token || !std::mem::take(&mut *unverified.lock()) {
        return Ok(());
    }
    timeout(HANDSHAKE_TIMEOUT, stream.write_all(server_token)).await??;
    let request = timeout(HANDSHAKE_TIMEOUT, read_request(&mut stream, request_budget)).await??;
    let mut reply = launch_request(request, admission, notify).await?;
    if let LaunchReply::Failed(message) | LaunchReply::PossiblyStarted(message) = &mut reply {
        // JSON can use six bytes for a single control byte.
        let limit = (MAX_REPLY_BYTES - 128) / 6;
        if message.len() > limit {
            message.truncate(message.floor_char_boundary(limit));
            message.push_str(" [diagnostic shortened]");
        }
    }
    let frame = encode_frame(&reply, MAX_REPLY_BYTES)?;
    timeout(HANDSHAKE_TIMEOUT, stream.write_all(&frame)).await?
}

async fn read_request(
    stream: &mut Client,
    budget: &Arc<Semaphore>,
) -> io::Result<RequestFrame> {
    let size = stream.read_u32().await?;
    if size as usize > MAX_REQUEST_BYTES {
        return Err(io::Error::other("term41 message too large"));
    }
    let reservation = budget
        .clone()
        .acquire_many_owned(size)
        .await
        .map_err(io::Error::other)?;
    let mut frame = RequestFrame {
        bytes: vec![0; size as usize],
        _reservation: reservation,
    };
    stream.read_exact(&mut frame.bytes).await?;
    Ok(frame)
}

async fn launch_request(
    request: RequestFrame,
    admission: &Mutex<Admission>,
    notify: &impl Fn(LaunchId, ShellLaunch) -> bool,
) -> io::Result<LaunchReply> {
    let received_at = Instant::now();
    let (deadline, shutdown) = {
        let state = admission.lock();
        if state.closed {
            return Ok(LaunchReply::Retry);
        }
        (
            received_at + state.launch_timeout,
            state.shutdown.clone().notified_owned(),
        )
    };
    // A running blocking task cannot be aborted. Keep its reservation with the
    // frame.
    let mut decoding = tokio::task::spawn_blocking(move || request.decode());
    let launch = tokio::select! {
        biased;
        _ = shutdown => {
            decoding.abort();
            return Ok(LaunchReply::Retry);
        }
        result = tokio::time::timeout_at(deadline.into(), &mut decoding) => match result {
            Ok(launch) => launch??,
            Err(_) => {
                decoding.abort();
                return Ok(LaunchStage::Queued.timeout());
            }
        },
    };
    if launch.command.is_some() {
        return Ok(LaunchReply::Failed(
            "Only shell launches can be forwarded. Run the command in a separate term41 instance."
                .into(),
        ));
    }
    let (id, mut receiver) = match admit(launch.shell, deadline, admission, notify) {
        Ok(pending) => pending,
        Err(reply) => return Ok(reply),
    };
    let stopped = || io::Error::other("term41 stopped during launch");
    match tokio::time::timeout_at(deadline.into(), &mut receiver).await {
        Ok(result) => result.map_err(|_| stopped()),
        Err(_) => {
            admission.lock().complete(id, None, Instant::now());
            receiver.try_recv().map_err(|_| stopped())
        }
    }
}

fn admit(
    launch: ShellLaunch,
    deadline: Instant,
    admission: &Mutex<Admission>,
    notify: &impl Fn(LaunchId, ShellLaunch) -> bool,
) -> Result<(LaunchId, oneshot::Receiver<LaunchReply>), LaunchReply> {
    // Shutdown and admission must have a single order. The event loop
    // stays alive until it handles every queued launch.
    let (reply_tx, reply_rx) = oneshot::channel();
    let mut state = admission.lock();
    if state.closed {
        return Err(LaunchReply::Retry);
    }
    // The decoder can finish as its timer fires, or admission can be delayed by
    // the lock.
    if Instant::now() >= deadline {
        return Err(LaunchStage::Queued.timeout());
    }
    let id = LaunchId {
        sequence: state.next_id,
        deadline,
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
        state.close();
        return Err(LaunchReply::Retry);
    }
    Ok((id, reply_rx))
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
        admission.close();
        true
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        {
            let mut admission = self.admission.lock();
            admission.close();
            admission.pending.clear();
        }
        if let Some(worker) = self.worker.take() {
            let _ = runtime41::io_runtime()
                .expect("running listener")
                .block_on(worker);
        }
    }
}

fn write_frame(
    stream: &mut TcpStream,
    value: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    stream.write_all(&encode_frame(value, limit)?)
}

fn encode_frame(
    value: &impl Serialize,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > limit {
        return Err(io::Error::other("term41 message too large"));
    }
    // Send the size and body together to avoid a delayed ACK on small writes.
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);
    Ok(frame)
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

    #[test]
    fn shell_requests_keep_the_legacy_wire_format() {
        let request = launch(1);
        let legacy = serde_json::json!({
            "cwd": request.cwd,
            "command": null,
            "environment": request.environment,
            "umask": request.umask,
        });
        assert_eq!(
            serde_json::to_value(request.wire_request()).unwrap(),
            legacy
        );
        let decoded: WireLaunch<ShellLaunch> = serde_json::from_value(legacy).unwrap();
        assert!(decoded.command.is_none());
        assert_eq!(decoded.shell, request);
    }

    #[cfg(unix)]
    #[test]
    fn broker_scopes_hash_raw_bytes_and_field_boundaries() {
        use std::os::unix::ffi::OsStrExt;

        let scope = display_scope(|name| (name == "WAYLAND_DISPLAY").then(|| "wayland-1".into()));
        assert_eq!(scope.as_deref(), Some("38c4851058b745ab"));
        let profile = Path::new(OsStr::from_bytes(b"profile\xff"));
        assert_eq!(
            profile_scope("display".into(), Some(profile)),
            "display-df95255c9e7b166b"
        );
        assert_ne!(
            scope_hash(["ab", "c"].map(OsStr::new)),
            scope_hash(["a", "bc"].map(OsStr::new)),
        );
    }

    #[test]
    fn legacy_command_requests_receive_a_failure_without_admission() {
        let dir = TestDir::new();
        let request = launch(1);
        let Election::Master(master) = elect_in(&dir.0, request.borrowed()).unwrap() else {
            panic!("expected a cold start");
        };
        let server = master
            .listen(|_, _| panic!("legacy command was admitted"))
            .unwrap();
        for command in [vec!["legacy command".into(), OsString::new()], Vec::new()] {
            let mut stream = connect(&master.endpoint_path).unwrap();
            let legacy_request = WireLaunch {
                shell: &request,
                command: Some(command),
            };
            write_frame(&mut stream, &legacy_request, MAX_REQUEST_BYTES).unwrap();
            assert!(matches!(
                read_frame(&mut stream, MAX_REPLY_BYTES, HANDSHAKE_TIMEOUT).unwrap(),
                LaunchReply::Failed(message) if message.contains("Only shell launches")
            ));
        }
        assert_eq!(server.admission.lock().next_id, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn forwarded_launch_skips_local_startup() {
        use std::process::Command;
        use std::process::ExitCode;
        use std::process::Stdio;

        const CHILD: &str = "TERM41_TEST_FORWARDED_LAUNCH";
        if let Ok(expected) = std::env::var(CHILD) {
            if expected == "master" {
                assert!(matches!(
                    elect(launch(1).borrowed()).unwrap(),
                    Election::Master(_)
                ));
                return;
            }
            let launch = crate::run_launch(Instant::now(), crate::LaunchTarget::Shell(None), None);
            if expected == "rejected" {
                assert_eq!(launch.unwrap_err().to_string(), "requested launch rejected");
            } else {
                assert_eq!(launch.unwrap(), ExitCode::SUCCESS);
            }
            return;
        }

        let root = TestDir::new();
        let display = "term41-test-forwarding";
        let scope =
            display_scope(|name| (name == "WAYLAND_DISPLAY").then(|| display.into())).unwrap();
        let profile = root.0.join("profile");
        let scope = profile_scope(scope, Some(&profile));
        let socket_dir = root.0.join(format!("term41-instance-{scope}"));
        let Election::Master(master) = elect_in(&socket_dir, launch(0).borrowed()).unwrap() else {
            panic!("expected an initial master");
        };
        let (send, received) = mpsc::channel();
        let server = master
            .listen_or_release(move |id, _| send.send(id).is_ok())
            .unwrap();
        let data = profile.join("data");
        fs::create_dir_all(&data).unwrap();
        let background = data.join("startup_background_.png");
        fs::write(&background, b"legacy background").unwrap();

        for (child_profile, expected, reply) in [
            (root.0.join("another-profile"), "master", None),
            (profile.clone(), "opened", Some(LaunchReply::Opened)),
            (
                profile.clone(),
                "rejected",
                Some(LaunchReply::Failed("requested launch rejected".into())),
            ),
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "instance::tests::forwarded_launch_skips_local_startup",
                ])
                .env(CHILD, expected)
                .env("XDG_RUNTIME_DIR", &root.0)
                .env("TERM41_PROFILE_DIR", child_profile)
                .env("WAYLAND_DISPLAY", display)
                .env_remove("WAYLAND_SOCKET")
                .env_remove("DISPLAY")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            if let Some(reply) = reply {
                match received.recv_timeout(Duration::from_secs(5)) {
                    Ok(id) => server.complete(id, reply),
                    Err(error) => {
                        let _ = child.kill();
                        let output = child.wait_with_output().unwrap();
                        panic!("no forwarded request: {error}; child output: {output:?}");
                    }
                }
            }
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(fs::read(&background).unwrap(), b"legacy background");
            assert!(!profile.join("logs").exists());
        }
    }

    pub(super) fn launch(id: usize) -> ShellLaunch {
        ShellLaunch {
            cwd: Some(OsString::from(format!("directory {id}"))),
            environment: vec![
                ("TERM41_TEST".into(), id.to_string().into()),
                ("TERM41_TEST_EMPTY".into(), OsString::new()),
            ],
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
        let first = elect_in(&dir.0.join(scope("wayland-1")), launch(1).borrowed()).unwrap();
        let second = elect_in(&dir.0.join(scope("wayland-2")), launch(2).borrowed()).unwrap();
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
        let Election::Master(master) = elect_in(&dir.0, launch(0).borrowed()).unwrap() else {
            panic!("fresh election did not elect a master");
        };
        fs::write(&master.endpoint_path, b"short").unwrap();
        let Err(error) = elect_before(&dir.0, launch(1).borrowed(), Instant::now()) else {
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
            elect_in(&blocked, launch(0).borrowed()).unwrap(),
            Election::Independent { warning: Some(warning) }
                if warning.contains(&*blocked.to_string_lossy())
        ));
        assert_eq!(fs::read(&blocked).unwrap(), b"not a directory");
    }

    #[test]
    fn a_publication_failure_releases_the_elected_lock() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, launch(0).borrowed()).unwrap() else {
            panic!("fresh election did not elect a master");
        };
        fs::create_dir(&master.endpoint_path).unwrap();
        assert!(
            master
                .listen_or_release(|_, _| panic!("no endpoint published"))
                .is_none()
        );
        assert!(matches!(
            elect_in(&dir.0, launch(1).borrowed()).unwrap(),
            Election::Master(_)
        ));
    }

    #[test]
    fn fatal_listener_failure_allows_another_master_to_receive_a_launch() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, launch(0).borrowed()).unwrap() else {
            panic!("expected an initial master");
        };
        runtime41::io_runtime().unwrap().block_on(serve(
            async || Err(io::Error::other("injected listener failure")),
            [0; TOKEN_BYTES],
            [0; TOKEN_BYTES],
            Arc::new(Mutex::new(Admission::default())),
            |_, _| panic!("the failed listener accepted a launch"),
            move || drop(master),
        ));
        let Election::Master(replacement) = elect_in(&dir.0, launch(1).borrowed()).unwrap() else {
            panic!("the failed listener still owns the election");
        };
        let (send, received) = mpsc::channel();
        let server = replacement
            .listen_or_release(move |id, launch| send.send((id, launch)).is_ok())
            .unwrap();
        thread::scope(|scope| {
            let forwarded = scope.spawn(|| elect_in(&dir.0, launch(2).borrowed()));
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
            elect_in(&dir.0, launch(0).borrowed()).unwrap(),
            Election::Independent { warning: Some(_) }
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
        let Election::Master(master) = elect_in(&dir.0, requested.borrowed()).unwrap() else {
            panic!("expected a cold start");
        };
        let (send, received) = mpsc::channel();
        let server = master
            .listen(move |id, launch| send.send((id, launch)).is_ok())
            .unwrap();
        thread::scope(|scope| {
            let forwarding = scope.spawn(|| elect_in(&dir.0, requested.borrowed()));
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
    fn closing_admission_releases_the_listener_before_server_drop() {
        let dir = TestDir::new();
        let (send, stopped) = mpsc::channel();
        let server = listen_at(
            &dir.0.join("endpoint"),
            |_, _| panic!("unexpected launch"),
            move || send.send(()).unwrap(),
        )
        .unwrap();
        assert!(server.close_if_idle());
        stopped.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(server);
    }

    #[test]
    fn idle_server_shuts_down_without_a_client_connection() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, launch(0).borrowed()).unwrap() else {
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
    fn shutdown_cancels_a_client_waiting_to_prove_its_identity() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let mut client = Client::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let admission = Arc::new(Mutex::new(Admission::default()));
            let stop = admission.clone();
            let accepted = std::cell::Cell::new(false);
            let accept = async move || {
                if accepted.replace(true) {
                    // Shut down only after the silent connection has a worker.
                    stop.lock().close();
                    std::future::pending().await
                } else {
                    listener.accept().await.map(|(client, _)| client)
                }
            };
            timeout(
                PROOF_TIMEOUT / 2,
                serve(
                    accept,
                    [0; TOKEN_BYTES],
                    [0; TOKEN_BYTES],
                    admission,
                    |_, _| panic!("silent client was admitted"),
                    || {},
                ),
            )
            .await
            .expect("shutdown waited for the client's proof timeout");
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        });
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
                    if let Election::Master(master) = elect_in(dir, launch(id).borrowed()).unwrap()
                    {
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
                assert_eq!(request, launch(id));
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
        let Election::Master(master) = elect_in(&dir.0, request.borrowed()).unwrap() else {
            panic!("expected a cold start");
        };
        let server = master
            .listen(|_, _| panic!("launch admitted after shutdown"))
            .unwrap();
        let mut stream = connect(&master.endpoint_path).unwrap();
        assert!(server.close_if_idle());
        write_frame(&mut stream, &request.wire_request(), MAX_REQUEST_BYTES).unwrap();
        assert!(matches!(
            read_frame(&mut stream, MAX_REPLY_BYTES, HANDSHAKE_TIMEOUT).unwrap(),
            LaunchReply::Retry
        ));
        drop(server);
        drop(master);
        assert!(matches!(
            elect_in(&dir.0, request.borrowed()).unwrap(),
            Election::Master(_)
        ));
    }

    #[test]
    fn stalled_request_releases_its_reservation_on_timeout_or_cancellation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            const SIZE: u32 = 8;
            let budget = Arc::new(Semaphore::new(SIZE as usize));
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            for cancel in [false, true] {
                let mut client = Client::connect(addr).await.unwrap();
                let (mut stream, _) = listener.accept().await.unwrap();
                client.write_u32(SIZE).await.unwrap();
                {
                    let read = read_request(&mut stream, &budget);
                    tokio::pin!(read);
                    timeout(HANDSHAKE_TIMEOUT, async {
                        tokio::select! {
                            _ = &mut read => panic!("the client only sent the size"),
                            _ = async {
                                while budget.available_permits() != 0 {
                                    tokio::task::yield_now().await;
                                }
                            } => {}
                        }
                    })
                    .await
                    .expect("the stalled request never reserved its bytes");

                    let mut next_client = Client::connect(addr).await.unwrap();
                    let (mut next_stream, _) = listener.accept().await.unwrap();
                    next_client.write_u32(SIZE).await.unwrap();
                    next_client.write_all(&[0; SIZE as usize]).await.unwrap();
                    assert!(
                        timeout(
                            Duration::from_millis(25),
                            read_request(&mut next_stream, &budget)
                        )
                        .await
                        .is_err(),
                        "a second frame exceeded the budget"
                    );
                    if !cancel {
                        assert!(timeout(Duration::from_millis(25), read).await.is_err());
                    }
                }
                assert_eq!(budget.available_permits(), SIZE as usize);
            }
        });
    }

    #[test]
    fn delayed_launch_decoding_is_bounded_by_deadline_and_shutdown() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            // Occupy the only blocking worker so the real decoder cannot run.
            let (release, blocked) = mpsc::channel::<()>();
            let (started, waiting) = oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = blocked.recv();
            });
            waiting.await.unwrap();
            let bytes = serde_json::to_vec(&launch(1).wire_request()).unwrap();
            let budget = Arc::new(Semaphore::new(2 * bytes.len()));
            for shutdown in [false, true] {
                let admission = Admission {
                    launch_timeout: if shutdown {
                        LAUNCH_TIMEOUT
                    } else {
                        Duration::from_millis(25)
                    },
                    ..Admission::default()
                };
                let server = Server {
                    admission: Arc::new(Mutex::new(admission)),
                    worker: None,
                };
                let available = budget.available_permits();
                let frame = RequestFrame {
                    bytes: bytes.clone(),
                    _reservation: budget
                        .clone()
                        .try_acquire_many_owned(bytes.len() as u32)
                        .unwrap(),
                };
                let notify = |_, _| panic!("delayed request was admitted");
                let request = launch_request(frame, &server.admission, &notify);
                tokio::pin!(request);
                if shutdown {
                    std::future::poll_fn(|cx| {
                        assert!(request.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                    assert_eq!(budget.available_permits(), available - bytes.len());
                    assert!(server.close_if_idle());
                }
                let reply = timeout(HANDSHAKE_TIMEOUT, request).await.unwrap().unwrap();
                assert!(match reply {
                    LaunchReply::Retry => shutdown,
                    LaunchReply::Failed(error) => !shutdown && error.contains("before starting"),
                    _ => false,
                });
                assert!(server.admission.lock().pending.is_empty());
            }
            drop(release);
            blocker.await.unwrap();
            let _reclaimed = timeout(
                HANDSHAKE_TIMEOUT,
                budget.acquire_many(2 * bytes.len() as u32),
            )
            .await
            .expect("cancelled decoders retained their frame reservations")
            .unwrap();
        });
    }

    #[test]
    fn a_decoded_launch_cannot_enter_admission_at_its_deadline() {
        let admission = Mutex::new(Admission::default());
        let result = admit(launch(1), Instant::now(), &admission, &|_, _| {
            panic!("expired request was admitted");
        });
        assert!(
            matches!(result, Err(LaunchReply::Failed(error)) if error.contains("before starting"))
        );
        assert!(admission.lock().pending.is_empty());
    }

    #[test]
    fn lost_reply_to_an_admitted_launch_does_not_retry() {
        let dir = TestDir::new();
        let request = launch(0);
        let Election::Master(master) = elect_in(&dir.0, request.borrowed()).unwrap() else {
            panic!("expected a cold start");
        };
        let (launch_tx, launch_rx) = mpsc::channel();
        let server = master
            .listen(move |_, launch| launch_tx.send(launch).is_ok())
            .unwrap();
        thread::scope(|scope| {
            let launcher = scope.spawn(|| elect_in(&dir.0, request.borrowed()));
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
        let (reply, mut result) = oneshot::channel();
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
            Err(oneshot::error::TryRecvError::Closed)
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
            let (reply, mut result) = oneshot::channel();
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
        let (reply, mut result) = oneshot::channel();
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
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn a_silent_gui_releases_the_client_and_pending_admission() {
        let dir = TestDir::new();
        let Election::Master(master) = elect_in(&dir.0, launch(0).borrowed()).unwrap() else {
            panic!("expected a cold start");
        };
        let (launch_tx, launch_rx) = mpsc::channel();
        let server = master
            .listen(move |id, _| launch_tx.send(id).is_ok())
            .unwrap();
        server.admission.lock().launch_timeout = Duration::from_millis(50);

        let mut stream = connect(&master.endpoint_path).unwrap();
        write_frame(&mut stream, &launch(1).wire_request(), MAX_REQUEST_BYTES).unwrap();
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
        let Election::Master(master) = elect_in(&dir.0, launch(0).borrowed()).unwrap() else {
            panic!("expected a cold start");
        };
        let (launch_tx, launch_rx) = mpsc::channel();
        let server = master
            .listen(move |id, _| launch_tx.send(id).is_ok())
            .unwrap();
        let mut first = connect(&master.endpoint_path).unwrap();
        write_frame(&mut first, &launch(1).wire_request(), MAX_REQUEST_BYTES).unwrap();
        let first_id = launch_rx.recv_timeout(HANDSHAKE_TIMEOUT).unwrap();

        // Complete this handshake without sending a request, as if the client
        // stalled.
        let stalled = connect(&master.endpoint_path).unwrap();
        let mut second = connect(&master.endpoint_path).unwrap();
        write_frame(&mut second, &launch(2).wire_request(), MAX_REQUEST_BYTES).unwrap();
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
