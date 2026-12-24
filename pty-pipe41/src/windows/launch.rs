use std::cmp::Ordering;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::path::PathBuf;

use utils41::executable_search_dirs;
use windows_sys::Win32::Globalization::CSTR_EQUAL;
use windows_sys::Win32::Globalization::CSTR_GREATER_THAN;
use windows_sys::Win32::Globalization::CSTR_LESS_THAN;
use windows_sys::Win32::Globalization::CompareStringOrdinal;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

use crate::LaunchCommand;

pub(crate) fn shell_command(
    command: Option<LaunchCommand>,
    shell_hooks: bool,
    environment: Option<&[(OsString, OsString)]>,
    cwd: Option<&Path>,
) -> io::Result<(Command, Option<hooks41::InstalledHooks>)> {
    let mode = command.unwrap_or_else(|| LaunchCommand::Argv(Vec::new()));
    let use_hooks = shell_hooks && matches!(&mode, LaunchCommand::Argv(argv) if argv.is_empty());
    let inherited_cwd = (cwd.is_none() && environment.is_none())
        .then(|| std::env::current_dir().ok())
        .flatten();
    let mut launch = Command::new(mode, environment, cwd.or(inherited_cwd.as_deref()));
    let hooks = if use_hooks {
        let shell = launch.default_shell_path()?;
        crate::install_hooks(
            &shell,
            hooks41::HookEnvironment {
                zdotdir: launch.get_env("ZDOTDIR"),
                bash_env: launch.get_env("ENV"),
                posixly_correct: launch.get_env("POSIXLY_CORRECT"),
                shellopts: launch.get_env("SHELLOPTS"),
                bashopts: launch.get_env("BASHOPTS"),
            },
        )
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

#[derive(Clone)]
pub(crate) struct Command {
    mode: LaunchCommand,
    env: Vec<(Vec<u16>, OsString)>,
    cwd: Option<PathBuf>,
}

pub(super) struct Prepared {
    pub(super) executable: Vec<u16>,
    pub(super) line: Vec<u16>,
    pub(super) environment: Vec<u16>,
    pub(super) cwd: Option<Vec<u16>>,
}

impl Prepared {
    pub(super) fn executable_path(&self) -> OsString {
        OsString::from_wide(&self.executable[..self.executable.len() - 1])
    }
}

impl Command {
    pub(crate) fn new(
        mode: LaunchCommand,
        environment: Option<&[(OsString, OsString)]>,
        cwd: Option<&Path>,
    ) -> Self {
        let mut command = Self {
            mode,
            env: Vec::new(),
            cwd: cwd.map(Path::to_path_buf),
        };
        if let Some(environment) = environment {
            for (key, value) in environment {
                command.env(key, value);
            }
        } else {
            for (key, value) in std::env::vars_os() {
                command.env(key, value);
            }
        }
        command
    }

    pub(crate) fn env(
        &mut self,
        key: impl AsRef<OsStr>,
        value: impl Into<OsString>,
    ) {
        let key: Vec<_> = key.as_ref().encode_wide().collect();
        match self
            .env
            .binary_search_by(|(entry, _)| compare_env(entry, &key))
        {
            Ok(index) => self.env[index] = (key, value.into()),
            Err(index) => self.env.insert(index, (key, value.into())),
        }
    }

    pub(crate) fn get_env(
        &self,
        name: &str,
    ) -> Option<&OsStr> {
        let key: Vec<_> = name.encode_utf16().collect();
        let index = self
            .env
            .binary_search_by(|(entry, _)| compare_env(entry, &key))
            .ok()?;
        Some(self.env[index].1.as_os_str())
    }

    pub(crate) fn set_argv(
        &mut self,
        program: OsString,
        args: impl IntoIterator<Item = OsString>,
    ) {
        self.mode = LaunchCommand::Argv(std::iter::once(program).chain(args).collect());
    }

    #[cfg(test)]
    pub(crate) fn get_argv(&self) -> &[OsString] {
        match &self.mode {
            LaunchCommand::Argv(argv) => argv,
            LaunchCommand::Cmd(_) => &[],
        }
    }

    #[cfg(test)]
    pub(crate) fn set_cwd(
        &mut self,
        cwd: &Path,
    ) {
        self.cwd = Some(cwd.to_path_buf());
    }

    #[cfg(test)]
    pub(crate) fn is_default_prog(&self) -> bool {
        matches!(&self.mode, LaunchCommand::Argv(argv) if argv.is_empty())
    }

    pub(crate) fn default_shell_path(&self) -> io::Result<OsString> {
        if let Some(shell) = self.get_env("ComSpec").filter(|shell| !shell.is_empty()) {
            match self.resolve(shell) {
                Ok(path) => return Ok(path.into_os_string()),
                Err(error)
                    if !shell.eq_ignore_ascii_case("cmd.exe")
                        && !shell.eq_ignore_ascii_case("cmd") =>
                {
                    return Err(error);
                }
                Err(_) => {}
            }
        }
        system_cmd().map(PathBuf::into_os_string)
    }

    fn launch_directory(&self) -> Option<&Path> {
        self.cwd.as_deref().or_else(|| {
            self.get_env("USERPROFILE")
                .map(Path::new)
                .filter(|path| path.is_dir())
        })
    }

    fn resolve(
        &self,
        executable: &OsStr,
    ) -> io::Result<PathBuf> {
        if executable.is_empty() {
            return Err(invalid("empty program name"));
        }
        let path = Path::new(executable);
        if path.is_absolute() {
            return Ok(self.candidate(path).unwrap_or_else(|| path.to_path_buf()));
        }
        let cwd = self
            .launch_directory()
            .map_or_else(std::env::current_dir, std::path::absolute)?;
        if path.components().count() != 1
            || executable
                .as_encoded_bytes()
                .iter()
                .any(|b| matches!(b, b'/' | b'\\'))
        {
            let path = cwd.join(path);
            if !path.is_absolute() {
                return Err(invalid("ambiguous executable path"));
            }
            return Ok(self.candidate(&path).unwrap_or(path));
        }
        let directories = self
            .get_env("PATH")
            .into_iter()
            .flat_map(executable_search_dirs);
        let mut extensionless = None;
        for dir in directories {
            let path = cwd.join(dir).join(executable);
            if !path.is_absolute() {
                continue;
            }
            if let Some(candidate) = self.candidate(&path) {
                return Ok(candidate);
            }
            // A shell wrapper can appear before its Windows program in PATH.
            if extensionless.is_none() && path.extension().is_none() && path.is_file() {
                extensionless = Some(path);
            }
        }
        extensionless.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Unable to find executable {executable:?} in PATH"),
            )
        })
    }

    fn candidate(
        &self,
        path: &Path,
    ) -> Option<PathBuf> {
        if path.extension().is_some() && path.is_file() {
            return Some(path.to_path_buf());
        }
        std::env::split_paths(self.get_env("PATHEXT").unwrap_or(OsStr::new(".EXE"))).find_map(
            |ext| {
                let suffix = ext.as_os_str().as_encoded_bytes().strip_prefix(b".")?;
                if suffix.is_empty() || suffix.iter().any(|b| matches!(b, b'/' | b'\\' | b':' | 0))
                {
                    return None;
                }
                let mut candidate = path.as_os_str().to_owned();
                candidate.push(ext);
                Path::new(&candidate)
                    .is_file()
                    .then(|| PathBuf::from(candidate))
            },
        )
    }

    pub(super) fn prepare(&self) -> io::Result<Prepared> {
        let executable = match &self.mode {
            LaunchCommand::Cmd(_) => system_cmd()?,
            LaunchCommand::Argv(argv) => match argv.first() {
                Some(program) => self.resolve(program)?,
                None => self.default_shell_path()?.into(),
            },
        };
        let executable = std::path::absolute(executable)?;
        if is_batch(&executable) {
            return Err(invalid(format!(
                "Cannot launch Windows batch file {} directly in a PTY: launch it through an \
                 explicit shell such as cmd.exe instead.",
                executable.display()
            )));
        }
        let mut line = Vec::new();
        quote(executable.as_os_str(), &mut line)?;
        match &self.mode {
            LaunchCommand::Cmd(command) => {
                line.extend(" /D /S /C \"".encode_utf16());
                append_checked(command, &mut line)?;
                line.push(u16::from(b'"'));
            }
            LaunchCommand::Argv(argv) => {
                for arg in argv.iter().skip(1) {
                    line.push(u16::from(b' '));
                    quote(arg, &mut line)?;
                }
            }
        }
        line.push(0);
        let mut environment = Vec::new();
        for (key, value) in &self.env {
            if key.is_empty()
                || key.contains(&0)
                || key[1..].contains(&u16::from(b'='))
                || *key == [u16::from(b'=')]
            {
                return Err(invalid("invalid environment variable name"));
            }
            environment.extend(key);
            environment.push(u16::from(b'='));
            append_checked(value, &mut environment)?;
            environment.push(0);
        }
        if environment.is_empty() {
            environment.push(0);
        }
        environment.push(0);
        Ok(Prepared {
            executable: nul_terminated(executable.as_os_str())?,
            line,
            environment,
            cwd: self
                .launch_directory()
                .map(|cwd| std::path::absolute(cwd).and_then(|cwd| nul_terminated(cwd.as_os_str())))
                .transpose()?,
        })
    }
}

