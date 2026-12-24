#![allow(clippy::too_many_arguments)]

//! PTY process plumbing for `term41`.
//!
//! Spawns a child process in a PTY, splits the master side into
//! read/write/control handles, and pumps output into a bounded ring buffer so
//! huge bursts of PTY output cannot grow memory without limit.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
#[cfg(all(test, windows))]
use std::io::Read;
#[cfg(all(test, windows))]
use std::io::Write;
use std::sync::Arc;
use std::sync::OnceLock;
#[cfg(test)]
use std::sync::mpsc;
#[cfg(test)]
use std::thread;
#[cfg(any(test, windows))]
use std::time::Duration;
use std::time::Instant;

#[macro_use]
extern crate log;

mod child;
mod paste;
mod reader;
mod runtime;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
mod writer;

#[cfg(unix)]
use std::os::fd::AsRawFd;

use child::ChildGuard;
use child::ChildWatcher;
pub use child::ExitStatus;
pub use child::child_cleanup_pending;
pub use paste::EditKeyRun;
pub use reader::MAX_BUFFER;
pub use reader::MAX_READ_CHUNK;
pub use reader::PtyOutputEnd;
pub use reader::PtyReader;
pub use runtime::ConsumerWake;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;
#[cfg(unix)]
use tokio::sync::Notify;
#[cfg(unix)]
use unix::shell_command;
#[cfg(windows)]
use windows::Command as WindowsCommand;
#[cfg(windows)]
use windows::Console as PlatformMaster;
#[cfg(windows)]
use windows::PtySize;
#[cfg(windows)]
use windows::pty_size;
pub use writer::InputDelivery;
pub use writer::PtyReplyWriter;
pub use writer::PtyWriter;
pub use writer::WriteReservation;

#[cfg(unix)]
type PlatformMaster = pty_process::blocking::Pty;

/// The PTY text area in cells and the dimensions of each cell in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtyGeometry {
    pub cols: u32,
    pub rows: u32,
    pub cell_width: u32,
    pub cell_height: u32,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PtySize {
    rows: u16,
    cols: u16,
    pixel_width: u16,
    pixel_height: u16,
}

#[cfg(any(test, windows))]
const IO_RETRY_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(test)]
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg_attr(windows, derive(Clone))]
pub enum LaunchCommand {
    Argv(Vec<OsString>),
    #[cfg(windows)]
    Cmd(OsString),
}

/// Child process settings. By default, launch the user's shell without hooks
/// and inherit the parent's environment and working directory.
#[derive(Default)]
pub struct PtyLaunchOptions<'a> {
    /// The command to run instead of the user's default shell.
    pub command: Option<LaunchCommand>,
    /// Replace the inherited environment before applying terminal and hook
    /// settings.
    pub environment: Option<&'a [(OsString, OsString)]>,
    pub cwd: Option<std::path::PathBuf>,
    pub shell_hooks: bool,
    pub term_features: Option<String>,
    /// On Unix, set the child's file creation mask without changing the
    /// parent's.
    pub umask: Option<u16>,
}

/// PTY resize and child lifetime control, owned by the render thread.
pub struct Pty {
    child_pid: u32,
    executable: Arc<OsStr>,
    master: Arc<parking_lot::Mutex<PlatformMaster>>,
    sent_size: Arc<parking_lot::Mutex<PtySize>>,
    child_watcher: Arc<ChildWatcher>,
    #[cfg(unix)]
    cancel_discard: Arc<Notify>,
    _hooks: Option<hooks41::InstalledHooks>,
}

#[derive(Clone)]
pub struct PtyForeground {
    child_pid: u32,
    executable: Arc<OsStr>,
    #[cfg(unix)]
    master: Arc<parking_lot::Mutex<PlatformMaster>>,
}

impl std::fmt::Debug for PtyForeground {
    fn fmt(
        &self,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        formatter
            .debug_struct("PtyForeground")
            .finish_non_exhaustive()
    }
}

pub use foreground41::JOB_ENDED;
pub use foreground41::JobMonitor;

impl PtyForeground {
    /// The executable selected for the original PTY child.
    pub fn executable(&self) -> &OsStr {
        &self.executable
    }

    /// Best-effort activity only. Never use it to authenticate replies.
    pub fn job_active(
        &self,
        monitor: &mut JobMonitor,
        now: std::time::Instant,
    ) -> Option<bool> {
        monitor.active(self.child_pid, self.process_group(), now)
    }

    /// Whether a job other than the original PTY child owns the foreground.
    #[cfg(unix)]
    pub fn foreground_job_active(&self) -> Option<bool> {
        foreground41::foreground_job_active(self.child_pid, self.process_group())
    }

    /// Read the process group currently receiving input from this PTY.
    pub fn process_group(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            unix::process_group_leader(&self.master.lock())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Local working directory reported by the OS for the foreground group
    /// leader, when the platform and process permit reading it.
    pub fn working_directory(&self) -> Option<std::path::PathBuf> {
        foreground41::working_directory(self.process_group()?).ok()
    }
}

impl Pty {
    /// Spawns a child process in a new PTY with the given grid size. Returns
    /// the resize/child-control half (`Pty`), the write half (`PtyWriter`),
    /// and the read half (`PtyReader`).
    ///
    /// When `command` is `Some`, the first element is the program and the rest
    /// are its arguments; otherwise the user's default shell is launched.
    /// When `environment` is `Some`, use those variables instead of inheriting
    /// this process's environment, before applying terminal and hook settings.
    ///
    /// `data_thread` wakes the output consumer when new data arrives.
    ///
    /// The watcher calls `child_exited` after the child exits.
    ///
    /// Use [`Self::spawn_with_options`] to pass the settings by name.
    pub fn spawn<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<OsString>>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static,
    {
        Self::spawn_with_umask(
            tab_id,
            cols,
            rows,
            cell_width,
            cell_height,
            term_features,
            command,
            environment,
            shell_hooks,
            cwd,
            None,
            data_thread,
            child_exited,
        )
    }

    /// Like [`Self::spawn`], with an optional Unix file creation mask for
    /// the child. The parent keeps its own mask.
    pub fn spawn_with_umask<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<OsString>>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        umask: Option<u16>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static,
    {
        Self::spawn_command(
            tab_id,
            cols,
            rows,
            cell_width,
            cell_height,
            term_features,
            command.map(LaunchCommand::Argv),
            environment,
            shell_hooks,
            cwd,
            umask,
            data_thread,
            child_exited,
        )
    }

    /// Launch an argument vector or a Windows command line with positional
    /// settings. See [`Self::spawn_with_options`] for the named equivalent.
    pub fn spawn_command<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<LaunchCommand>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        umask: Option<u16>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static,
    {
        Self::spawn_with_options(
            tab_id,
            PtyGeometry {
                cols,
                rows,
                cell_width,
                cell_height,
            },
            PtyLaunchOptions {
                term_features,
                command,
                environment,
                shell_hooks,
                cwd,
                umask,
            },
            data_thread,
            child_exited,
        )
    }

