use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

#[cfg(unix)]
use anyhow::Context;
#[cfg(feature = "serde_support")]
use serde_derive::*;

/// Used to deal with Windows having case-insensitive environment variables.
#[derive(Clone, Debug, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde_support", derive(Serialize, Deserialize))]
struct EnvEntry {
    /// Whether or not this environment variable came from the base environment,
    /// as opposed to having been explicitly set by the caller.
    is_from_base_env: bool,

    /// For case-insensitive platforms, the environment variable key in its
    /// preferred casing.
    preferred_key: OsString,

    /// The environment variable value.
    value: OsString,
}

impl EnvEntry {
    fn map_key(k: OsString) -> OsString {
        if cfg!(windows) {
            // Best-effort lowercase transformation of an os string
            match k.to_str() {
                Some(s) => s.to_lowercase().into(),
                None => k,
            }
        } else {
            k
        }
    }
}

#[cfg(unix)]
fn passwd_paths() -> Option<(OsString, OsString)> {
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::ptr;

    const MAX_PASSWD_BYTES: usize = 1024 * 1024;
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = ptr::null_mut();
        // The entry's strings borrow this buffer. Copy them before returning.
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
                let copy_path = |path: *const libc::c_char| {
                    if path.is_null() {
                        OsString::new()
                    } else {
                        OsStr::from_bytes(unsafe { CStr::from_ptr(path) }.to_bytes()).to_owned()
                    }
                };
                return Some((copy_path(entry.pw_shell), copy_path(entry.pw_dir)));
            }
            libc::ERANGE if buffer.len() < MAX_PASSWD_BYTES => buffer.resize(buffer.len() * 2, 0),
            _ => return None,
        }
    }
}

#[cfg(unix)]
fn get_shell() -> String {
    use nix::unistd::access;
    use nix::unistd::AccessFlags;

    if let Some((shell, _)) = passwd_paths() {
        match shell.into_string() {
            Err(_) => log::warn!(
                "passwd database shell could not be represented as utf-8, falling back to /bin/sh"
            ),
            Ok(shell) => {
                if !Path::new(&shell).is_absolute() || !Path::new(&shell).is_file() {
                    log::warn!(
                        "passwd database shell={shell:?} is not an absolute file, falling back to \
                         /bin/sh"
                    );
                } else if let Err(err) = access(Path::new(&shell), AccessFlags::X_OK) {
                    log::warn!(
                        "passwd database shell={shell:?} which is not executable ({err:#}), \
                         falling back to /bin/sh"
                    );
                } else {
                    return shell;
                }
            }
        }
    }
    "/bin/sh".into()
}

