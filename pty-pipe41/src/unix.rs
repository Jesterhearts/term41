use std::collections::BTreeMap;
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

use pty_process::blocking::Pts;
use pty_process::blocking::Pty;
use tokio::io::unix::AsyncFd;

use crate::ChildGuard;
use crate::ExitStatus;
use crate::LaunchCommand;
use crate::PtySize;
use crate::PtyWriter;
use crate::ReaderSource;
use crate::SpawnedSession;

impl From<std::process::ExitStatus> for ExitStatus {
    fn from(status: std::process::ExitStatus) -> Self {
        if let Some(signal) = status.signal() {
            return match signal_description(signal) {
                Some(name) => Self::with_signal(name),
                None => Self::with_signal(&format!("Signal {signal}")),
            };
        }
        Self::with_exit_code(status.code().map_or(1, |code| code as u32))
    }
}

fn signal_description(signal: libc::c_int) -> Option<&'static str> {
    Some(match signal {
        libc::SIGHUP => "Hangup",
        libc::SIGINT => "Interrupt",
        libc::SIGQUIT => "Quit",
        libc::SIGILL => "Illegal instruction",
        libc::SIGTRAP => "Trace/breakpoint trap",
        libc::SIGABRT => "Aborted",
        libc::SIGBUS => "Bus error",
        libc::SIGFPE => "Floating point exception",
        libc::SIGKILL => "Killed",
        libc::SIGUSR1 => "User defined signal 1",
        libc::SIGSEGV => "Segmentation fault",
        libc::SIGUSR2 => "User defined signal 2",
        libc::SIGPIPE => "Broken pipe",
        libc::SIGALRM => "Alarm clock",
        libc::SIGTERM => "Terminated",
        libc::SIGCHLD => "Child exited",
        libc::SIGCONT => "Continued",
        libc::SIGSTOP => "Stopped (signal)",
        libc::SIGTSTP => "Stopped",
        libc::SIGTTIN => "Stopped (tty input)",
        libc::SIGTTOU => "Stopped (tty output)",
        libc::SIGURG => "Urgent I/O condition",
        libc::SIGXCPU => "CPU time limit exceeded",
        libc::SIGXFSZ => "File size limit exceeded",
        libc::SIGVTALRM => "Virtual timer expired",
        libc::SIGPROF => "Profiling timer expired",
        libc::SIGWINCH => "Window changed",
        libc::SIGIO => "I/O possible",
        libc::SIGSYS => "Bad system call",
        _ => return None,
    })
}

pub(super) fn open(size: PtySize) -> io::Result<(Pty, Pts)> {
    let (master, slave) = pty_process::blocking::open().map_err(pty_error)?;
    #[cfg(target_os = "linux")]
    enable_utf8_input(slave.as_raw_fd())?;
    resize(&master, size)?;
    Ok((master, slave))
}

pub(super) fn spawn_session(
    size: PtySize,
    command: Command,
    umask: Option<u16>,
    cwd: Option<&Path>,
) -> io::Result<SpawnedSession> {
    let (master, slave) = open(size)?;
    let (reader, writer) = master_io(&master)?;
    let writer = PtyWriter::spawn_unix(writer)?;
    let executable = command.get_program().to_owned();
    let child = spawn(command, slave, umask).map_err(|error| crate::spawn_error(cwd, error))?;
    Ok(SpawnedSession {
        master,
        reader: ReaderSource {
            reader,
            discard: Arc::default(),
        },
        writer,
        child: ChildGuard::new(child),
        executable,
    })
}

fn master_io(master: &Pty) -> io::Result<(AsyncFd<std::fs::File>, std::fs::File)> {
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
    let _guard = crate::runtime::io_runtime()?.enter();
    // SAFETY: The File owns the fd. The pump only reads it and never replaces
    // it.
    let reader = unsafe { AsyncFd::register_with_interest(reader, tokio::io::Interest::READABLE) }?;
    Ok((reader, writer))
}

#[cfg(target_os = "linux")]
fn terminal_attributes(fd: RawFd) -> io::Result<libc::termios> {
    let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(fd, attributes.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { attributes.assume_init() })
}