fn is_batch(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let suffix = name.as_encoded_bytes().trim_ascii_end();
    let end = suffix
        .iter()
        .rposition(|unit| !matches!(*unit, b'.' | b' '));
    end.and_then(|end| suffix[..=end].last_chunk::<4>())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(b".bat") || ext.eq_ignore_ascii_case(b".cmd"))
}

fn compare_env(
    left: &[u16],
    right: &[u16],
) -> Ordering {
    if left.is_empty() || right.is_empty() {
        return left.len().cmp(&right.len());
    }
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return left.cmp(right);
    };
    match unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) } {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_EQUAL => Ordering::Equal,
        CSTR_GREATER_THAN => Ordering::Greater,
        _ => left.cmp(right),
    }
}

fn system_cmd() -> io::Result<PathBuf> {
    let mut buffer = vec![0; 260];
    loop {
        let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buffer.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..len])).join("cmd.exe"));
        }
        buffer.resize(len, 0);
    }
}

fn append_checked(
    value: &OsStr,
    out: &mut Vec<u16>,
) -> io::Result<()> {
    for unit in value.encode_wide() {
        if unit == 0 {
            return Err(invalid("embedded NUL in Windows launch data"));
        }
        out.push(unit);
    }
    Ok(())
}

fn nul_terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide = Vec::new();
    append_checked(value, &mut wide)?;
    wide.push(0);
    Ok(wide)
}

