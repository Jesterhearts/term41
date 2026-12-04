//! Private, same-user Unix socket transport on Linux.

use std::env;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use interprocess::ConnectWaitMode;
use interprocess::local_socket::ConnectOptions;
use interprocess::local_socket::GenericFilePath;
use interprocess::local_socket::Listener;
use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::ToFsName;
use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::traits::Stream as _;
use interprocess::local_socket::traits::StreamCommon as _;
use rustix::fs::OFlags;
use rustix::process::geteuid;

use crate::LocalStream;

const SOCKET_NAME: &str = "term41d.sock";
const DIRECTORY_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;
const PERMISSION_BITS: u32 = 0o7777;

/// Return the runtime directory named by the environment. The directory is
/// validated before a listener or client uses it.
pub fn runtime_directory() -> io::Result<PathBuf> {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))
}

/// Connect to the daemon and check the server's UID before returning the
/// stream. A full listen queue returns `WouldBlock`. The returned stream is
/// blocking.
pub fn connect(runtime_directory: &Path) -> io::Result<LocalStream> {
    let directory = socket_directory(runtime_directory)?;
    verify_private_directory(&directory)?;
    let path = directory.join(SOCKET_NAME);
    verify_socket(&path, &fs::symlink_metadata(&path)?)?;
    let stream = connect_without_wait(&path)?;
    verify_peer(&stream, geteuid().as_raw())?;
    Ok(stream)
}

/// Borrow a blocking local connection for one phase with an absolute deadline.
pub fn with_deadline(
    stream: &LocalStream,
    deadline: Instant,
) -> impl Read + Write + '_ {
    DeadlineStream { stream, deadline }
}

struct DeadlineStream<'a> {
    stream: &'a LocalStream,
    deadline: Instant,
}

impl DeadlineStream<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "IPC deadline expired",
            ));
        }
        Ok(remaining)
    }
}

impl Read for DeadlineStream<'_> {
    fn read(
        &mut self,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        // The OS timeout applies to each read. Recompute it to bound the phase.
        self.stream.set_recv_timeout(Some(self.remaining()?))?;
        self.stream.read(buffer).map_err(deadline_error)
    }
}

impl Write for DeadlineStream<'_> {
    fn write(
        &mut self,
        buffer: &[u8],
    ) -> io::Result<usize> {
        self.stream.set_send_timeout(Some(self.remaining()?))?;
        self.stream.write(buffer).map_err(deadline_error)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn deadline_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(io::ErrorKind::TimedOut, "IPC deadline expired")
    } else {
        error
    }
}

/// A listener that holds the startup lock for as long as its socket exists.
pub struct LocalListener {
    listener: Listener,
    path: PathBuf,
    device: u64,
    inode: u64,
    _lock: File,
}

impl LocalListener {
    /// Bind a private socket, removing a stale socket under the startup lock.
    /// An existing live socket or an unsafe path is left alone.
    pub fn bind(runtime_directory: &Path) -> io::Result<Self> {
        let directory = socket_directory(runtime_directory)?;
        prepare_socket_directory(&directory)?;
        let lock = lock_listener(&directory)?;
        let path = directory.join(SOCKET_NAME);
        remove_stale_socket(&path)?;
        let listener = ListenerOptions::new()
            .name(path.as_path().to_fs_name::<GenericFilePath>()?)
            // Keep cleanup under the directory lock and check inode identity.
            .reclaim_name(false)
            .create_sync()?;
        let metadata = fs::symlink_metadata(&path)?;
        let bound = Self {
            listener,
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
            _lock: lock,
        };
        // The 0700 directory protects the socket before chmod sets its mode.
        fs::set_permissions(&bound.path, fs::Permissions::from_mode(SOCKET_MODE))?;
        Ok(bound)
    }