fn get_base_env() -> BTreeMap<OsString, EnvEntry> {
    let mut env: BTreeMap<OsString, EnvEntry> = std::env::vars_os()
        .map(|(key, value)| {
            (
                EnvEntry::map_key(key.clone()),
                EnvEntry {
                    is_from_base_env: true,
                    preferred_key: key,
                    value,
                },
            )
        })
        .collect();

    #[cfg(unix)]
    {
        let key = EnvEntry::map_key("SHELL".into());
        // Only set the value of SHELL if it isn't already set
        if !env.contains_key(&key) {
            env.insert(
                EnvEntry::map_key("SHELL".into()),
                EnvEntry {
                    is_from_base_env: true,
                    preferred_key: "SHELL".into(),
                    value: get_shell().into(),
                },
            );
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;

        use winapi::um::processenv::ExpandEnvironmentStringsW;
        use winreg::enums::RegType;
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::enums::HKEY_LOCAL_MACHINE;
        use winreg::types::FromRegValue;
        use winreg::RegKey;
        use winreg::RegValue;

        fn reg_value_to_string(value: &RegValue) -> anyhow::Result<OsString> {
            match value.vtype {
                RegType::REG_EXPAND_SZ => {
                    let src = unsafe {
                        std::slice::from_raw_parts(
                            value.bytes.as_ptr() as *const u16,
                            value.bytes.len() / 2,
                        )
                    };
                    let size =
                        unsafe { ExpandEnvironmentStringsW(src.as_ptr(), std::ptr::null_mut(), 0) };
                    let mut buf = vec![0u16; size as usize + 1];
                    unsafe {
                        ExpandEnvironmentStringsW(src.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
                    };

                    let mut buf = buf.as_slice();
                    while let Some(0) = buf.last() {
                        buf = &buf[0..buf.len() - 1];
                    }
                    Ok(OsString::from_wide(buf))
                }
                _ => Ok(OsString::from_reg_value(value)?),
            }
        }

        if let Ok(sys_env) = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey("System\\CurrentControlSet\\Control\\Session Manager\\Environment")
        {
            for res in sys_env.enum_values() {
                if let Ok((name, value)) = res {
                    if name.to_ascii_lowercase() == "username" {
                        continue;
                    }
                    if let Ok(value) = reg_value_to_string(&value) {
                        log::trace!("adding SYS env: {:?} {:?}", name, value);
                        env.insert(
                            EnvEntry::map_key(name.clone().into()),
                            EnvEntry {
                                is_from_base_env: true,
                                preferred_key: name.into(),
                                value,
                            },
                        );
                    }
                }
            }
        }

        if let Ok(sys_env) = RegKey::predef(HKEY_CURRENT_USER).open_subkey("Environment") {
            for res in sys_env.enum_values() {
                if let Ok((name, value)) = res {
                    if let Ok(value) = reg_value_to_string(&value) {
                        // Merge the system and user paths together
                        let value = if name.to_ascii_lowercase() == "path" {
                            match env.get(&EnvEntry::map_key(name.clone().into())) {
                                Some(entry) => {
                                    let mut result = OsString::new();
                                    result.push(&entry.value);
                                    result.push(";");
                                    result.push(&value);
                                    result
                                }
                                None => value,
                            }
                        } else {
                            value
                        };

                        log::trace!("adding USER env: {:?} {:?}", name, value);
                        env.insert(
                            EnvEntry::map_key(name.clone().into()),
                            EnvEntry {
                                is_from_base_env: true,
                                preferred_key: name.into(),
                                value,
                            },
                        );
                    }
                }
            }
        }
    }

    env
}

/// `CommandBuilder` is used to prepare a command to be spawned into a pty.
/// The interface is intentionally similar to that of `std::process::Command`.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde_support", derive(Serialize, Deserialize))]
pub struct CommandBuilder {
    args: Vec<OsString>,
    #[cfg(windows)]
    #[cfg_attr(feature = "serde_support", serde(skip))]
    cmd_command: Option<OsString>,
    envs: BTreeMap<OsString, EnvEntry>,
    cwd: Option<OsString>,
    #[cfg(unix)]
    pub(crate) umask: Option<libc::mode_t>,
    controlling_tty: bool,
}

impl CommandBuilder {
    /// Create a new builder instance with argv\[0\] set to the specified
    /// program.
    pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
        Self::from_argv(vec![program.as_ref().to_owned()])
    }

    /// Create a new builder instance from a pre-built argument vector
    pub fn from_argv(args: Vec<OsString>) -> Self {
        Self {
            args,
            #[cfg(windows)]
            cmd_command: None,
            envs: get_base_env(),
            cwd: None,
            #[cfg(unix)]
            umask: None,
            controlling_tty: true,
        }
    }

    /// Set whether we should set the pty as the controlling terminal.
    /// The default is true, which is usually what you want, but you
    /// may need to set this to false if you are crossing container
    /// boundaries (eg: flatpak) to workaround issues like:
    /// <https://github.com/flatpak/flatpak/issues/3697>
    /// <https://github.com/flatpak/flatpak/issues/3285>
    pub fn set_controlling_tty(
        &mut self,
        controlling_tty: bool,
    ) {
        self.controlling_tty = controlling_tty;
    }

    pub fn get_controlling_tty(&self) -> bool {
        self.controlling_tty
    }

    /// Create a new builder instance that will run some idea of a default
    /// program.  Such a builder will panic if `arg` is called on it.
    pub fn new_default_prog() -> Self {
        Self::from_argv(Vec::new())
    }

    /// Returns true if this builder was created via `new_default_prog`
    pub fn is_default_prog(&self) -> bool {
        #[cfg(windows)]
        if self.cmd_command.is_some() {
            return false;
        }
        self.args.is_empty()
    }

    /// Append an argument to the current command line.
    /// Will panic if called on a builder created via `new_default_prog`.
    pub fn arg<S: AsRef<OsStr>>(
        &mut self,
        arg: S,
    ) {
        if self.is_default_prog() {
            panic!("attempted to add args to a default_prog builder");
        }
        self.args.push(arg.as_ref().to_owned());
    }

    /// Append a sequence of arguments to the current command line
    pub fn args<I, S>(
        &mut self,
        args: I,
    ) where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.arg(arg);
        }
    }

    pub fn get_argv(&self) -> &Vec<OsString> {
        &self.args
    }

    pub fn get_argv_mut(&mut self) -> &mut Vec<OsString> {
        &mut self.args
    }

    /// Override the value of an environmental variable
    pub fn env<K, V>(
        &mut self,
        key: K,
        value: V,
    ) where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let key: OsString = key.as_ref().into();
        let value: OsString = value.as_ref().into();
        self.envs.insert(
            EnvEntry::map_key(key.clone()),
            EnvEntry {
                is_from_base_env: false,
                preferred_key: key,
                value: value,
            },
        );
    }

    pub fn env_remove<K>(
        &mut self,
        key: K,
    ) where
        K: AsRef<OsStr>,
    {
        let key = key.as_ref().into();
        self.envs.remove(&EnvEntry::map_key(key));
    }

    pub fn env_clear(&mut self) {
        self.envs.clear();
    }

    pub fn get_env<K>(
        &self,
        key: K,
    ) -> Option<&OsStr>
    where
        K: AsRef<OsStr>,
    {
        let key = key.as_ref().into();
        self.envs.get(&EnvEntry::map_key(key)).map(
            |EnvEntry {
                 is_from_base_env: _,
                 preferred_key: _,
                 value,
             }| value.as_os_str(),
        )
    }

    pub fn cwd<D>(
        &mut self,
        dir: D,
    ) where
        D: AsRef<OsStr>,
    {
        self.cwd = Some(dir.as_ref().to_owned());
    }

    pub fn clear_cwd(&mut self) {
        self.cwd.take();
    }

    pub fn get_cwd(&self) -> Option<&OsString> {
        self.cwd.as_ref()
    }

    /// Iterate over the configured environment. Only includes environment
    /// variables set by the caller via `env`, not variables set in the base
    /// environment.
    pub fn iter_extra_env_as_str(&self) -> impl Iterator<Item = (&str, &str)> {
        self.envs.values().filter_map(
            |EnvEntry {
                 is_from_base_env,
                 preferred_key,
                 value,
             }| {
                if *is_from_base_env {
                    None
                } else {
                    let key = preferred_key.to_str()?;
                    let value = value.to_str()?;
                    Some((key, value))
                }
            },
        )
    }

    pub fn iter_full_env_as_str(&self) -> impl Iterator<Item = (&str, &str)> {
        self.envs.values().filter_map(
            |EnvEntry {
                 preferred_key,
                 value,
                 ..
             }| {
                let key = preferred_key.to_str()?;
                let value = value.to_str()?;
                Some((key, value))
            },
        )
    }

    /// Return the configured command and arguments as a single string,
    /// quoted per the unix shell conventions.
    pub fn as_unix_command_line(&self) -> anyhow::Result<String> {
        let mut strs = vec![];
        for arg in &self.args {
            let s = arg
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("argument cannot be represented as utf8"))?;
            strs.push(s);
        }
        Ok(shell_words::join(strs))
    }
}