    /// Launch a child and return its control, write, and read handles.
    ///
    /// The PTY pump wakes `data_thread` when output arrives. The child
    /// watcher calls `child_exited` after the child exits.
    pub fn spawn_with_options<TabId>(
        tab_id: TabId,
        geometry: PtyGeometry,
        options: PtyLaunchOptions<'_>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static,
    {
        let start_time = std::time::Instant::now();
        let PtyLaunchOptions {
            term_features,
            command,
            environment,
            shell_hooks,
            cwd,
            umask,
        } = options;

        if let Some(dir) = &cwd {
            let metadata = std::fs::metadata(dir).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "Working directory is unavailable: {}: {error}",
                        dir.display()
                    ),
                )
            })?;
            if !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("Not a working directory: {}", dir.display()),
                ));
            }
        }

        let size = pty_size(geometry);
        #[cfg(unix)]
        let (master, slave) = unix::open(size)?;

        let launch = shell_command(command, shell_hooks, environment, cwd.as_deref());
        #[cfg(unix)]
        let launch = launch.map_err(|error| spawn_error(cwd.as_deref(), error));
        let (mut cmd, hooks) = launch?;
        #[cfg(not(unix))]
        let _ = umask;
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // Advertise iTerm2 in TERM_PROGRAM so clients that gate inline-image
        // output on a hardcoded allowlist (viu, chafa, rich, etc.) emit the
        // iTerm2 OSC 1337 protocol - which we now implement. The app
        // would otherwise fall back to half-blocks even though we could
        // render full images.
        cmd.env("TERM_PROGRAM", "iTerm.app");
        cmd.env("TERM_PROGRAM_VERSION", "3.5.0");
        if let Some(features) = term_features {
            cmd.env("TERM_FEATURES", features);
        }
        #[cfg(unix)]
        let (reader, writer) = unix_master_io(&master)?;
        #[cfg(unix)]
        let executable = cmd.get_program().to_owned();
        #[cfg(unix)]
        let cancel_discard = Arc::new(Notify::new());
        let runtime = runtime::io_runtime()?;
        let data_thread = data_thread.into();
        #[cfg(unix)]
        let (child, pty_writer) = {
            let pty_writer = PtyWriter::spawn_unix(writer)?;
            let child = unix::spawn(cmd, slave, umask)
                .map_err(|error| spawn_error(cwd.as_deref(), error))?;
            (ChildGuard::new(child), pty_writer)
        };
        #[cfg(windows)]
        let windows::Session {
            console: master,
            output: reader,
            input: writer,
            process,
            legacy_close: legacy_console,
            executable,
        } = PlatformMaster::spawn(size, cmd).map_err(|error| spawn_error(cwd.as_deref(), error))?;
        #[cfg(windows)]
        let child = ChildGuard::new(process);
        #[cfg(windows)]
        let pty_writer = PtyWriter::spawn_serialized(writer).map_err(child_started_error)?;

        #[cfg(unix)]
        debug!(
            "Spawned child with PID {}, PTY master fd {}.",
            child.id(),
            master.as_raw_fd(),
        );
        #[cfg(not(unix))]
        debug!("Spawned child with PID {}.", child.id());

        let child_pid = child.id();
        let child_exited_at = Arc::new(OnceLock::new());
        let pty_reader = PtyReader::spawn(
            runtime,
            start_time,
            reader,
            #[cfg(unix)]
            cancel_discard.clone(),
            #[cfg(windows)]
            legacy_console,
            data_thread.clone(),
            child_exited_at.clone(),
            pty_writer.input_shutdown(),
        )?;
        let child_watcher = ChildWatcher::spawn(runtime, child, move |status| {
            let _ = child_exited_at.set(Instant::now());
            child_exited(tab_id, status);
            data_thread.notify();
        });

        Ok((
            Self {
                child_pid,
                executable: executable.into(),
                master: Arc::new(parking_lot::Mutex::new(master)),
                sent_size: Arc::new(parking_lot::Mutex::new(size)),
                child_watcher,
                #[cfg(unix)]
                cancel_discard,
                _hooks: hooks,
            },
            pty_writer,
            pty_reader,
        ))
    }

    /// Notify the PTY of a terminal resize.
    pub fn resize(
        &self,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> io::Result<()> {
        self.resize_to(PtyGeometry {
            cols,
            rows,
            cell_width,
            cell_height,
        })
    }

    /// Notify the PTY of a change to the terminal text area or cell dimensions.
    pub fn resize_to(
        &self,
        geometry: PtyGeometry,
    ) -> io::Result<()> {
        resize_master(&self.master, &self.sent_size, pty_size(geometry))
    }

    /// Resize from the terminal worker when a VT command changes the text area.
    pub fn resize_handle(&self) -> impl Fn(u32, u32, u32, u32) -> io::Result<()> + Send + use<> {
        let resize = self.geometry_resize_handle();
        move |cols, rows, cell_width, cell_height| {
            resize(PtyGeometry {
                cols,
                rows,
                cell_width,
                cell_height,
            })
        }
    }

    /// Return a resize callback for the terminal worker.
    pub fn geometry_resize_handle(&self) -> impl Fn(PtyGeometry) -> io::Result<()> + Send + use<> {
        let master = self.master.clone();
        let sent_size = self.sent_size.clone();
        move |geometry| resize_master(&master, &sent_size, pty_size(geometry))
    }

    pub fn is_current_size(
        &self,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> bool {
        self.is_current_geometry(PtyGeometry {
            cols,
            rows,
            cell_width,
            cell_height,
        })
    }

    /// Whether the PTY was opened or last resized to this native size.
    pub fn is_current_geometry(
        &self,
        geometry: PtyGeometry,
    ) -> bool {
        *self.sent_size.lock() == pty_size(geometry)
    }

    pub fn foreground(&self) -> PtyForeground {
        PtyForeground {
            child_pid: self.child_pid,
            executable: self.executable.clone(),
            #[cfg(unix)]
            master: self.master.clone(),
        }
    }

    pub fn shell_prompt_token(&self) -> Option<&str> {
        self._hooks
            .as_ref()
            .and_then(hooks41::InstalledHooks::prompt_token)
    }

    pub fn hooked_shell(&self) -> Option<hooks41::Shell> {
        self._hooks.as_ref().map(hooks41::InstalledHooks::shell)
    }
}

/// A PTY setup error that occurred after the OS started the child.
#[derive(Debug)]
pub struct ChildStartedError(io::Error);

impl std::fmt::Display for ChildStartedError {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "child started, but PTY setup failed: {}", self.0)
    }
}

impl std::error::Error for ChildStartedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[cfg(windows)]
fn child_started_error(error: io::Error) -> io::Error {
    io::Error::other(ChildStartedError(error))
}

fn resize_master(
    master: &parking_lot::Mutex<PlatformMaster>,
    sent_size: &parking_lot::Mutex<PtySize>,
    size: PtySize,
) -> io::Result<()> {
    #[cfg(unix)]
    let resize = |size| unix::resize(&master.lock(), size);
    #[cfg(windows)]
    let resize = |size| master.lock().resize(size);
    send_pty_size(&mut sent_size.lock(), size, resize)
}

fn send_pty_size(
    last_sent: &mut PtySize,
    size: PtySize,
    resize: impl FnOnce(PtySize) -> io::Result<()>,
) -> io::Result<()> {
    if *last_sent != size {
        resize(size)?;
        *last_sent = size;
    }
    Ok(())
}