fn quote(
    arg: &OsStr,
    line: &mut Vec<u16>,
) -> io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let quoted = arg.is_empty()
        || arg
            .encode_wide()
            .any(|unit| matches!(unit, 9..=13 | 32 | QUOTE));
    if !quoted {
        return append_checked(arg, line);
    }
    line.push(QUOTE);
    let mut backslashes = 0;
    for unit in arg.encode_wide() {
        match unit {
            0 => return Err(invalid("embedded NUL in Windows argument")),
            BACKSLASH => backslashes += 1,
            _ => {
                let count = if unit == QUOTE {
                    2 * backslashes + 1
                } else {
                    backslashes
                };
                line.extend(std::iter::repeat_n(BACKSLASH, count));
                line.push(unit);
                backslashes = 0;
            }
        }
    }
    line.extend(std::iter::repeat_n(BACKSLASH, 2 * backslashes));
    line.push(QUOTE);
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pathext_search_uses_forwarded_cwd_and_rejects_direct_batch() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join("tools")).unwrap();
        let executable = cwd.path().join("tools/launch.tool.BAT");
        std::fs::write(&executable, b"@exit /b 19\r\n").unwrap();
        let environment = [
            ("Path".into(), "tools".into()),
            ("PathExt".into(), ".EXE;.BAT".into()),
        ];
        let launch = Command::new(
            LaunchCommand::Argv(vec!["launch.tool".into()]),
            Some(&environment),
            Some(cwd.path()),
        );
        assert_eq!(
            launch.resolve(OsStr::new("launch.tool")).unwrap(),
            executable
        );
        let error = launch.prepare().err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error
                .to_string()
                .contains("Cannot launch Windows batch file")
        );
    }

    #[test]
    fn empty_path_entries_do_not_search_the_launch_directory() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("tool.exe"), b"").unwrap();
        let environment = [("PATH".into(), ";missing;;".into())];
        let launch = Command::new(
            LaunchCommand::Argv(vec!["tool".into()]),
            Some(&environment),
            Some(cwd.path()),
        );
        assert_eq!(
            launch.resolve(OsStr::new("tool")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(launch.resolve(OsStr::new(r".\tool")).unwrap().is_file());
    }

    #[test]
    fn pathext_candidates_take_precedence_over_an_extensionless_wrapper() {
        let cwd = tempfile::tempdir().unwrap();
        let wrapper = cwd.path().join("tool");
        let executable = cwd.path().join("tool.EXE");
        let preferred = cwd.path().join("tool.COM");
        for path in [&wrapper, &executable, &preferred] {
            std::fs::write(path, b"").unwrap();
        }
        let environment = [
            ("PATH".into(), ".".into()),
            ("PATHEXT".into(), ".COM;.EXE".into()),
        ];
        let launch = Command::new(
            LaunchCommand::Argv(vec!["tool".into()]),
            Some(&environment),
            Some(cwd.path()),
        );
        assert_eq!(launch.resolve(OsStr::new("tool")).unwrap(), preferred);
        assert_eq!(launch.resolve(executable.as_os_str()).unwrap(), executable);
        std::fs::remove_file(preferred).unwrap();
        assert_eq!(launch.resolve(OsStr::new("tool")).unwrap(), executable);
        std::fs::remove_file(executable).unwrap();
        assert_eq!(launch.resolve(OsStr::new("tool")).unwrap(), wrapper);
    }

    #[test]
    fn later_path_executable_takes_precedence_over_an_extensionless_wrapper() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join("wrapper")).unwrap();
        std::fs::create_dir(cwd.path().join("bin")).unwrap();
        let wrapper = cwd.path().join("wrapper").join("tool");
        let executable = cwd.path().join("bin").join("tool.EXE");
        std::fs::write(&wrapper, b"#!/bin/sh\n").unwrap();
        std::fs::write(&executable, b"").unwrap();
        let environment = [("PATH".into(), "wrapper;bin".into())];
        let launch = Command::new(
            LaunchCommand::Argv(vec!["tool".into()]),
            Some(&environment),
            Some(cwd.path()),
        );

        let prepared = launch.prepare().unwrap();
        assert_eq!(
            prepared.executable,
            nul_terminated(executable.as_os_str()).unwrap()
        );
        assert_eq!(launch.resolve(wrapper.as_os_str()).unwrap(), wrapper);
        assert_eq!(
            launch.resolve(OsStr::new(r"wrapper\tool")).unwrap(),
            wrapper
        );
    }

    #[test]
    fn inherited_environment_keeps_process_local_path() {
        const MARKER: &str = "TERM41_WINDOWS_TEST_LOCAL_PATH";
        const PATH: &str = r"C:\term41-process-local-path-override";
        if std::env::var_os(MARKER).is_some() {
            let launch = Command::new(LaunchCommand::Argv(Vec::new()), None, None);
            assert_eq!(launch.get_env("Path"), Some(OsStr::new(PATH)));
            return;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows::launch::tests::inherited_environment_keeps_process_local_path",
            ])
            .env(MARKER, "1")
            .env("PATH", PATH)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }

    #[test]
    fn forwarded_environment_is_case_insensitive_and_double_terminated() {
        let executable = std::env::current_exe().unwrap().into_os_string();
        let environment = [
            ("TEST".into(), "old".into()),
            ("Alpha".into(), "first".into()),
            ("test".into(), "new".into()),
        ];
        let launch = Command::new(
            LaunchCommand::Argv(vec![executable.clone()]),
            Some(&environment),
            None,
        );
        assert_eq!(launch.get_env("TeSt"), Some(OsStr::new("new")));
        let prepared = launch.prepare().unwrap();
        assert_eq!(
            OsString::from_wide(&prepared.environment),
            "Alpha=first\0test=new\0\0"
        );
        let launch = Command::new(LaunchCommand::Argv(vec![executable]), Some(&[]), None);
        assert_eq!(launch.prepare().unwrap().environment, [0, 0]);
    }
}