#[cfg(target_os = "linux")]
fn enable_utf8_input(fd: RawFd) -> io::Result<()> {
    let mut attributes = terminal_attributes(fd)?;
    if attributes.c_iflag & libc::IUTF8 == 0 {
        attributes.c_iflag |= libc::IUTF8;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &attributes) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn resize(
    master: &Pty,
    size: PtySize,
) -> io::Result<()> {
    master
        .resize(pty_process::Size::new_with_pixel(
            size.rows,
            size.cols,
            size.pixel_width,
            size.pixel_height,
        ))
        .map_err(pty_error)
}

pub(super) fn process_group_leader(master: &Pty) -> Option<u32> {
    u32::try_from(unsafe { libc::tcgetpgrp(master.as_raw_fd()) })
        .ok()
        .filter(|&pid| pid != 0)
}

fn pty_error(error: pty_process::Error) -> io::Error {
    match error {
        pty_process::Error::Io(error) => error,
        pty_process::Error::Rustix(error) => error.into(),
    }
}

pub(super) fn spawn(
    mut command: Command,
    slave: Pts,
    umask: Option<u16>,
) -> io::Result<Child> {
    #[cfg(target_os = "linux")]
    let fd_limit = (!supports_close_range()).then(inherited_fd_limit);
    #[cfg(not(target_os = "linux"))]
    let fd_limit = Some(inherited_fd_limit());

    unsafe {
        command.pre_exec(move || {
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            mark_inherited_fds_close_on_exec(fd_limit)?;
            if let Some(mask) = umask {
                libc::umask(libc::mode_t::from(mask & 0o777));
            }
            Ok(())
        });
    }
    pty_process::blocking::Command::from(command)
        .spawn(slave)
        .map_err(pty_error)
}

fn inherited_fd_limit() -> RawFd {
    let highest_open = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .max()
        .unwrap_or(2);
    unsafe { libc::getdtablesize() }.max(highest_open.saturating_add(1))
}

#[cfg(target_os = "linux")]
fn supports_close_range() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    // This valid range contains no possible descriptor. Success confirms
    // support for the CLOEXEC flag, which was added after the syscall itself.
    *SUPPORTED.get_or_init(|| close_range_cloexec(u32::MAX) == 0)
}

#[cfg(target_os = "linux")]
fn close_range_cloexec(first: u32) -> libc::c_long {
    unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    }
}