#[cfg(unix)]
impl CommandBuilder {
    pub fn umask(
        &mut self,
        mask: Option<libc::mode_t>,
    ) {
        self.umask = mask;
    }

    fn resolve_path(&self) -> Option<&OsStr> {
        self.get_env("PATH")
    }

    fn search_path(
        &self,
        exe: &OsStr,
        cwd: &OsStr,
    ) -> anyhow::Result<OsString> {
        use nix::unistd::access;
        use nix::unistd::AccessFlags;

        let exe_path: &Path = exe.as_ref();
        if exe_path.is_relative() {
            let cwd: &Path = cwd.as_ref();
            let mut errors = vec![];

            // If the requested executable is explicitly relative to cwd,
            // then check only there.
            if exe_path.components().count() != 1 || exe.as_encoded_bytes().contains(&b'/') {
                let abs_path = cwd.join(exe_path);

                if abs_path.is_dir() {
                    anyhow::bail!(
                        "Unable to spawn {} because it is a directory",
                        abs_path.display()
                    );
                } else if access(&abs_path, AccessFlags::X_OK).is_ok() {
                    return Ok(abs_path.into_os_string());
                } else if access(&abs_path, AccessFlags::F_OK).is_ok() {
                    anyhow::bail!(
                        "Unable to spawn {} because it is not executable",
                        abs_path.display()
                    );
                }

                anyhow::bail!(
                    "Unable to spawn {} because it does not exist",
                    abs_path.display()
                );
            }

            if let Some(path) = self.resolve_path() {
                for path in std::env::split_paths(&path) {
                    let candidate = cwd.join(&path).join(&exe);

                    if candidate.is_dir() {
                        errors.push(format!("{} exists but is a directory", candidate.display()));
                    } else if access(&candidate, AccessFlags::X_OK).is_ok() {
                        return Ok(candidate.into_os_string());
                    } else if access(&candidate, AccessFlags::F_OK).is_ok() {
                        errors.push(format!(
                            "{} exists but is not executable",
                            candidate.display()
                        ));
                    }
                }
                errors.push(format!("No viable candidates found in PATH {path:?}"));
            } else {
                errors.push("Unable to resolve the PATH".to_string());
            }
            anyhow::bail!(
                "Unable to spawn {} because:\n{}",
                exe_path.display(),
                errors.join(".\n")
            );
        } else if exe_path.is_dir() {
            anyhow::bail!(
                "Unable to spawn {} because it is a directory",
                exe_path.display()
            );
        } else {
            if let Err(err) = access(exe_path, AccessFlags::X_OK) {
                if access(exe_path, AccessFlags::F_OK).is_ok() {
                    anyhow::bail!(
                        "Unable to spawn {} because it is not executable ({err:#})",
                        exe_path.display()
                    );
                } else {
                    anyhow::bail!(
                        "Unable to spawn {} because it doesn't exist on the filesystem ({err:#})",
                        exe_path.display()
                    );
                }
            }

            Ok(exe.to_owned())
        }
    }

