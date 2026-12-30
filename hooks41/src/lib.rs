#![deny(unsafe_code)]

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

mod bash;
mod fish;
mod nushell;
mod powershell;
mod zsh;

pub use utils41::ShellKind as Shell;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellDetection {
    Supported { shell: Shell, path: OsString },
    Unsupported { name: String, path: OsString },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookedCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

#[derive(Debug)]
pub struct InstalledHooks {
    shell: Shell,
    command: HookedCommand,
    temp_dir: Option<PathBuf>,
    temp_lock: Option<fs::File>,
    prompt_token: Option<String>,
}

impl InstalledHooks {
    pub fn shell(&self) -> Shell {
        self.shell
    }

    pub fn command(&self) -> &HookedCommand {
        &self.command
    }

    pub fn prompt_token(&self) -> Option<&str> {
        self.prompt_token.as_deref()
    }
}

impl Drop for InstalledHooks {
    fn drop(&mut self) {
        drop(self.temp_lock.take());
        if let Some(temp_dir) = &self.temp_dir {
            let _ = fs::remove_dir_all(temp_dir);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HookInstallError {
    #[error("failed to install shell hooks: {0}")]
    Io(io::Error),
}

impl From<io::Error> for HookInstallError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn detect_current_shell() -> ShellDetection {
    detect_shell_path(utils41::default_shell_path(|name| std::env::var_os(name)).as_deref())
}

pub fn detect_shell_path(shell: Option<&OsStr>) -> ShellDetection {
    let Some(path) = shell else {
        return ShellDetection::Unknown;
    };
    let name = shell_name(path);
    let shell = utils41::detect_shell_kind(path);
    match (shell, name) {
        (Some(shell), _) => ShellDetection::Supported {
            shell,
            path: path.to_owned(),
        },
        (None, Some(name)) => ShellDetection::Unsupported {
            name,
            path: path.to_owned(),
        },
        (None, None) => ShellDetection::Unknown,
    }
}

pub fn install_shell_hooks(
    detection: ShellDetection
) -> Result<Option<InstalledHooks>, HookInstallError> {
    install_shell_hooks_from_env(detection, |name| std::env::var_os(name))
}

/// Install hooks using values from the environment the shell will receive.
pub fn install_shell_hooks_from_env<T: AsRef<OsStr>>(
    detection: ShellDetection,
    mut get: impl FnMut(&str) -> Option<T>,
) -> Result<Option<InstalledHooks>, HookInstallError> {
    let zdotdir = get("ZDOTDIR");
    let bash_env = get("ENV");
    let posixly_correct = get("POSIXLY_CORRECT");
    let shellopts = get("SHELLOPTS");
    let bashopts = get("BASHOPTS");
    install_shell_hooks_with_environment(
        detection,
        HookEnvironment {
            zdotdir: zdotdir.as_ref().map(AsRef::as_ref),
            bash_env: bash_env.as_ref().map(AsRef::as_ref),
            posixly_correct: posixly_correct.as_ref().map(AsRef::as_ref),
            shellopts: shellopts.as_ref().map(AsRef::as_ref),
            bashopts: bashopts.as_ref().map(AsRef::as_ref),
        },
    )
}

#[derive(Default)]
pub struct HookEnvironment<'a> {
    pub zdotdir: Option<&'a OsStr>,
    pub bash_env: Option<&'a OsStr>,
    pub posixly_correct: Option<&'a OsStr>,
    pub shellopts: Option<&'a OsStr>,
    pub bashopts: Option<&'a OsStr>,
}

pub fn install_shell_hooks_with_environment(
    detection: ShellDetection,
    environment: HookEnvironment<'_>,
) -> Result<Option<InstalledHooks>, HookInstallError> {
    let (shell, path) = match detection {
        ShellDetection::Supported { shell, path } => (shell, path),
        ShellDetection::Unsupported { name, .. } => {
            log::warn!("shell hooks unavailable: no hooks for shell {name:?}");
            return Ok(None);
        }
        ShellDetection::Unknown => {
            log::warn!("shell hooks unavailable: could not identify current shell");
            return Ok(None);
        }
    };
    let hooks = match shell {
        Shell::Bash if bash::uses_native_posix_startup(&environment) => return Ok(None),
        Shell::Bash => install_script_hooks(shell, path, |dir, path, token| {
            bash::install(dir, path, token, &environment)
        })?,
        Shell::Zsh => install_script_hooks(shell, path, |dir, path, token| {
            zsh::install(dir, path, token, environment.zdotdir)
        })?,
        Shell::Fish => install_script_hooks(shell, path, fish::install)?,
        Shell::PowerShell => install_script_hooks(shell, path, powershell::install)?,
        Shell::Nushell => InstalledHooks {
            shell,
            command: nushell::install(path),
            temp_dir: None,
            temp_lock: None,
            prompt_token: None,
        },
    };
    Ok(Some(hooks))
}

fn install_script_hooks(
    shell: Shell,
    path: OsString,
    installer: impl FnOnce(&Path, OsString, &str) -> io::Result<HookedCommand>,
) -> io::Result<InstalledHooks> {
    let temp_dir = create_temp_dir()?;
    let mut hooks = InstalledHooks {
        shell,
        command: HookedCommand {
            program: path,
            args: Vec::new(),
            env: Vec::new(),
        },
        temp_dir: Some(temp_dir),
        temp_lock: None,
        prompt_token: None,
    };
    let temp_dir = hooks.temp_dir.as_deref().unwrap();
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(temp_dir.join(".owner.lock"))?;
    lock.lock()?;
    hooks.temp_lock = Some(lock);
    static PRUNE: std::sync::Once = std::sync::Once::new();
    PRUNE.call_once(|| {
        if let Err(error) = spawn_hook_prune(temp_dir, SystemTime::now()) {
            log::warn!("could not schedule shell hook cleanup: {error}");
        }
    });
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|error| io::Error::other(error.to_string()))?;
    use std::fmt::Write;
    let mut token = String::with_capacity(secret.len() * 2);
    for byte in secret {
        write!(&mut token, "{byte:02x}").expect("writing to a String");
    }
    hooks.command = installer(temp_dir, hooks.command.program.clone(), &token)?;
    hooks.prompt_token = Some(token);
    Ok(hooks)
}

fn shell_name(path: &OsStr) -> Option<String> {
    Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .map(|name| name.to_ascii_lowercase())
}

fn create_temp_dir() -> io::Result<PathBuf> {
    // The shell can start in a different working directory.
    let root = std::path::absolute(std::env::temp_dir())?;
    #[cfg(unix)]
    let root = if root.to_str().is_none() {
        // Some hook bootstraps are parsed from Unicode shell source.
        PathBuf::from("/tmp")
    } else {
        root
    };
    if root.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shell hook temporary directory is not valid Unicode",
        ));
    }
    create_temp_dir_in(&root)
}