#[cfg(unix)]
fn pty_size(geometry: PtyGeometry) -> PtySize {
    let PtyGeometry {
        cols,
        rows,
        cell_width,
        cell_height,
    } = geometry;
    // The native winsize fields are 16-bit. Clamp oversized dimensions
    // so they cannot wrap around to a smaller size.
    let max = u32::from(u16::MAX);
    PtySize {
        rows: rows.min(max) as u16,
        cols: cols.min(max) as u16,
        pixel_width: cols.saturating_mul(cell_width).min(max) as u16,
        pixel_height: rows.saturating_mul(cell_height).min(max) as u16,
    }
}

fn spawn_error(
    cwd: Option<&std::path::Path>,
    error: io::Error,
) -> io::Error {
    match cwd {
        Some(dir) => io::Error::new(
            error.kind(),
            format!("Could not start session in {}: {error}", dir.display()),
        ),
        None => error,
    }
}

#[cfg(windows)]
fn shell_command(
    command: Option<LaunchCommand>,
    shell_hooks: bool,
    environment: Option<&[(OsString, OsString)]>,
    cwd: Option<&std::path::Path>,
) -> io::Result<(WindowsCommand, Option<hooks41::InstalledHooks>)> {
    let mode = command.unwrap_or_else(|| LaunchCommand::Argv(Vec::new()));
    let use_hooks = shell_hooks && matches!(&mode, LaunchCommand::Argv(argv) if argv.is_empty());
    let inherited_cwd = (cwd.is_none() && environment.is_none())
        .then(|| std::env::current_dir().ok())
        .flatten();
    let mut launch = WindowsCommand::new(mode, environment, cwd.or(inherited_cwd.as_deref()));
    let hooks = if use_hooks {
        let shell = launch.default_shell_path()?;
        let detection = hooks41::detect_shell_path(Some(&shell));
        match hooks41::install_shell_hooks_from_env(detection, |name| launch.get_env(name)) {
            Ok(hooks) => hooks,
            Err(error) => {
                warn!("{error}; starting the shell without hooks");
                None
            }
        }
    } else {
        None
    };
    if let Some(hooks) = &hooks {
        let command = hooks.command();
        launch.set_argv(command.program.clone(), command.args.iter().cloned());
        for (key, value) in &command.env {
            launch.env(key, value);
        }
    }
    Ok((launch, hooks))
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.child_watcher.stop();
        #[cfg(unix)]
        self.cancel_discard.notify_one();
    }
}