fn mark_inherited_fds_close_on_exec(limit: Option<RawFd>) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let error = if limit.is_none() {
            if close_range_cloexec(3) == 0 {
                return Ok(());
            }
            Some(io::Error::last_os_error())
        } else {
            None
        };
        if mark_proc_fds_close_on_exec()? {
            return Ok(());
        }
        if let Some(error) = error {
            return Err(error);
        }
    }
    for fd in 3..limit.expect("fallback needs a descriptor limit") {
        mark_fd_close_on_exec(fd)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn mark_proc_fds_close_on_exec() -> io::Result<bool> {
    // Scan the child's table, including descriptors opened after the parent's
    // snapshot. open and the raw getdents64 syscall avoid opendir's allocation
    // and readdir's locking after fork. Keep the exec-error pipe open until
    // exec.
    let directory = unsafe {
        libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if directory == -1 {
        return Ok(false);
    }
    let result = mark_proc_fd_entries_close_on_exec(directory);
    unsafe { libc::close(directory) };
    result
}

#[cfg(target_os = "linux")]
fn mark_proc_fd_entries_close_on_exec(directory: RawFd) -> io::Result<bool> {
    // linux_dirent64: inode (8), offset (8), record length (2), type (1), name.
    const NAME_OFFSET: usize = 19;
    let mut buffer = [0_u8; 4096];
    let mut saw_directory = false;
    loop {
        let bytes = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                directory,
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        let mut entries = match bytes {
            0 => return Ok(saw_directory),
            length if length > 0 && length as usize <= buffer.len() => &buffer[..length as usize],
            _ => return Ok(false),
        };
        while entries.len() > NAME_OFFSET {
            let length = usize::from(u16::from_ne_bytes([entries[16], entries[17]]));
            if length <= NAME_OFFSET || length > entries.len() {
                break;
            }
            let Some(nul) = entries[NAME_OFFSET..length]
                .iter()
                .position(|&byte| byte == 0)
            else {
                break;
            };
            let name = &entries[NAME_OFFSET..NAME_OFFSET + nul];
            if !matches!(name, b"." | b"..") {
                let Some(fd) = std::str::from_utf8(name)
                    .ok()
                    .and_then(|name| name.parse::<RawFd>().ok())
                else {
                    return Ok(false);
                };
                if fd == directory {
                    saw_directory = true;
                } else if fd >= 3 {
                    mark_fd_close_on_exec(fd)?;
                }
            }
            entries = &entries[length..];
        }
        if !entries.is_empty() {
            return Ok(false);
        }
    }
}

fn mark_fd_close_on_exec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBADF) {
            return Err(error);
        }
    } else if flags & libc::FD_CLOEXEC == 0
        && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn shell_command(
    command: Option<LaunchCommand>,
    shell_hooks: bool,
    environment: Option<&[(OsString, OsString)]>,
    cwd: Option<&Path>,
) -> io::Result<(Command, Option<hooks41::InstalledHooks>)> {
    let mut env: BTreeMap<_, _> = match environment {
        Some(environment) => environment.iter().cloned().collect(),
        None => std::env::vars_os().collect(),
    };
    let account = std::cell::OnceCell::new();
    let account = || account.get_or_init(account_paths).as_ref();
    let dir = cwd
        .map(Path::to_owned)
        .or_else(|| match environment {
            None => std::env::current_dir().ok(),
            Some(_) => None,
        })
        .or_else(|| env.get(OsStr::new("HOME")).map(PathBuf::from))
        .or_else(|| account().map(|(_, dir)| dir.clone()))
        .unwrap_or_else(|| PathBuf::from("/"));
    let dir = std::path::absolute(dir)?;
    let path = env.get(OsStr::new("PATH")).map(OsString::as_os_str);
    let account_shell = || {
        account()
            .map(|(shell, _)| shell)
            .filter(|shell| shell.is_absolute() && shell.is_file() && executable(shell).is_ok())
            .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::clone)
    };

    let argv = match command {
        Some(LaunchCommand::Argv(argv)) if !argv.is_empty() => Some(argv),
        _ => None,
    };
    let (mut command, hooks) = if let Some(argv) = argv {
        let mut command = Command::new(resolve_executable(&argv[0], &dir, path)?);
        command.arg0(&argv[0]).args(&argv[1..]);
        env.entry("SHELL".into())
            .or_insert_with(|| account_shell().into_os_string());
        (command, None)
    } else {
        let shell = env
            .get(OsStr::new("SHELL"))
            .filter(|shell| !shell.is_empty())
            .and_then(|shell| match resolve_executable(shell, &dir, path) {
                Ok(path) if path.is_file() => Some(path),
                Ok(path) => {
                    warn!(
                        "$SHELL={path:?} is not a regular file, falling back to password db lookup"
                    );
                    None
                }
                Err(error) => {
                    warn!("Invalid $SHELL={shell:?}: {error}; falling back to password db lookup");
                    None
                }
            })
            .unwrap_or_else(account_shell);
        let hooks = if shell_hooks {
            let get = |key| env.get(OsStr::new(key)).map(OsString::as_os_str);
            crate::install_hooks(
                shell.as_os_str(),
                hooks41::HookEnvironment {
                    zdotdir: get("ZDOTDIR"),
                    bash_env: get("ENV"),
                    posixly_correct: get("POSIXLY_CORRECT"),
                    shellopts: get("SHELLOPTS"),
                    bashopts: get("BASHOPTS"),
                },
            )
        } else {
            None
        };
        let command = if let Some(hooks) = &hooks {
            let launch = hooks.command();
            let mut command = Command::new(&launch.program);
            command.args(&launch.args);
            env.insert("SHELL".into(), launch.program.clone());
            env.extend(launch.env.iter().cloned());
            command
        } else {
            let mut command = Command::new(&shell);
            let mut argv0 = OsString::from("-");
            argv0.push(shell.file_name().unwrap_or(shell.as_os_str()));
            command.arg0(argv0);
            env.insert("SHELL".into(), shell.into_os_string());
            command
        };
        (command, hooks)
    };
    let pwd = launch_pwd(&dir, env.remove(OsStr::new("PWD")));
    command
        .current_dir(dir)
        .env_clear()
        .envs(env)
        .env("PWD", pwd);
    Ok((command, hooks))
}

fn launch_pwd(
    dir: &Path,
    inherited: Option<OsString>,
) -> OsString {
    if let Some(pwd) = inherited {
        let path = Path::new(&pwd);
        if has_logical_pwd_spelling(path) && (path == dir || same_directory(path, dir)) {
            return pwd;
        }
    }
    if !has_logical_pwd_spelling(dir)
        && let Ok(physical) = dir.canonicalize()
    {
        // Resolve `..` through symlinks just as chdir does.
        return physical.into_os_string();
    }
    dir.as_os_str().to_owned()
}