    /// Convert the CommandBuilder to a `std::process::Command` instance.
    pub(crate) fn as_command(&self) -> anyhow::Result<std::process::Command> {
        use std::os::unix::process::CommandExt;

        let dir = self.launch_directory()?;
        let (mut cmd, default_shell) = if self.is_default_prog() {
            let shell = self.resolve_default_shell(&dir)?;
            let mut cmd = std::process::Command::new(&shell);

            // Run the shell as a login shell by prefixing the shell's
            // basename with `-` and setting that as argv0
            let mut argv0 = OsString::from("-");
            argv0.push(Path::new(&shell).file_name().unwrap_or(&shell));
            cmd.arg0(argv0);
            (cmd, Some(shell))
        } else {
            let resolved = self.search_path(&self.args[0], dir.as_os_str())?;
            let mut cmd = std::process::Command::new(&resolved);
            cmd.arg0(&self.args[0]);
            cmd.args(&self.args[1..]);
            (cmd, None)
        };

        cmd.current_dir(dir);

        cmd.env_clear();
        cmd.envs(self.envs.values().map(
            |EnvEntry {
                 is_from_base_env: _,
                 preferred_key,
                 value,
             }| (preferred_key.as_os_str(), value.as_os_str()),
        ));

        if let Some(shell) = default_shell {
            cmd.env("SHELL", shell);
        } else if self.get_env("SHELL").is_none() {
            cmd.env("SHELL", get_shell());
        }

        Ok(cmd)
    }

    /// Determine which shell to run.
    /// We take the contents of the $SHELL env var first, then
    /// fall back to looking it up from the password database.
    pub fn get_shell(&self) -> String {
        self.default_shell_path()
            .map(|shell| shell.to_string_lossy().into_owned())
            .unwrap_or_else(|_| get_shell())
    }

    pub fn default_shell_path(&self) -> anyhow::Result<OsString> {
        self.resolve_default_shell(&self.launch_directory()?)
    }