#[cfg(unix)]
fn unix_master_io(master: &PlatformMaster) -> io::Result<(AsyncFd<std::fs::File>, std::fs::File)> {
    use std::os::fd::AsFd;

    let fd = master.as_raw_fd();
    let reader = std::fs::File::from(master.as_fd().try_clone_to_owned()?);
    let writer = reader.try_clone()?;
    // SAFETY: fd is a live descriptor and both fcntl commands take integer
    // arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is live and F_SETFL accepts the integer file status flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let _guard = runtime::io_runtime()?.enter();
    // SAFETY: The File owns the fd. The pump only reads it and never replaces
    // it.
    let reader = unsafe { AsyncFd::register_with_interest(reader, tokio::io::Interest::READABLE) }?;
    Ok((reader, writer))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::time::Duration;
    use std::time::Instant;

    use super::test_support::TEST_GEOMETRY;
    use super::test_support::read_output_until;
    use super::*;
    #[cfg(windows)]
    use crate::reader::EXIT_DRAIN_LIMIT;
    #[cfg(windows)]
    use crate::reader::EXIT_DRAIN_TIMEOUT;
    use crate::reader::LEGACY_CLOSE_GRACE;

    #[cfg(unix)]
    #[test]
    fn invalid_working_directory_is_rejected_before_spawn() {
        let cwd =
            std::env::temp_dir().join(format!("term41-removed-pty-cwd-{}", std::process::id()));
        std::fs::create_dir(&cwd).unwrap();
        assert!(cwd.is_dir());
        std::fs::remove_dir(&cwd).unwrap();
        let environment = [
            ("HOME".into(), std::env::temp_dir().into_os_string()),
            ("SHELL".into(), "/bin/bash".into()),
        ];
        for expected in [io::ErrorKind::NotFound, io::ErrorKind::NotADirectory] {
            if expected == io::ErrorKind::NotADirectory {
                std::fs::File::create_new(&cwd).unwrap();
            }
            for command in [None, Some(vec!["/bin/pwd".into()])] {
                let result = Pty::spawn_with_options(
                    1_u64,
                    TEST_GEOMETRY,
                    PtyLaunchOptions {
                        command: command.map(LaunchCommand::Argv),
                        environment: Some(&environment),
                        shell_hooks: true,
                        cwd: Some(cwd.clone()),
                        ..PtyLaunchOptions::default()
                    },
                    ConsumerWake::default(),
                    |_, _| {},
                );
                assert!(matches!(result, Err(error) if error.kind() == expected));
            }
        }
        std::fs::remove_file(cwd).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_spawn_does_not_fall_back_from_a_removed_working_directory() {
        let cwd =
            std::env::temp_dir().join(format!("term41-native-pty-cwd-{}", std::process::id()));
        std::fs::create_dir(&cwd).unwrap();
        let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/pwd");
        command.current_dir(&cwd).env("HOME", std::env::temp_dir());
        assert!(cwd.is_dir());
        std::fs::remove_dir(&cwd).unwrap();
        assert_eq!(
            unix::spawn(command, slave, None).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_native_spawns_can_resolve_missing_shell_and_home() {
        let barrier = std::sync::Barrier::new(8);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
                    let argv = ["/bin/sh", "-c", "test -n \"$SHELL\" && test -d ."]
                        .map(OsString::from)
                        .to_vec();
                    let (command, _) =
                        shell_command(Some(LaunchCommand::Argv(argv)), false, Some(&[]), None)
                            .unwrap();
                    let mut child = unix::spawn(command, slave, None).unwrap();
                    assert!(child.wait().unwrap().success());
                });
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_script_with_a_missing_interpreter_fails_during_spawn() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("term41-pty-interpreter-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("script");
        std::fs::write(&script, b"#!/term41-test-nonexistent-interpreter\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![script.into_os_string()])),
                cwd: Some(dir.clone()),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            |_, _| {},
        );
        std::fs::remove_dir_all(dir).unwrap();
        let Err(error) = result else {
            panic!("spawn succeeded despite a missing interpreter");
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.downcast::<ChildStartedError>().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn executable_with_separator_uses_launch_directory_and_bare_name_uses_path() {
        use std::os::unix::fs::symlink;

        let cwd = std::env::temp_dir().join(format!("term41-pty-exe-{}", std::process::id()));
        std::fs::create_dir_all(cwd.join("tools")).unwrap();
        std::fs::create_dir_all(cwd.join("lookup/tools")).unwrap();
        symlink("/bin/true", cwd.join("tools/check")).unwrap();
        symlink("/bin/false", cwd.join("lookup/tools/check")).unwrap();
        symlink("/bin/false", cwd.join("lookup/check")).unwrap();
        for (command, success) in [
            ("tools/check", true),
            ("./tools/check", true),
            ("check", false),
        ] {
            let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
            let (command, _) = shell_command(
                Some(LaunchCommand::Argv(vec![command.into()])),
                false,
                Some(&[("PATH".into(), "lookup".into())]),
                Some(&cwd),
            )
            .unwrap();
            let mut child = unix::spawn(command, slave, None).unwrap();
            assert_eq!(child.wait().unwrap().success(), success);
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn default_shell_without_hooks_uses_windows_default_program() {
        let (builder, hooks) = shell_command(None, false, None, None).unwrap();

        assert!(builder.is_default_prog());
        assert!(hooks.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_cmd_default_ignores_shell_when_selecting_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let pwsh = dir.path().join("pwsh.exe");
        std::fs::File::create(&pwsh).unwrap();
        let mut environment = vec![
            ("SHELL".into(), pwsh.into_os_string()),
            ("PATH".into(), dir.path().into()),
        ];
        let (plain, _) = shell_command(None, false, Some(&environment), Some(dir.path())).unwrap();
        let system_cmd = plain.default_shell_path().unwrap();
        assert_eq!(
            std::path::Path::new(&system_cmd).file_name(),
            Some(OsStr::new("cmd.exe"))
        );

        for comspec in [None, Some("cmd"), Some("cmd.exe")] {
            environment.truncate(2);
            environment.extend(comspec.map(|value| ("ComSpec".into(), value.into())));
            let (builder, hooks) =
                shell_command(None, true, Some(&environment), Some(dir.path())).unwrap();
            assert!(builder.is_default_prog());
            assert!(hooks.is_none());
            assert_eq!(builder.default_shell_path().unwrap(), system_cmd);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_powershell_hooks_use_resolved_comspec() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        let pwsh = tools.join("pwsh.exe");
        std::fs::File::create(&pwsh).unwrap();
        let absolute = tools.join("pwsh");

        for comspec in [
            OsStr::new("pwsh"),
            OsStr::new(r".\tools\pwsh"),
            absolute.as_os_str(),
        ] {
            let environment = [
                ("SHELL".into(), "cmd.exe".into()),
                ("CoMsPeC".into(), comspec.into()),
                ("PATH".into(), "tools".into()),
                ("PATHEXT".into(), ".exe".into()),
            ];
            let (plain, _) =
                shell_command(None, false, Some(&environment), Some(dir.path())).unwrap();
            let (hooked, hooks) =
                shell_command(None, true, Some(&environment), Some(dir.path())).unwrap();
            let resolved = plain.default_shell_path().unwrap();
            assert_eq!(std::path::Path::new(&resolved), pwsh);
            assert_eq!(hooks.unwrap().command().program, resolved);
            assert_eq!(hooked.get_argv().first(), Some(&resolved));
            assert!(hooked.get_env("TERM41_POWERSHELL_HOOK").is_some());
        }
    }

    #[cfg(unix)]
    #[test]
    fn stale_inherited_shell_uses_account_shell_with_hooks() {
        const CHILD: &str = "TERM41_TEST_STALE_INHERITED_SHELL";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::stale_inherited_shell_uses_account_shell_with_hooks",
                ])
                .current_dir(dir.path())
                .env(CHILD, "1")
                .env("HOME", dir.path())
                .env("SHELL", dir.path().join("fish"))
                .env_remove("POSIXLY_CORRECT")
                .env_remove("SHELLOPTS")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let (account, _) =
            shell_command(None, false, Some(&[]), Some(std::path::Path::new("/"))).unwrap();
        let expected = account.get_program();
        let (plain, _) = shell_command(None, false, None, None).unwrap();
        assert_eq!(plain.get_program(), expected);
        let (hooked, hooks) = shell_command(None, true, None, None).unwrap();
        match hooks41::detect_shell_path(Some(expected)) {
            hooks41::ShellDetection::Supported { .. } => {
                assert_eq!(hooks.unwrap().command().program, expected);
                assert_eq!(hooked.get_program(), expected);
                assert_eq!(command_env(&hooked, "SHELL"), Some(expected));
            }
            _ => {
                assert!(hooks.is_none());
                assert_eq!(hooked.get_program(), expected);
                assert_eq!(hooked.get_args().len(), 0);
            }
        }
        let result = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                shell_hooks: true,
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            |_, _| {},
        );
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_shell_resolves_using_launch_directory_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(cwd.join("tools")).unwrap();
        let bash = cwd.join("tools/bash");
        std::os::unix::fs::symlink("/bin/sh", &bash).unwrap();

        for shell in ["bash", "./tools/bash"] {
            let environment = [
                ("SHELL".into(), shell.into()),
                ("PATH".into(), "tools".into()),
                ("HOME".into(), dir.path().into()),
            ];
            let (plain, _) = shell_command(None, false, Some(&environment), Some(&cwd)).unwrap();
            let (hooked, hooks) =
                shell_command(None, true, Some(&environment), Some(&cwd)).unwrap();
            let resolved = plain.get_program();
            assert_eq!(std::path::Path::new(resolved), bash);
            assert_eq!(hooks.unwrap().command().program, resolved);
            assert_eq!(command_env(&hooked, "SHELL"), Some(resolved));
        }
    }

    #[cfg(unix)]
    fn command_env<'a>(
        command: &'a std::process::Command,
        name: &str,
    ) -> Option<&'a OsStr> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value)
    }

    #[cfg(unix)]
    #[test]
    fn bash_hooks_use_the_inherited_environment_only_when_requested() {
        const CHILD: &str = "TERM41_TEST_INHERITED_HOOK_ENV";
        const VALUE: &str = "inherited startup";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::bash_hooks_use_the_inherited_environment_only_when_requested",
                ])
                .env(CHILD, "1")
                .env("SHELL", "/bin/bash")
                .env("ENV", VALUE)
                .env_remove("POSIXLY_CORRECT")
                .env_remove("SHELLOPTS")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let detection = hooks41::detect_current_shell();
        let direct = hooks41::install_shell_hooks(detection).unwrap().unwrap();
        let (inherited, hooks) = shell_command(None, true, None, None).unwrap();
        assert_eq!(hooks.unwrap().shell(), hooks41::Shell::Bash);
        assert_eq!(
            command_env(&inherited, "__TERM41_BASH_ENV_VALUE"),
            Some(OsStr::new(VALUE))
        );
        assert!(
            direct
                .command()
                .env
                .iter()
                .any(|(key, value)| { key == "__TERM41_BASH_ENV_VALUE" && value == VALUE })
        );

        let environment = [("SHELL".into(), "/bin/bash".into())];
        let (forwarded, hooks) = shell_command(None, true, Some(&environment), None).unwrap();
        assert_eq!(hooks.unwrap().shell(), hooks41::Shell::Bash);
        assert_eq!(
            command_env(&forwarded, "__TERM41_BASH_ENV_SET"),
            Some(OsStr::new("0"))
        );
        assert_eq!(
            command_env(&forwarded, "__TERM41_BASH_ENV_VALUE"),
            Some(OsStr::new(""))
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_hooks_use_the_forwarded_environment() {
        let mut environment = vec![
            ("SHELL".into(), "/bin/bash".into()),
            ("ENV".into(), "forwarded startup".into()),
            ("SHELLOPTS".into(), "pipefail".into()),
            ("BASHOPTS".into(), "extglob:inherit_errexit".into()),
        ];
        let (builder, hooks) = shell_command(None, true, Some(&environment), None).unwrap();
        assert!(hooks.is_some());
        assert_eq!(
            command_env(&builder, "ENV"),
            Some(OsStr::new("${__TERM41_BASH_INIT}"))
        );
        assert_eq!(
            command_env(&builder, "__TERM41_BASH_ENV_VALUE"),
            Some(OsStr::new("forwarded startup"))
        );
        assert_eq!(
            command_env(&builder, "SHELLOPTS"),
            Some(OsStr::new("pipefail"))
        );
        assert_eq!(
            command_env(&builder, "BASHOPTS"),
            Some(OsStr::new("extglob:inherit_errexit"))
        );
        assert_eq!(
            command_env(&builder, "__TERM41_BASH_INHERIT_ERREXIT"),
            Some(OsStr::new("1"))
        );

        environment.push(("POSIXLY_CORRECT".into(), "".into()));
        let (builder, hooks) = shell_command(None, true, Some(&environment), None).unwrap();
        assert!(hooks.is_none());
        assert_eq!(builder.get_args().len(), 0);
        assert_eq!(
            command_env(&builder, "ENV"),
            Some(OsStr::new("forwarded startup"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn explicit_command_ignores_shell_hooks_flag() {
        let environment = [("SHELL".into(), "/missing/bash".into())];
        let (builder, hooks) = shell_command(
            Some(LaunchCommand::Argv(vec![
                "/missing/bash".into(),
                "-i".into(),
            ])),
            true,
            Some(&environment),
            None,
        )
        .unwrap();

        assert_eq!(
            builder.get_argv(),
            &[OsStr::new("/missing/bash"), OsStr::new("-i")]
        );
        assert_eq!(builder.get_env("SHELL"), Some(OsStr::new("/missing/bash")));
        assert!(hooks.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn native_launch_keeps_standard_io_but_does_not_inherit_host_fds() {
        use std::os::fd::FromRawFd;
        use std::os::fd::OwnedFd;

        let source = std::fs::File::open("/dev/null").unwrap();
        let fd = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD, 64) };
        assert!(fd >= 64, "{}", io::Error::last_os_error());
        let inherited = unsafe { OwnedFd::from_raw_fd(fd) };
        assert_eq!(
            unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) },
            0
        );

        let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args([
            "-c",
            &format!("test -t 0 && test -t 1 && test -t 2 && ! test -e /dev/fd/{fd}"),
        ]);
        let mut child = unix::spawn(command, slave, None).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(
            unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) },
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_shell_without_hooks_is_a_login_shell() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".bash_profile");
        std::fs::write(path, "printf '%s' \"$0\" > login-argv0; exit\n").unwrap();
        let environment = [
            ("SHELL".into(), "/bin/bash".into()),
            ("HOME".into(), dir.path().as_os_str().to_owned()),
        ];
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                environment: Some(&environment),
                cwd: Some(dir.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            move |_, status| exit_tx.send(status).unwrap(),
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(
            std::fs::read(dir.path().join("login-argv0")).unwrap(),
            b"-bash"
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_launch_preserves_forwarded_bytes_cwd_and_child_umask() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let home = dir.path().join(OsString::from_vec(b"home-\xff".to_vec()));
        #[cfg(not(target_os = "linux"))]
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let output = home.join("result");
        let environment = [
            ("HOME".into(), home.as_os_str().to_owned()),
            ("PATH".into(), "/bin".into()),
            ("FORWARDED".into(), OsString::from_vec(b"env-\xfe".to_vec())),
        ];
        let argv = vec![
            "sh".into(),
            "-c".into(),
            "printf '%s|%s|%s' \"$1\" \"$FORWARDED\" \"${TERM_FEATURES-unset}\" > result".into(),
            "fixture".into(),
            OsString::from_vec(b"arg-\xff".to_vec()),
        ];
        let parent_file = |name| {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            file.metadata().unwrap().permissions().mode() & 0o777
        };
        let parent_mode = parent_file("before");
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(argv)),
                environment: Some(&environment),
                umask: Some(0o177),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            move |_, status| exit_tx.send(status).unwrap(),
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"arg-\xff|env-\xfe|unset");
        assert_eq!(
            std::fs::metadata(output).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(parent_file("after"), parent_mode);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_command_ignores_shell_hooks_flag() {
        let environment = [("SHELL".into(), "/missing/bash".into())];
        let (command, hooks) = shell_command(
            Some(LaunchCommand::Argv(vec!["/bin/sh".into(), "-i".into()])),
            true,
            Some(&environment),
            None,
        )
        .unwrap();
        assert_eq!(command.get_program(), "/bin/sh");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["-i"]);
        assert_eq!(
            command_env(&command, "SHELL"),
            Some(OsStr::new("/missing/bash"))
        );
        assert!(hooks.is_none());
    }

    #[cfg(windows)]
    const ARGV_FIXTURE: [&str; 6] = [
        "",
        "two words",
        "a\"b",
        r#"ends with \"#,
        r#"backslash\"quote"#,
        "%PATH% & |",
    ];

    #[cfg(windows)]
    #[test]
    fn conpty_argv_fixture() {
        if std::env::var_os("TERM41_CONPTY_ARGV_FIXTURE").is_none() {
            return;
        }
        let actual: Vec<_> = std::env::args_os().skip(5).collect();
        assert_eq!(actual, ARGV_FIXTURE.map(OsString::from));
        assert_eq!(std::fs::read("cwd marker").unwrap(), b"expected cwd");
        std::process::exit(37);
    }

    #[cfg(windows)]
    #[test]
    fn conpty_launch_preserves_native_argv_environment_and_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("cwd marker"), b"expected cwd").unwrap();
        let mut argv = vec![std::env::current_exe().unwrap().into_os_string()];
        argv.extend(
            ["--exact", "tests::conpty_argv_fixture", "--nocapture", "--"].map(OsString::from),
        );
        argv.extend(ARGV_FIXTURE.map(OsString::from));
        let mut environment: Vec<_> = std::env::vars_os().collect();
        environment.push(("TERM41_CONPTY_ARGV_FIXTURE".into(), "1".into()));
        let (exited, exit) = mpsc::channel();
        let _session = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(argv)),
                environment: Some(&environment),
                cwd: Some(cwd.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            move |_, status| {
                let _ = exited.send(status.map(|status| status.exit_code()));
            },
        )
        .unwrap();
        assert_eq!(exit.recv_timeout(TEST_TIMEOUT).unwrap(), Some(37));
    }

    #[cfg(windows)]
    #[test]
    fn explicit_cmd_runs_a_quoted_batch_path_with_a_quoted_argument() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("source file.txt"), b"quoted path").unwrap();
        std::fs::write(
            dir.path().join("copy file.cmd"),
            b"@type %1 > \"copied file.txt\"\r\n",
        )
        .unwrap();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Cmd(
                    r#"".\copy file.cmd" "source file.txt""#.into(),
                )),
                shell_hooks: true,
                cwd: Some(dir.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::new()),
            move |id, status| {
                let _ = exit_tx.send((id, status.map(|status| status.exit_code())));
            },
        )
        .unwrap();

        assert_eq!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap(), (42, Some(0)));
        assert_eq!(
            std::fs::read(dir.path().join("copied file.txt")).unwrap(),
            b"quoted path"
        );
    }

    #[test]
    fn child_exit_calls_watcher_callback_with_tab_id() {
        #[derive(Debug, PartialEq, Eq)]
        struct TabId(u64);

        #[cfg(unix)]
        let command = ["/bin/sh", "-c", "exit 0"];
        #[cfg(windows)]
        let command = ["cmd.exe", "/C", "exit 0"];
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            TabId(42),
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                ..Default::default()
            },
            Arc::new(OnceLock::new()),
            move |id, status| {
                let _ = exit_tx.send((id, status.map(|status| status.exit_code())));
            },
        )
        .unwrap();

        assert_eq!(
            exit_rx.recv_timeout(TEST_TIMEOUT).unwrap(),
            (TabId(42), Some(0))
        );
    }

    #[cfg(unix)]
    #[test]
    fn full_output_rings_do_not_block_another_sessions_input() {
        let launch = |script: &str, wake: Arc<Notify>| {
            Pty::spawn_with_options(
                1_u64,
                TEST_GEOMETRY,
                PtyLaunchOptions {
                    command: Some(LaunchCommand::Argv(
                        ["/bin/sh", "-c", script].map(OsString::from).into(),
                    )),
                    ..Default::default()
                },
                wake,
                |_, _| {},
            )
            .unwrap()
        };
        // More stalled consumers than reactor workers. Wait for each ring
        // to fill so the test cannot pass simply by winning a startup race.
        let mut busy: Vec<_> = (0..4)
            .map(|_| launch("exec cat /dev/zero", Arc::default()))
            .collect();
        let deadline = Instant::now() + TEST_TIMEOUT;
        for (_, _, reader) in &mut busy {
            while reader.buffered_output_len() <= MAX_BUFFER {
                assert!(Instant::now() < deadline, "reader did not stage a suffix");
                thread::sleep(Duration::from_millis(1));
            }
        }
        let wake = Arc::new(Notify::new());
        let (_pty, mut writer, mut reader) =
            launch("read -r line; printf 'received:%s' \"$line\"", wake.clone());
        writer.write(b"hello\r").unwrap();
        runtime::io_runtime().unwrap().block_on(async {
            let mut bytes = Vec::new();
            let mut buf = [0; 64];
            loop {
                reader.clear_pending();
                let read = reader.read(&mut buf);
                bytes.extend_from_slice(&buf[..read]);
                if bytes.ends_with(b"received:hello") {
                    break;
                }
                if read == 0 {
                    tokio::time::timeout_at(deadline.into(), wake.notified())
                        .await
                        .expect("no output from the interactive PTY");
                }
            }
        });
    }

    #[test]
    fn native_shell_writes_reads_and_exits() {
        #[cfg(unix)]
        let command = [
            "/bin/sh",
            "-c",
            "printf term41-ready; read -r line; printf 'term41-%s' \"$line\"",
        ];
        #[cfg(windows)]
        let command = ["cmd.exe", "/D", "/Q", "/K", "echo term41-ready"];
        #[cfg(unix)]
        let (input, status) = (b"reply\r".as_slice(), 0);
        #[cfg(windows)]
        let (input, status) = (b"echo term41-r^eply\rexit /B 259\r".as_slice(), 259);
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, mut writer, mut reader) = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::from(thread::current())),
            move |_, status| {
                let _ = exit_tx.send(status.map(|status| status.exit_code()));
            },
        )
        .unwrap();
        let read_until = |reader: &mut PtyReader, marker: &[u8]| {
            let deadline = Instant::now() + TEST_TIMEOUT;
            let mut output = Vec::new();
            loop {
                reader.clear_pending();
                let mut buf = [0; 4096];
                let read = reader.read(&mut buf);
                output.extend_from_slice(&buf[..read]);
                if output.windows(marker.len()).any(|bytes| bytes == marker) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "missing {marker:?} in {output:?}"
                );
                if read == 0 {
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                }
            }
        };
        read_until(&mut reader, b"term41-ready");
        #[cfg(target_os = "linux")]
        assert!(_pty.foreground().process_group().is_some());
        #[cfg(unix)]
        {
            let flags = unsafe { libc::fcntl(_pty.master.lock().as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
        }
        writer.write(input).unwrap();
        read_until(&mut reader, b"term41-reply");
        assert_eq!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap(), Some(status));
        let started = Instant::now();
        let deadline = started + TEST_TIMEOUT + LEGACY_CLOSE_GRACE;
        let mut last_output = started;
        while reader.output_end().is_none() {
            reader.clear_pending();
            let idle = reader.read(&mut [0; 4096]) == 0;
            let now = Instant::now();
            if !idle {
                last_output = now;
            }
            reader.advance_exit_drain(started, last_output, idle, now);
            assert!(now < deadline, "PTY output did not reach EOF");
            if idle && !reader.output_ended() {
                let wake = reader
                    .next_exit_drain_deadline(started, last_output)
                    .map_or(deadline, |wake| wake.min(deadline));
                thread::park_timeout(wake.saturating_duration_since(Instant::now()));
            }
        }
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::Eof));
    }

    #[cfg(unix)]
    #[test]
    fn cutoff_discards_large_descendant_output_with_tab_retained() {
        let dir = tempfile::tempdir().unwrap();
        let command = [
            "/bin/sh",
            "-c",
            r#"
trap '' HUP
(
    while [ ! -f write-late ] && [ -d "$PWD" ]; do sleep 0.02; done
    [ -f write-late ] || exit
    dd if=/dev/zero bs=4096 count=256 2>/dev/null || exit
    : > written
    while [ -d "$PWD" ]; do sleep 0.02; done
) &
printf prefix
"#,
        ];
        let started = Instant::now();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (pty, mut writer, mut reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                cwd: Some(dir.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::from(thread::current())),
            move |_, status| {
                let _ = exit_tx.send(status);
            },
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );

        let deadline = Instant::now() + TEST_TIMEOUT;
        let cutoff = loop {
            if let Some(cutoff) = reader.next_exit_drain_deadline(started, started)
                && reader.buffered_output_len() == b"prefix".len()
            {
                break cutoff;
            }
            assert!(Instant::now() < deadline, "PTY did not buffer the prefix");
            thread::park_timeout(IO_RETRY_INTERVAL);
        };
        assert!(reader.advance_exit_drain(started, started, true, cutoff));
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        std::fs::File::create_new(dir.path().join("write-late")).unwrap();
        let written = dir.path().join("written");
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !written.is_file() {
            assert!(
                Instant::now() < deadline,
                "descendant could not write after cutoff"
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        assert_eq!(
            read_output_until(&mut reader, TEST_TIMEOUT, |_, _| false),
            b"prefix"
        );
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));

        let pump = reader.pump.take().unwrap();
        assert!(
            !pump.is_finished(),
            "descendant should still hold the slave open"
        );
        drop(pty);
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !pump.is_finished() {
            assert!(
                Instant::now() < deadline,
                "discard continued after tab close"
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        runtime::io_runtime().unwrap().block_on(pump).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn default_shell_accepts_missing_and_relative_comspec() {
        let environment = [("SHELL".into(), "pwsh.exe".into())];
        let builder =
            WindowsCommand::new(LaunchCommand::Argv(Vec::new()), Some(&environment), None);
        let shell = builder.default_shell_path().unwrap();
        let shell = std::path::Path::new(&shell);
        assert!(shell.is_absolute() && shell.is_file());
        let cwd =
            std::env::temp_dir().join(format!("term41-unrelated-cmd-cwd-{}", std::process::id()));
        let relative = cwd.join("relative");
        std::fs::create_dir_all(&relative).unwrap();
        let relative_shell = relative.join("cmd.exe");
        std::fs::copy(shell, &relative_shell).unwrap();
        for (comspec, directory, expected_shell) in [
            (None, cwd.as_path(), shell),
            (Some("cmd.exe"), cwd.as_path(), shell),
            (
                Some(r".\cmd.exe"),
                relative.as_path(),
                relative_shell.as_path(),
            ),
        ] {
            let mut builder = builder.clone();
            builder.set_cwd(directory);
            if let Some(comspec) = comspec {
                builder.env("ComSpec", comspec);
            }
            assert_eq!(
                std::path::Path::new(&builder.default_shell_path().unwrap()),
                expected_shell
            );
            let windows::Session {
                console: _console,
                output: _output,
                mut input,
                process,
                executable,
                ..
            } = PlatformMaster::spawn(pty_size(TEST_GEOMETRY), builder).unwrap();
            assert_eq!(std::path::Path::new(&executable), expected_shell);
            input.write_all(b"exit /B 23\r").unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            let status = loop {
                if let Some(status) = process.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "default shell did not exit");
                thread::park_timeout(IO_RETRY_INTERVAL);
            };
            assert_eq!(status.exit_code(), 23);
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(windows)]
    const DESCENDANT_FIXTURE: [&str; 3] =
        ["--exact", "tests::conpty_descendant_fixture", "--nocapture"];

    #[cfg(windows)]
    #[test]
    #[allow(
        clippy::zombie_processes,
        reason = "the console must outlive its first process"
    )]
    fn conpty_descendant_fixture() {
        if std::env::var_os("TERM41_CONPTY_TEST_PARENT").is_some() {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(DESCENDANT_FIXTURE)
                .env_remove("TERM41_CONPTY_TEST_PARENT")
                .spawn()
                .unwrap();
        } else if let Some(ready) = std::env::var_os("TERM41_CONPTY_TEST_READY") {
            if std::env::var_os("TERM41_CONPTY_TEST_QUIET").is_some() {
                let ready = std::path::PathBuf::from(ready);
                std::fs::File::create_new(&ready).unwrap();
                let probe = ready.with_extension("probe");
                let deadline = Instant::now() + TEST_TIMEOUT * 3;
                while Instant::now() < deadline {
                    if probe.is_file() {
                        let mut stdout = std::io::stdout().lock();
                        let line = [b'x'; 4096];
                        for _ in 0..(1024 * 1024 / line.len()) {
                            stdout.write_all(&line).unwrap();
                            stdout.write_all(b"\r\n").unwrap();
                        }
                        stdout.flush().unwrap();
                        std::fs::File::create_new(ready.with_extension("ack")).unwrap();
                        break;
                    }
                    thread::park_timeout(IO_RETRY_INTERVAL);
                }
                return;
            }
            let deadline = Instant::now() + TEST_TIMEOUT;
            while !std::path::Path::new(&ready).is_file() {
                assert!(Instant::now() < deadline);
                thread::park_timeout(IO_RETRY_INTERVAL);
            }
            println!("descendant-output-after-parent-exit");
        }
    }

    #[cfg(windows)]
    fn spawn_conpty_descendant(
        ready: &std::path::Path,
        quiet: bool,
    ) -> (Pty, PtyWriter, PtyReader) {
        let command = std::iter::once(std::env::current_exe().unwrap().into_os_string())
            .chain(DESCENDANT_FIXTURE.map(OsString::from))
            .collect();
        let mut environment: Vec<_> = std::env::vars_os().collect();
        environment.extend([
            ("TERM41_CONPTY_TEST_PARENT".into(), "1".into()),
            (
                "TERM41_CONPTY_TEST_READY".into(),
                ready.as_os_str().to_owned(),
            ),
        ]);
        if quiet {
            environment.push(("TERM41_CONPTY_TEST_QUIET".into(), "1".into()));
        }
        let (exit_tx, exit_rx) = mpsc::channel();
        let session = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command)),
                environment: Some(&environment),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::from(thread::current())),
            move |_, status| exit_tx.send(status).unwrap(),
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );
        session
    }

    #[cfg(windows)]
    #[test]
    fn conpty_drains_descendant_output_after_the_child_exits() {
        let ready =
            std::env::temp_dir().join(format!("term41-conpty-ready-{}", std::process::id()));
        let (_pty, _writer, mut reader) = spawn_conpty_descendant(&ready, false);
        std::fs::File::create_new(&ready).unwrap();
        let marker = b"descendant-output-after-parent-exit";
        let output = read_output_until(&mut reader, EXIT_DRAIN_TIMEOUT, |_, output| {
            output.windows(marker.len()).any(|bytes| bytes == marker)
        });
        std::fs::remove_file(ready).unwrap();
        assert!(output.windows(marker.len()).any(|bytes| bytes == marker));
    }

    #[cfg(windows)]
    #[test]
    fn conpty_forced_cutoff_stops_delivering_io_with_tab_retained() {
        check_conpty_cutoff(false);
    }

    #[cfg(windows)]
    #[test]
    fn released_conpty_cutoff_keeps_the_descendant_alive() {
        check_conpty_cutoff(true);
    }

    #[cfg(windows)]
    #[test]
    fn conpty_cancellation_signaled_before_read_still_wakes_it() {
        let command = WindowsCommand::new(LaunchCommand::Argv(Vec::new()), None, None);
        let windows::Session {
            console: _console,
            mut output,
            input: _input,
            process,
            ..
        } = PlatformMaster::spawn(pty_size(TEST_GEOMETRY), command).unwrap();
        let process = ChildGuard::new(process);
        let cancel = output.stop_handle();
        cancel.cancel();
        let (done, result) = mpsc::channel();
        let pump = thread::spawn(move || {
            let mut data = [0; MAX_READ_CHUNK];
            loop {
                match output.read(&mut data) {
                    Ok(read) if read != 0 => {}
                    outcome => {
                        done.send(outcome).unwrap();
                        break;
                    }
                }
            }
        });
        assert!(matches!(
            result.recv_timeout(TEST_TIMEOUT).unwrap(),
            Err(error) if error.kind() == io::ErrorKind::Interrupted
        ));
        pump.join().unwrap();
        drop(process);
    }

    #[cfg(windows)]
    fn check_conpty_cutoff(require_release: bool) {
        let ready = std::env::temp_dir().join(format!(
            "term41-conpty-quiet-{}-{require_release}",
            std::process::id()
        ));
        let (pty, mut writer, mut reader) = spawn_conpty_descendant(&ready, true);
        let (pump, released) = reader.pump.take().unwrap();
        let writer_worker = writer.worker.take().unwrap();
        let (failed_tx, failed_rx) = mpsc::channel();
        writer.notify_write_failure(move |error| failed_tx.send(error).unwrap());
        let deadline = Instant::now() + TEST_TIMEOUT;
        let started = loop {
            reader.clear_pending();
            reader.read(&mut [0; MAX_READ_CHUNK]);
            if ready.is_file()
                && let Some(exited) = reader.child_exited_at()
            {
                break exited;
            }
            assert!(Instant::now() < deadline, "quiet descendant did not start");
            thread::park_timeout(IO_RETRY_INTERVAL);
        };
        std::fs::remove_file(&ready).unwrap();
        if require_release && !released {
            eprintln!("skipping descendant survival check: ReleasePseudoConsole did not succeed");
            return;
        }
        // Let the pump consume the test harness's setup output and enter its
        // next native read while the descendant stays quiet.
        thread::sleep(Duration::from_millis(100));
        assert!(!pump.is_finished());
        let (attempt, attempted) = mpsc::sync_channel(1);
        writer
            .write_with_permission(&vec![b'x'; 4 * 1024 * 1024], move || {
                let _ = attempt.try_send(());
                true
            })
            .unwrap();
        attempted.recv_timeout(TEST_TIMEOUT).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(reader.advance_exit_drain(started, started, false, started + EXIT_DRAIN_LIMIT));
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        let deadline = Instant::now() + TEST_TIMEOUT;
        while (!released && !pump.is_finished()) || !writer_worker.is_finished() {
            reader.read(&mut [0; MAX_READ_CHUNK]);
            assert!(
                Instant::now() < deadline,
                "native PTY I/O stayed blocked after cutoff (reader finished: {}, writer \
                 finished: {})",
                pump.is_finished(),
                writer_worker.is_finished()
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        writer_worker.join().unwrap();
        assert_eq!(failed_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        if require_release {
            pty.resize_to(PtyGeometry {
                cols: 81,
                ..TEST_GEOMETRY
            })
            .unwrap();
            let probe = ready.with_extension("probe");
            let ack = ready.with_extension("ack");
            std::fs::File::create_new(&probe).unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            while !ack.is_file() {
                assert!(
                    Instant::now() < deadline,
                    "descendant exited at the read cutoff"
                );
                thread::park_timeout(IO_RETRY_INTERVAL);
            }
            assert_eq!(reader.buffered_output_len(), 0);
            std::fs::remove_file(probe).unwrap();
            std::fs::remove_file(ack).unwrap();
        }
        drop((pty, writer));
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !pump.is_finished() {
            assert!(
                Instant::now() < deadline,
                "reader remained active after console drop"
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        pump.join().unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn closing_native_shell_during_output_reaps_the_child() {
        let (closed, finished) = mpsc::channel();
        let worker = thread::spawn(move || {
            let command = [
                "cmd.exe",
                "/D",
                "/Q",
                "/C",
                "for /L %i in (1,1,10000000) do @echo term41-output",
            ];
            let (exit_tx, exit_rx) = mpsc::channel();
            let (pty, writer, mut reader) = Pty::spawn_with_options(
                42u64,
                TEST_GEOMETRY,
                PtyLaunchOptions {
                    command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                    ..PtyLaunchOptions::default()
                },
                Arc::new(OnceLock::from(thread::current())),
                move |_, status| {
                    let _ = exit_tx.send(status);
                },
            )
            .unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            while reader.buffered_output_len() < MAX_BUFFER {
                assert!(
                    Instant::now() < deadline,
                    "expected backpressure from continuous output"
                );
                thread::park_timeout(Duration::from_millis(20));
            }
            drop((reader, writer, pty));
            assert!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap().is_some());
            closed.send(()).unwrap();
        });
        finished
            .recv_timeout(TEST_TIMEOUT * 3)
            .expect("closing a busy ConPTY must complete");
        worker.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_size_reports_text_area_pixels_on_spawn_and_resize() {
        fn native_size(pty: &Pty) -> (u16, u16, u16, u16) {
            let mut size: libc::winsize = unsafe { std::mem::zeroed() };
            let status =
                unsafe { libc::ioctl(pty.master.lock().as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
            assert_eq!(status, 0, "{}", io::Error::last_os_error());
            (size.ws_col, size.ws_row, size.ws_xpixel, size.ws_ypixel)
        }

        let (pty, _writer, _reader) = Pty::spawn_with_options(
            0u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(
                    ["/bin/sh", "-c", "read -r line"].map(OsString::from).into(),
                )),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::new()),
            |_, _| {},
        )
        .unwrap();

        assert_eq!(native_size(&pty), (80, 24, 640, 384));
        let resized = PtyGeometry {
            cols: 100,
            rows: 30,
            ..TEST_GEOMETRY
        };
        pty.resize_to(resized).unwrap();
        assert_eq!(native_size(&pty), (100, 30, 800, 480));
        let new_cells = PtyGeometry {
            cell_width: 9,
            cell_height: 18,
            ..resized
        };
        pty.geometry_resize_handle()(new_cells).unwrap();
        assert_eq!(native_size(&pty), (100, 30, 900, 540));
        pty.resize_to(PtyGeometry {
            cell_width: u32::MAX,
            ..new_cells
        })
        .unwrap();
        assert_eq!(native_size(&pty), (100, 30, u16::MAX, 540));
    }

    #[test]
    fn a_failed_native_resize_leaves_the_size_eligible_for_retry() {
        let mut last_sent = pty_size(TEST_GEOMETRY);
        let requested = pty_size(PtyGeometry {
            cols: 81,
            rows: 25,
            ..TEST_GEOMETRY
        });
        assert!(
            send_pty_size(&mut last_sent, requested, |_| Err(io::Error::other("busy"))).is_err()
        );
        assert_eq!(last_sent, pty_size(TEST_GEOMETRY));
        send_pty_size(&mut last_sent, requested, |size| {
            assert_eq!(size, requested);
            Ok(())
        })
        .unwrap();
        assert_eq!(last_sent, requested);
        send_pty_size(&mut last_sent, requested, |_| panic!("size already sent")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn conpty_resize_caches_the_clamped_cell_dimensions() {
        let mut last_sent = pty_size(TEST_GEOMETRY);
        let requested = pty_size(PtyGeometry {
            cols: u32::MAX,
            rows: 0,
            ..TEST_GEOMETRY
        });
        let clamped = pty_size(PtyGeometry {
            cols: i16::MAX as u32,
            rows: 1,
            ..TEST_GEOMETRY
        });
        send_pty_size(&mut last_sent, requested, |size| {
            assert_eq!(size, clamped);
            Ok(())
        })
        .unwrap();
        assert_eq!(last_sent, clamped);

        let same_native_size = pty_size(PtyGeometry {
            cols: i16::MAX as u32,
            rows: 1,
            cell_width: 1,
            cell_height: 1,
        });
        send_pty_size(&mut last_sent, same_native_size, |_| {
            panic!("size already sent")
        })
        .unwrap();
    }
}