fn has_logical_pwd_spelling(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .as_os_str()
            .as_bytes()
            .split(|&byte| byte == b'/')
            .any(|part| matches!(part, b"." | b".."))
}

fn same_directory(
    first: &Path,
    second: &Path,
) -> bool {
    let (Ok(first), Ok(second)) = (first.metadata(), second.metadata()) else {
        return false;
    };
    first.is_dir() && first.dev() == second.dev() && first.ino() == second.ino()
}

fn default_exec_path() -> &'static OsStr {
    OsStr::new(if cfg!(target_vendor = "apple") {
        "/usr/bin:/bin"
    } else if cfg!(all(target_os = "linux", target_env = "musl")) {
        "/usr/local/bin:/bin:/usr/bin"
    } else {
        "/bin:/usr/bin"
    })
}

fn resolve_executable(
    exe: &OsStr,
    dir: &Path,
    path: Option<&OsStr>,
) -> io::Result<PathBuf> {
    if !exe.is_empty() && exe.as_bytes().contains(&b'/') {
        let candidate = dir.join(exe);
        executable(&candidate).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Unable to spawn {}: {error}", candidate.display()),
            )
        })?;
        return Ok(candidate);
    }
    // Only an absent PATH uses the default. An empty PATH searches the launch
    // directory.
    let path = path.unwrap_or(default_exec_path());
    let mut failure = io::ErrorKind::NotFound;
    if !exe.is_empty() {
        for entry in std::env::split_paths(path) {
            let candidate = dir.join(entry).join(exe);
            match executable(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => failure = error.kind(),
            }
        }
    }
    Err(io::Error::new(
        failure,
        format!("Unable to spawn {exe:?}: no executable found in PATH {path:?}"),
    ))
}