    fn resolve_default_shell(
        &self,
        dir: &Path,
    ) -> anyhow::Result<OsString> {
        if let Some(shell) = self.get_env("SHELL").filter(|shell| !shell.is_empty()) {
            let dir = std::path::absolute(dir)?;
            match self.search_path(shell, dir.as_os_str()) {
                Ok(path) if Path::new(&path).is_file() => return Ok(path),
                Ok(path) => log::warn!(
                    "$SHELL={path:?} is not a regular file, falling back to password db lookup"
                ),
                Err(error) => log::warn!(
                    "Invalid $SHELL={shell:?}: {error}; falling back to password db lookup"
                ),
            }
        }
        Ok(get_shell().into())
    }

    fn launch_directory(&self) -> anyhow::Result<std::path::PathBuf> {
        match &self.cwd {
            Some(dir) => Ok(std::path::absolute(dir)?),
            None => Ok(self.get_home_dir()?.into()),
        }
    }

    fn get_home_dir(&self) -> anyhow::Result<String> {
        if let Some(home_dir) = self.get_env("HOME").and_then(OsStr::to_str) {
            return Ok(home_dir.into());
        }

        match passwd_paths() {
            Some((_, home)) => home
                .into_string()
                .ok()
                .context("failed to resolve home dir: passwd entry is not UTF-8"),
            None => Ok("/".into()),
        }
    }
}

#[cfg(windows)]
fn system_command_prompt() -> anyhow::Result<OsString> {
    use std::os::windows::ffi::OsStringExt;

    use winapi::um::sysinfoapi::GetSystemDirectoryW;

    let mut buffer = vec![0u16; 260];
    loop {
        // On success the length excludes the NUL; when space is
        // insufficient it is the required capacity including the NUL.
        let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if len == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if len < buffer.len() {
            let directory = OsString::from_wide(&buffer[..len]);
            return Ok(Path::new(&directory).join("cmd.exe").into_os_string());
        }
        buffer.resize(len, 0);
    }
}

#[cfg(windows)]
impl CommandBuilder {
    fn executable_candidate(
        &self,
        candidate: &Path,
    ) -> Option<OsString> {
        if candidate.is_file() {
            return Some(candidate.as_os_str().to_owned());
        }
        let extensions = self.get_env("PATHEXT").unwrap_or(OsStr::new(".EXE"));
        std::env::split_paths(extensions).find_map(|extension| {
            let extension = extension.as_os_str();
            let suffix = extension.as_encoded_bytes().strip_prefix(b".")?;
            if suffix.is_empty() || suffix.iter().any(|b| matches!(b, b'/' | b'\\')) {
                return None;
            }
            let mut path = candidate.as_os_str().to_owned();
            path.push(extension);
            Path::new(&path).is_file().then_some(path)
        })
    }

    fn search_path(
        &self,
        exe: &OsStr,
    ) -> anyhow::Result<OsString> {
        let path = Path::new(exe);
        if path.is_absolute() {
            return Ok(self
                .executable_candidate(path)
                .unwrap_or_else(|| exe.to_owned()));
        }
        let cwd = match self.launch_directory() {
            Some(dir) => std::path::absolute(dir)?,
            None => std::env::current_dir()?,
        };
        if path.components().count() != 1
            || exe
                .as_encoded_bytes()
                .iter()
                .any(|b| matches!(b, b'/' | b'\\'))
        {
            let candidate = cwd.join(path);
            anyhow::ensure!(
                candidate.is_absolute(),
                "Ambiguous executable path: {exe:?}"
            );
            return Ok(self
                .executable_candidate(&candidate)
                .unwrap_or_else(|| candidate.into_os_string()));
        }
        if let Some(path) = self.get_env("PATH") {
            for dir in std::env::split_paths(path) {
                let candidate = cwd.join(dir).join(exe);
                if candidate.is_absolute() {
                    if let Some(executable) = self.executable_candidate(&candidate) {
                        return Ok(executable);
                    }
                }
            }
        }
        anyhow::bail!("Unable to find executable {exe:?} in PATH")
    }