    /// Path at which the daemon is listening.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Accept a connection only if the peer has the daemon's effective UID.
    pub fn accept(&self) -> io::Result<LocalStream> {
        let peer = self.listener.accept()?;
        verify_peer(&peer, geteuid().as_raw())?;
        Ok(peer)
    }
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        // Keep the lock held until cleanup and leave a replacement path alone.
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn socket_directory(runtime_directory: &Path) -> io::Result<PathBuf> {
    if !runtime_directory.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must be an absolute path",
        ));
    }
    verify_private_directory(runtime_directory)?;
    Ok(runtime_directory.join("term41"))
}

fn verify_private_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    verify_owner_and_mode(path, &metadata, metadata.is_dir(), DIRECTORY_MODE)
}

fn prepare_socket_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(DIRECTORY_MODE).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    let mode = metadata.mode() & PERMISSION_BITS;
    // Recover a private directory left by a restrictive umask, even if the
    // process that created it exited before setting the final permissions.
    if metadata.is_dir()
        && metadata.uid() == geteuid().as_raw()
        && mode != DIRECTORY_MODE
        && mode & !DIRECTORY_MODE == 0
    {
        return fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE));
    }
    verify_owner_and_mode(path, &metadata, metadata.is_dir(), DIRECTORY_MODE)
}

fn verify_socket(
    path: &Path,
    metadata: &fs::Metadata,
) -> io::Result<()> {
    verify_owner_and_mode(
        path,
        metadata,
        metadata.file_type().is_socket(),
        SOCKET_MODE,
    )
}

fn verify_owner_and_mode(
    path: &Path,
    metadata: &fs::Metadata,
    correct_type: bool,
    mode: u32,
) -> io::Result<()> {
    if correct_type
        && metadata.uid() == geteuid().as_raw()
        && metadata.mode() & PERMISSION_BITS == mode
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "Expected a user-owned path of the correct type and mode {mode:o}: {}",
            path.display()
        ),
    ))
}

fn lock_listener(directory: &Path) -> io::Result<File> {
    // The directory already has the required permissions. Lock it directly
    // so an interrupted startup cannot leave an inaccessible lock file.
    let lock = File::options()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(directory)?;
    let metadata = lock.metadata()?;
    verify_owner_and_mode(directory, &metadata, metadata.is_dir(), DIRECTORY_MODE)?;
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::AddrInUse, "term41d is already running")
        }
        TryLockError::Error(error) => error,
    })?;
    Ok(lock)
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    // A process killed between bind and chmod can leave the socket at its
    // default mode. It still lives inside the verified private directory.
    if !metadata.file_type().is_socket() || metadata.uid() != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Expected a user-owned socket: {}", path.display()),
        ));
    }
    match connect_without_wait(path) {
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() != io::ErrorKind::WouldBlock => Err(error),
        _ => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("A listener is already using {}", path.display()),
        )),
    }
}

fn connect_without_wait(path: &Path) -> io::Result<LocalStream> {
    let stream = ConnectOptions::new()
        .name(path.to_fs_name::<GenericFilePath>()?)
        .wait_mode(ConnectWaitMode::Deferred)
        .connect_sync()?;
    // Interprocess treats EAGAIN as a deferred connection. On Linux AF_UNIX
    // it means the listen queue is full and no connection was started.
    let LocalStream::UdSocket(socket) = &stream;
    match socket.inner().peer_addr() {
        Ok(_) => Ok(stream),
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Local socket connection is not ready",
        )),
        Err(error) => Err(error),
    }
}