fn executable(path: &Path) -> io::Result<()> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    if path.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if unsafe { libc::access(name.as_ptr(), libc::X_OK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn account_paths() -> Option<(PathBuf, PathBuf)> {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        match status {
            0 if !result.is_null() => {
                let entry = unsafe { entry.assume_init() };
                let read_path = |path: *const libc::c_char| {
                    if path.is_null() {
                        PathBuf::new()
                    } else {
                        PathBuf::from(OsString::from_vec(
                            unsafe { CStr::from_ptr(path) }.to_bytes().to_vec(),
                        ))
                    }
                };
                return Some((read_path(entry.pw_shell), read_path(entry.pw_dir)));
            }
            libc::ERANGE if buffer.len() < 1024 * 1024 => buffer.resize(buffer.len() * 2, 0),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_fd_fallback_marks_descriptors_opened_in_the_child() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let source = file.as_file().as_raw_fd();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"
                for fd in /proc/self/fd/*; do
                    if [ "$fd" -ef "$1" ]; then exit 1; fi
                done
                printf 'child ran'
                "#,
                "sh",
            ])
            .arg(file.path());
        unsafe {
            command.pre_exec(move || {
                let inherited = libc::fcntl(source, libc::F_DUPFD, 64);
                if inherited == -1 {
                    return Err(io::Error::last_os_error());
                }
                if !mark_proc_fds_close_on_exec()? {
                    return Err(io::Error::from_raw_os_error(libc::ENOSYS));
                }
                let flags = libc::fcntl(inherited, libc::F_GETFD);
                if flags == -1 {
                    return Err(io::Error::last_os_error());
                }
                if flags & libc::FD_CLOEXEC == 0 {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"child ran");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn canonical_erase_removes_a_whole_utf8_character() {
        use std::io::Read;
        use std::io::Write;
        use std::os::fd::AsFd;

        let (mut master, slave) = open(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
        let attributes = terminal_attributes(slave.as_raw_fd()).unwrap();
        assert_ne!(attributes.c_lflag & libc::ICANON, 0);
        let erase = attributes.c_cc[libc::VERASE];
        master.write_all("aé".as_bytes()).unwrap();
        master.write_all(&[erase, b'\n']).unwrap();

        let mut ready = libc::pollfd {
            fd: slave.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 2000) }, 1);
        assert_ne!(ready.revents & libc::POLLIN, 0);
        let mut slave = std::fs::File::from(slave.as_fd().try_clone_to_owned().unwrap());
        let mut line = [0; 16];
        let len = slave.read(&mut line).unwrap();
        assert_eq!(&line[..len], b"a\n");
    }

    #[test]
    fn absent_path_finds_system_command_without_setting_child_path() {
        let cwd = tempfile::tempdir().unwrap();
        let (command, hooks) = shell_command(
            Some(LaunchCommand::Argv(vec!["printenv".into(), "PATH".into()])),
            true,
            Some(&[]),
            Some(cwd.path()),
        )
        .unwrap();
        assert!(hooks.is_none());
        assert!(Path::new(command.get_program()).is_absolute());
        assert!(!command.get_envs().any(|(key, _)| key == "PATH"));

        let (_master, slave) = open(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
        let mut child = spawn(command, slave, None).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(1));
    }

    #[test]
    fn shell_and_explicit_program_use_same_path_lookup() {
        let cwd = tempfile::tempdir().unwrap();
        let local_bash = cwd.path().join("bash");
        std::os::unix::fs::symlink("/bin/sh", &local_bash).unwrap();

        for (path, shell_name) in [(None, "sh"), (Some(OsStr::new("")), "bash")] {
            let mut environment = vec![("SHELL".into(), shell_name.into())];
            environment.extend(path.map(|path| ("PATH".into(), path.to_owned())));
            let (explicit, _) = shell_command(
                Some(LaunchCommand::Argv(vec![shell_name.into()])),
                false,
                Some(&environment),
                Some(cwd.path()),
            )
            .unwrap();
            assert_eq!(
                explicit.get_program() == local_bash.as_os_str(),
                path.is_some()
            );
            for enable_hooks in [false, true] {
                let (shell, hooks) =
                    shell_command(None, enable_hooks, Some(&environment), Some(cwd.path()))
                        .unwrap();
                assert_eq!(shell.get_program(), explicit.get_program(), "PATH={path:?}");
                assert_eq!(
                    hooks.is_some(),
                    enable_hooks && path.is_some(),
                    "PATH={path:?}"
                );
                assert_eq!(
                    shell
                        .get_envs()
                        .find(|(key, _)| *key == "PATH")
                        .and_then(|(_, value)| value),
                    path
                );
            }
        }
    }

    #[test]
    fn child_pwd_matches_the_launch_directory_and_preserves_logical_paths() {
        let root = tempfile::tempdir().unwrap();
        let physical = root.path().join("physical");
        let logical = root.path().join("logical");
        std::fs::create_dir(&physical).unwrap();
        std::os::unix::fs::symlink(&physical, &logical).unwrap();
        let parent_via_link = logical.join("..");
        let physical_parent = root.path().canonicalize().unwrap();

        for (dir, inherited, expected) in [
            (&physical, Some(root.path()), &physical),
            (&physical, None, &physical),
            (&physical, Some(Path::new("physical")), &physical),
            (&physical, Some(logical.as_path()), &logical),
            (&logical, Some(root.path()), &logical),
            (&parent_via_link, None, &physical_parent),
        ] {
            let environment: Vec<_> = inherited
                .map(|pwd| ("PWD".into(), pwd.as_os_str().to_owned()))
                .into_iter()
                .collect();
            let (mut command, _) = shell_command(
                Some(LaunchCommand::Argv(vec!["printenv".into(), "PWD".into()])),
                false,
                Some(&environment),
                Some(dir),
            )
            .unwrap();
            let output = command.output().unwrap();
            assert!(output.status.success());
            assert_eq!(
                output.stdout.strip_suffix(b"\n"),
                Some(expected.as_os_str().as_bytes()),
                "cwd={dir:?}, inherited PWD={inherited:?}"
            );
        }
    }

    #[test]
    fn empty_path_searches_only_the_launch_directory() {
        let cwd = tempfile::tempdir().unwrap();
        let name = "term41-cwd-only-fixture";
        let executable = cwd.path().join(name);
        std::os::unix::fs::symlink("/bin/true", &executable).unwrap();
        let launch = |name: &str, environment: &[(OsString, OsString)]| {
            shell_command(
                Some(LaunchCommand::Argv(vec![name.into()])),
                false,
                Some(environment),
                Some(cwd.path()),
            )
        };
        let empty_path = [("PATH".into(), OsString::new())];
        let (command, _) = launch(name, &empty_path).unwrap();
        assert_eq!(command.get_program(), executable.as_os_str());
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "PATH" && value == Some(OsStr::new("")))
        );
        assert_eq!(
            launch("true", &empty_path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            launch(name, &[]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