    fn launch_directory(&self) -> Option<&OsStr> {
        self.cwd.as_deref().or_else(|| {
            self.get_env("USERPROFILE")
                .filter(|path| Path::new(path).is_dir())
        })
    }

    pub(crate) fn current_directory(&self) -> Option<Vec<u16>> {
        self.launch_directory().map(|dir| {
            let mut wide = vec![];

            if Path::new(dir).is_relative() {
                if let Ok(ccwd) = std::env::current_dir() {
                    wide.extend(ccwd.join(dir).as_os_str().encode_wide());
                } else {
                    wide.extend(dir.encode_wide());
                }
            } else {
                wide.extend(dir.encode_wide());
            }

            wide.push(0);
            wide
        })
    }

    /// Constructs an environment block for this spawn attempt.
    /// Uses the current process environment as the base and then
    /// adds/replaces the environment that was specified via the
    /// `env` methods.
    pub(crate) fn environment_block(&self) -> Vec<u16> {
        // encode the environment as wide characters
        let mut block = vec![];

        for EnvEntry {
            is_from_base_env: _,
            preferred_key,
            value,
        } in self.envs.values()
        {
            block.extend(preferred_key.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        // and a final terminator for CreateProcessW
        block.push(0);

        block
    }

    pub fn get_shell(&self) -> String {
        self.default_shell_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "%ComSpec%".to_owned())
    }

    pub fn default_shell_path(&self) -> anyhow::Result<OsString> {
        if let Some(shell) = self.get_env("ComSpec").filter(|shell| !shell.is_empty()) {
            match self.search_path(shell) {
                Ok(executable) => return Ok(executable),
                Err(_)
                    if shell.eq_ignore_ascii_case("cmd.exe")
                        || shell.eq_ignore_ascii_case("cmd") => {}
                Err(error) => return Err(error),
            }
        }
        system_command_prompt()
    }

    pub fn new_cmd(command: OsString) -> Self {
        Self {
            cmd_command: Some(command),
            ..Self::new_default_prog()
        }
    }

    pub(crate) fn cmdline(&self) -> anyhow::Result<(Vec<u16>, Vec<u16>)> {
        let mut cmdline = Vec::<u16>::new();

        if let Some(command) = &self.cmd_command {
            anyhow::ensure!(
                self.args.is_empty(),
                "cmd command cannot be combined with argv"
            );
            anyhow::ensure!(
                !command.encode_wide().any(|c| c == 0),
                "invalid encoding for cmd command string"
            );
            let exe = system_command_prompt()?;
            Self::append_quoted(&exe, &mut cmdline);
            cmdline.extend(" /D /S /C \"".encode_utf16());
            cmdline.extend(command.encode_wide());
            cmdline.extend([b'"' as u16, 0]);
            return Ok((exe.encode_wide().chain([0]).collect(), cmdline));
        }

        let exe: OsString = if self.is_default_prog() {
            self.default_shell_path()?
        } else {
            self.search_path(&self.args[0])?
        };

        let resolved = std::path::absolute(&exe)?;
        let is_batch = resolved
            .as_os_str()
            .as_encoded_bytes()
            .last_chunk::<4>()
            .is_some_and(|suffix| {
                suffix.eq_ignore_ascii_case(b".bat") || suffix.eq_ignore_ascii_case(b".cmd")
            });
        anyhow::ensure!(
            !is_batch,
            "Cannot launch Windows batch file {} directly in a PTY: cmd.exe uses different \
             argument quoting. Launch it through an explicit shell such as cmd.exe instead.",
            resolved.display()
        );

        Self::append_quoted(&exe, &mut cmdline);

        // Ensure that we nul terminate the module name, otherwise we'll
        // ask CreateProcessW to start something random!
        let mut exe: Vec<u16> = exe.encode_wide().collect();
        exe.push(0);

        for arg in self.args.iter().skip(1) {
            cmdline.push(' ' as u16);
            anyhow::ensure!(
                !arg.encode_wide().any(|c| c == 0),
                "invalid encoding for command line argument {:?}",
                arg
            );
            Self::append_quoted(arg, &mut cmdline);
        }
        // Ensure that the command line is nul terminated too!
        cmdline.push(0);
        Ok((exe, cmdline))
    }

    // Borrowed from https://github.com/hniksic/rust-subprocess/blob/873dfed165173e52907beb87118b2c0c05d8b8a1/src/popen.rs#L1117
    // which in turn was translated from ArgvQuote at http://tinyurl.com/zmgtnls
    fn append_quoted(
        arg: &OsStr,
        cmdline: &mut Vec<u16>,
    ) {
        if !arg.is_empty()
            && !arg.encode_wide().any(|c| {
                c == ' ' as u16
                    || c == '\t' as u16
                    || c == '\n' as u16
                    || c == '\x0b' as u16
                    || c == '\"' as u16
            })
        {
            cmdline.extend(arg.encode_wide());
            return;
        }
        cmdline.push('"' as u16);

        let arg: Vec<_> = arg.encode_wide().collect();
        let mut i = 0;
        while i < arg.len() {
            let mut num_backslashes = 0;
            while i < arg.len() && arg[i] == '\\' as u16 {
                i += 1;
                num_backslashes += 1;
            }

            if i == arg.len() {
                for _ in 0..num_backslashes * 2 {
                    cmdline.push('\\' as u16);
                }
                break;
            } else if arg[i] == b'"' as u16 {
                for _ in 0..num_backslashes * 2 + 1 {
                    cmdline.push('\\' as u16);
                }
                cmdline.push(arg[i]);
            } else {
                for _ in 0..num_backslashes {
                    cmdline.push('\\' as u16);
                }
                cmdline.push(arg[i]);
            }
            i += 1;
        }
        cmdline.push('"' as u16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_env() {
        let mut cmd = CommandBuilder::new("dummy");
        let package_authors = cmd.get_env("CARGO_PKG_AUTHORS");
        println!("package_authors: {:?}", package_authors);
        assert!(package_authors == Some(OsStr::new("Wez Furlong")));

        cmd.env("foo key", "foo value");
        cmd.env("bar key", "bar value");

        let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
        println!("iterated_envs: {:?}", iterated_envs);
        assert!(iterated_envs == vec![("bar key", "bar value"), ("foo key", "foo value")]);

        {
            let mut cmd = cmd.clone();
            cmd.env_remove("foo key");

            let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
            println!("iterated_envs: {:?}", iterated_envs);
            assert!(iterated_envs == vec![("bar key", "bar value")]);
        }

        {
            let mut cmd = cmd.clone();
            cmd.env_remove("bar key");

            let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
            println!("iterated_envs: {:?}", iterated_envs);
            assert!(iterated_envs == vec![("foo key", "foo value")]);
        }

        {
            let mut cmd = cmd.clone();
            cmd.env_clear();

            let iterated_envs = cmd.iter_extra_env_as_str().collect::<Vec<_>>();
            println!("iterated_envs: {:?}", iterated_envs);
            assert!(iterated_envs.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_and_explicit_programs_handle_invalid_shell_differently() {
        fn child_shell(cmd: &std::process::Command) -> &OsStr {
            cmd.get_envs()
                .find_map(|(key, value)| (key == "SHELL").then_some(value).flatten())
                .unwrap()
        }

        let mut builder = CommandBuilder::new_default_prog();
        builder.env_clear();
        builder.cwd("/");
        let account_shell = builder.default_shell_path().unwrap();
        for invalid in ["/dev/null/bash", "/"] {
            builder.env("SHELL", invalid);
            assert_eq!(builder.default_shell_path().unwrap(), account_shell);
            let cmd = builder.as_command().unwrap();
            assert_eq!(cmd.get_program(), account_shell);
            assert_eq!(child_shell(&cmd), account_shell);

            let mut explicit = builder.clone();
            explicit.args = vec![invalid.into(), "-i".into()];
            assert!(explicit.as_command().is_err());
            explicit.args[0] = "/bin/sh".into();
            let cmd = explicit.as_command().unwrap();
            assert_eq!(cmd.get_program(), "/bin/sh");
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-i"]);
            assert_eq!(child_shell(&cmd), invalid);
        }
    }

    #[cfg(windows)]
    fn windows_test_directory() -> WindowsTestDirectory {
        use std::fs;
        use std::time::SystemTime;
        use std::time::UNIX_EPOCH;

        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "portable-pty-{}-{}",
            std::process::id(),
            stamp.as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        WindowsTestDirectory(dir)
    }

    #[cfg(windows)]
    struct WindowsTestDirectory(std::path::PathBuf);

    #[cfg(windows)]
    impl Drop for WindowsTestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_lookup_checks_exact_names_before_appending_pathext() {
        let dir = windows_test_directory();
        let dotted = dir.0.join("tool.v2");
        let executable = dir.0.join("tool.v2.exe");
        let alternate = dir.0.join("tool.v2.com");
        let replaced = dir.0.join("tool.exe");
        let extensionless = dir.0.join("other-tool");
        for file in [&executable, &alternate, &replaced, &extensionless] {
            std::fs::File::create(file).unwrap();
        }
        let mut builder = CommandBuilder::new("tool.v2");
        builder.env_clear();
        builder.cwd(&dir.0);
        builder.env("PATH", &dir.0);
        builder.env("PATHEXT", ".exe;.com");
        for name in [
            OsStr::new("tool.v2"),
            OsStr::new(r".\tool.v2"),
            dotted.as_os_str(),
        ] {
            let resolved = builder.search_path(name).unwrap();
            assert_eq!(Path::new(&resolved), executable);
        }
        assert_eq!(
            builder.search_path(OsStr::new("other-tool")).unwrap(),
            extensionless.as_os_str()
        );
        builder.env("PATHEXT", ".com;.exe");
        assert_eq!(
            builder.search_path(OsStr::new("tool.v2")).unwrap(),
            alternate.as_os_str()
        );
        std::fs::File::create(&dotted).unwrap();
        assert_eq!(
            builder.search_path(OsStr::new("tool.v2")).unwrap(),
            dotted.as_os_str()
        );
    }

    #[cfg(windows)]
    #[test]
    fn explicit_cmd_uses_the_system_prompt_and_preserves_inner_quotes() {
        let mut builder = CommandBuilder::new_cmd(r#"".\copy file.cmd" "source file.txt""#.into());
        builder.env("ComSpec", r".\other.exe");
        let (exe, cmdline) = builder.cmdline().unwrap();
        assert_eq!(
            exe,
            system_command_prompt()
                .unwrap()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        );
        assert!(cmdline.ends_with(
            &r#" /D /S /C "".\copy file.cmd" "source file.txt"""#
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        ));
    }

    #[cfg(windows)]
    #[test]
    fn direct_windows_batch_launches_require_explicit_shell() {
        use std::fs;

        let dir = windows_test_directory();
        let bat = dir.0.join("sample.BaT");
        let cmd = dir.0.join("sample.CmD");
        fs::write(&bat, "@echo off\r\n").unwrap();
        fs::write(&cmd, "@echo off\r\n").unwrap();

        let explicit_path = CommandBuilder::new(&bat);
        let mut from_path = CommandBuilder::new("sample");
        from_path.env("PATH", &dir.0);
        from_path.env("PATHEXT", ".EXE;.CmD");
        let mut default_shell = CommandBuilder::new_default_prog();
        default_shell.env("ComSpec", &cmd);

        for (builder, filename) in [
            (explicit_path, "sample.BaT"),
            (from_path, "sample.CmD"),
            (default_shell, "sample.CmD"),
        ] {
            let error = builder.cmdline().unwrap_err().to_string();
            assert!(error.contains(filename), "{}", error);
            assert!(error.contains("explicit shell"), "{}", error);
        }

        let shell = system_command_prompt().unwrap();
        let mut explicit_shell = CommandBuilder::new(&shell);
        explicit_shell.arg("/D");
        let (exe, _) = explicit_shell.cmdline().unwrap();
        assert_eq!(exe, shell.encode_wide().chain(Some(0)).collect::<Vec<_>>());
    }

    #[cfg(windows)]
    #[test]
    fn test_env_case_insensitive_override() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env("Cargo_Pkg_Authors", "Not Wez");
        assert!(cmd.get_env("cargo_pkg_authors") == Some(OsStr::new("Not Wez")));

        cmd.env_remove("cARGO_pKG_aUTHORS");
        assert!(cmd.get_env("CARGO_PKG_AUTHORS").is_none());
    }
}