fn create_temp_dir_in(root: &Path) -> io::Result<PathBuf> {
    let pid = std::process::id();
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    for _ in 0..100 {
        // Keep a decimal suffix so older versions can still prune this
        // directory.
        let id = getrandom::u64().map_err(|error| io::Error::other(error.to_string()))?;
        let path = root.join(format!("term41-hooks-{pid}-{id}"));
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique hook temp directory",
    ))
}

fn spawn_hook_prune(
    current: &Path,
    now: SystemTime,
) -> io::Result<std::thread::JoinHandle<()>> {
    let parent = current.parent().expect("hook directory has a parent");
    let parent = parent.to_owned();
    // The shell can exit and remove its hook directory before cleanup starts.
    #[cfg(unix)]
    let owner = {
        use std::os::unix::fs::MetadataExt;
        current.metadata()?.uid()
    };
    std::thread::Builder::new()
        .name("term41-hook-cleanup".into())
        .spawn(move || {
            prune_hook_directories(
                &parent,
                now,
                #[cfg(unix)]
                owner,
            );
        })
}

fn prune_hook_directories(
    parent: &Path,
    now: SystemTime,
    #[cfg(unix)] owner: u32,
) {
    let Ok(entries) = parent.read_dir() else {
        return;
    };
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let mut lockless = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, id)) = name
            .to_str()
            .and_then(|name| name.strip_prefix("term41-hooks-"))
            .and_then(|suffix| suffix.split_once('-'))
        else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if pid == 0 || id.parse::<u64>().is_err() {
            continue;
        }
        let Ok(metadata) = entry.path().symlink_metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        #[cfg(unix)]
        if metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            continue;
        }
        let path = entry.path();
        let lock_path = path.join(".owner.lock");
        match lock_path.symlink_metadata() {
            // Give another process time to take its lock after creating the
            // file.
            Ok(metadata) if metadata.is_file() && old_enough_to_prune(&metadata, now) => {
                if let Ok(lock) = fs::File::options().read(true).write(true).open(lock_path)
                    && lock.try_lock().is_ok()
                {
                    drop(lock);
                    let _ = fs::remove_dir_all(path);
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && old_enough_to_prune(&metadata, now) =>
            {
                // Older versions did not create locks. Preserve their files
                // for as long as the process named in the directory is alive.
                lockless.push((pid, path));
            }
            _ => {}
        }
    }
    prune_lockless_hook_directories(lockless);
}