fn verify_peer(
    stream: &LocalStream,
    expected_uid: u32,
) -> io::Result<()> {
    if stream.peer_creds()?.euid() != Some(expected_uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix socket peer has a different UID",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use rustix::net;

    use super::*;

    fn runtime() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("term41-runtime-")
            .permissions(fs::Permissions::from_mode(DIRECTORY_MODE))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn binds_private_socket_and_blocks_a_second_listener() {
        let runtime = runtime();
        let listener = LocalListener::bind(runtime.path()).unwrap();
        assert_eq!(fs::metadata(listener.path()).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(listener.path().parent().unwrap())
                .unwrap()
                .mode()
                & 0o777,
            0o700
        );
        assert!(connect(runtime.path()).is_ok());
        assert!(listener.accept().is_ok());
        assert_eq!(
            LocalListener::bind(runtime.path()).err().unwrap().kind(),
            io::ErrorKind::AddrInUse
        );
        let path = listener.path().to_owned();
        drop(listener);
        assert!(!path.exists());
        assert!(LocalListener::bind(runtime.path()).is_ok());
    }

    #[test]
    fn replaces_a_stale_socket() {
        let runtime = runtime();
        let initial = LocalListener::bind(runtime.path()).unwrap();
        let path = initial.path().to_owned();
        drop(initial);
        let stale = UnixListener::bind(&path).unwrap();
        drop(stale);
        assert!(path.exists());
        let listener = LocalListener::bind(runtime.path()).unwrap();
        assert!(connect(runtime.path()).is_ok());
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn dropping_the_listener_preserves_a_replacement_socket() {
        let runtime = runtime();
        let listener = LocalListener::bind(runtime.path()).unwrap();
        let path = listener.path().to_owned();
        fs::remove_file(&path).unwrap();
        let _replacement = UnixListener::bind(&path).unwrap();

        drop(listener);

        assert!(fs::symlink_metadata(path).unwrap().file_type().is_socket());
    }

    #[test]
    fn refuses_a_regular_file_at_the_socket_path() {
        let runtime = runtime();
        let listener = LocalListener::bind(runtime.path()).unwrap();
        let path = listener.path().to_owned();
        drop(listener);
        fs::write(&path, b"keep me").unwrap();
        assert_eq!(
            LocalListener::bind(runtime.path()).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&path).unwrap(), b"keep me");
    }

    #[test]
    fn leaves_a_live_socket_without_a_lock_owner_alone() {
        let runtime = runtime();
        let directory = runtime.path().join("term41");
        fs::DirBuilder::new()
            .mode(DIRECTORY_MODE)
            .create(&directory)
            .unwrap();
        let path = directory.join(SOCKET_NAME);
        let live = UnixListener::bind(&path).unwrap();

        assert_eq!(
            LocalListener::bind(runtime.path()).err().unwrap().kind(),
            io::ErrorKind::AddrInUse
        );
        assert!(path.exists());
        live.set_nonblocking(true).unwrap();
        assert!(live.accept().is_ok());
    }

    #[test]
    fn rejects_an_insecure_runtime_directory() {
        let runtime = runtime();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            LocalListener::bind(runtime.path()).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            connect(runtime.path()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn repairs_the_mode_of_a_private_socket_directory_left_by_an_interrupted_start() {
        let runtime = runtime();
        fs::DirBuilder::new()
            .mode(0o000)
            .create(runtime.path().join("term41"))
            .unwrap();

        let listener = LocalListener::bind(runtime.path()).unwrap();
        assert!(connect(runtime.path()).is_ok());
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn connect_returns_would_block_when_the_listen_queue_is_full() {
        let runtime = runtime();
        let directory = runtime.path().join("term41");
        prepare_socket_directory(&directory).unwrap();
        let path = directory.join(SOCKET_NAME);
        let listener =
            net::socket(net::AddressFamily::UNIX, net::SocketType::STREAM, None).unwrap();
        net::bind(&listener, &net::SocketAddrUnix::new(&path).unwrap()).unwrap();
        net::listen(&listener, 0).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(SOCKET_MODE)).unwrap();

        let _first = connect(runtime.path()).unwrap();
        assert_eq!(
            connect(runtime.path()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn rejects_a_peer_with_a_different_uid() {
        let runtime = runtime();
        let _listener = LocalListener::bind(runtime.path()).unwrap();
        let peer = connect(runtime.path()).unwrap();
        assert_eq!(
            verify_peer(&peer, geteuid().as_raw() ^ 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