fn prune_lockless_hook_directories(directories: Vec<(u32, PathBuf)>) {
    for (pid, path) in directories {
        if process_has_exited(pid) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(unix)]
fn process_has_exited(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return true;
    };
    rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn process_has_exited(pid: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::OwnedHandle;

    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // OpenProcess returns either a handle we own or null.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // Access denied and other failures leave the owner's liveness unknown.
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32);
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    // The owned handle stays open during the wait. Only a signaled process
    // confirms exit, regardless of its exit code.
    unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_OBJECT_0 }
}

#[cfg(not(any(unix, windows)))]
fn process_has_exited(_pid: u32) -> bool {
    false
}

fn old_enough_to_prune(
    metadata: &fs::Metadata,
    now: SystemTime,
) -> bool {
    metadata.modified().is_ok_and(|modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= Duration::from_secs(60))
    })
}

fn write_hook(
    temp_dir: &Path,
    name: &str,
    contents: &str,
    prompt_token: &str,
) -> io::Result<PathBuf> {
    let path = temp_dir.join(name);
    fs::write(&path, render_hook(contents, prompt_token))?;
    Ok(path)
}

fn render_hook(
    template: &str,
    prompt_token: &str,
) -> String {
    // The installed token is hexadecimal and can be inserted into any shell's
    // literals.
    template
        .trim_start()
        .replace("@TERM41_PROMPT_TOKEN@", prompt_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_a_hook_only_tags_markers_with_placeholders() {
        let template = r"printf '\033]133;B\007\033]133;B;term41=@TERM41_PROMPT_TOKEN@\007'";
        assert_eq!(
            render_hook(template, "abc123"),
            r"printf '\033]133;B\007\033]133;B;term41=abc123\007'"
        );
    }

    #[test]
    fn creates_hook_directory_when_all_legacy_suffixes_are_taken() {
        let root = create_temp_dir().unwrap();
        let legacy: Vec<_> = (0..100)
            .map(|id| root.join(format!("term41-hooks-{}-{id}", std::process::id())))
            .collect();
        for path in &legacy {
            fs::create_dir(path).unwrap();
        }

        let result = create_temp_dir_in(&root);
        let new_dir_is_distinct = result
            .as_ref()
            .is_ok_and(|path| path.is_dir() && !legacy.contains(path));
        let legacy_preserved = legacy.iter().all(|path| path.is_dir());
        fs::remove_dir_all(root).unwrap();
        assert!(new_dir_is_distinct, "{result:?}");
        assert!(legacy_preserved);
    }

    #[test]
    fn removes_unlocked_stale_hook_directories_and_preserves_active_ones() {
        let root = create_temp_dir().unwrap();
        let active = root.join("term41-hooks-1-0");
        let stale = create_temp_dir_in(&root).unwrap();
        let current = root.join("current");
        fs::create_dir(&current).unwrap();
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&active).unwrap();
        let write_old_lock = |path: &Path| {
            let file = fs::File::create_new(path.join(".owner.lock")).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
                .unwrap();
            file
        };
        let active_lock = write_old_lock(&active);
        active_lock.lock().unwrap();
        drop(write_old_lock(&stale));

        let legacy_active = root.join(format!("term41-hooks-{}-1", std::process::id()));
        let legacy_stale = root.join("term41-hooks-2147483647-0");
        for path in [&legacy_active, &legacy_stale] {
            builder.create(path).unwrap();
        }

        let now = SystemTime::now();
        spawn_hook_prune(&current, now).unwrap().join().unwrap();
        assert!(legacy_stale.exists());
        let cleanup = spawn_hook_prune(&current, now + Duration::from_secs(60)).unwrap();
        fs::remove_dir(current).unwrap();
        cleanup.join().unwrap();
        let remaining = [active, stale, legacy_active, legacy_stale].map(|path| path.exists());
        drop(active_lock);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(remaining, [true, false, true, false]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_detects_exit_even_when_the_exit_code_is_still_active() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "exit", "259"])
            .spawn()
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(259));
        assert!(process_has_exited(child.id()));
    }

    #[test]
    fn detects_supported_and_unsupported_shells_from_paths() {
        for (path, expected) in [
            (
                "/bin/bash",
                ShellDetection::Supported {
                    shell: Shell::Bash,
                    path: OsString::from("/bin/bash"),
                },
            ),
            (
                "pwsh.exe",
                ShellDetection::Supported {
                    shell: Shell::PowerShell,
                    path: OsString::from("pwsh.exe"),
                },
            ),
            (
                "/usr/bin/nu",
                ShellDetection::Supported {
                    shell: Shell::Nushell,
                    path: OsString::from("/usr/bin/nu"),
                },
            ),
            (
                "nu.exe",
                ShellDetection::Supported {
                    shell: Shell::Nushell,
                    path: OsString::from("nu.exe"),
                },
            ),
            (
                "/bin/dash",
                ShellDetection::Unsupported {
                    name: "dash".to_owned(),
                    path: OsString::from("/bin/dash"),
                },
            ),
        ] {
            assert_eq!(
                detect_shell_path(Some(OsStr::new(path))),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn installed_hooks_retain_the_shell_for_an_aliased_executable() {
        for shell in [Shell::PowerShell, Shell::Nushell] {
            let path = OsString::from("custom-shell");
            let hooks = install_shell_hooks_with_environment(
                ShellDetection::Supported {
                    shell,
                    path: path.clone(),
                },
                HookEnvironment::default(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(hooks.shell(), shell);
            assert_eq!(hooks.command().program, path);
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash and Zsh on PATH; run the shell integration tests explicitly"]
    fn bash_and_zsh_hooks_report_history_paths_and_disabled_state() {
        for (program, hook, enable, history_format) in [
            (
                "bash",
                bash::BASH_HOOK,
                "set -o history; shopt -s cmdhist; shopt -u lithist; unset HISTTIMEFORMAT \
                 histchars",
                "bash-unframed",
            ),
            (
                "bash",
                bash::BASH_HOOK,
                "set -o history; HISTTIMEFORMAT='%s '; histchars='!^#'",
                "bash",
            ),
            (
                "bash",
                bash::BASH_HOOK,
                "set -o history; HISTTIMEFORMAT='%s '; histchars='!^;'",
                "bash=3B",
            ),
            (
                "bash",
                bash::BASH_HOOK,
                "set -o history; shopt -s cmdhist; shopt -u lithist; unset HISTTIMEFORMAT; \
                 histchars='!^é'",
                "bash-unframed=C3",
            ),
            ("zsh", zsh::ZSH_HOOK, "SAVEHIST=10", "zsh"),
        ] {
            let hook = render_hook(hook, "test-token");
            let script = format!(
                "{hook}\n{enable}\nHISTFILE='h\u{f6}ry selected'; __term41_emit_history \
                 /work\nunset HISTFILE; __term41_emit_history /work"
            );
            let output = std::process::Command::new(program)
                .args(["-c", &script])
                .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains(&format!(
                "\x1b]133;H;term41=test-token;{history_format};file://localhost/work/h%C3%B6ry%20selected\x07"
            )));
            assert!(stdout.contains("\x1b]133;H;term41=test-token;disabled\x07"));
        }
    }

    pub(super) struct TempHookDir(PathBuf);

    impl TempHookDir {
        pub(super) fn new() -> Self {
            Self(create_temp_dir().unwrap())
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempHookDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn osc133_markers(stdout: &str) -> Vec<&str> {
        stdout
            .split('\x1b')
            .filter_map(|part| part.strip_prefix("]133;"))
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .filter(|marker| !marker.starts_with("P;") && !marker.starts_with("H;"))
            .collect()
    }

    pub(super) fn osc133_history_markers<'a>(
        stdout: &'a str,
        token: &str,
    ) -> Vec<&'a str> {
        let prefix = format!("]133;H;term41={token};");
        stdout
            .split('\x1b')
            .filter_map(|part| part.strip_prefix(&prefix))
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .collect()
    }
}
