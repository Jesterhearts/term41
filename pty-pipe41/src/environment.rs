use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;

use portable_pty::CommandBuilder;

/// A validated environment that replaces the inherited variables for one
/// child. On Unix, portable-pty uses the account's default shell when `SHELL`
/// is unset. Values are never included in validation errors.
///
/// Keep portable-pty logs disabled for caller-supplied environments. They can
/// include paths from the environment on launch failure.
#[derive(Clone)]
pub struct ChildEnvironment(BTreeMap<OsString, OsString>);

impl ChildEnvironment {
    pub fn new(variables: impl IntoIterator<Item = (OsString, OsString)>) -> io::Result<Self> {
        let mut environment = BTreeMap::new();
        for (name, value) in variables {
            let bytes = name.as_encoded_bytes();
            if bytes.is_empty() || bytes.contains(&0) || bytes.contains(&b'=') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid environment variable name",
                ));
            }
            if value.as_encoded_bytes().contains(&0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Environment variable value contains a NUL byte",
                ));
            }
            if environment.insert(name, value).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Duplicate environment variable name",
                ));
            }
        }
        Ok(Self(environment))
    }

    pub(crate) fn shell(&self) -> Option<&OsStr> {
        #[cfg(windows)]
        {
            return ["SHELL", "ComSpec"].into_iter().find_map(|key| {
                self.0
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(key))
                    .map(|(_, value)| value.as_os_str())
            });
        }
        #[cfg(not(windows))]
        self.0.get(OsStr::new("SHELL")).map(OsString::as_os_str)
    }

    pub(crate) fn apply(
        &self,
        command: &mut CommandBuilder,
    ) {
        command.env_clear();
        for (name, value) in &self.0 {
            command.env(name, value);
        }
    }
}

/// Reject invalid SHELL values before portable-pty tries to use them.
#[cfg(unix)]
pub(crate) fn validate_shell(environment: &ChildEnvironment) -> io::Result<()> {
    use std::path::Path;

    use rustix::fs;

    if let Some(shell) = environment.shell() {
        let path = Path::new(shell);
        if shell.to_str().is_none()
            || !path.is_absolute()
            || !path.is_file()
            || fs::access(path, fs::Access::EXEC_OK).is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SHELL must name an executable file by absolute path",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unrepresentable_and_duplicate_entries() {
        for entries in [
            vec![("", "value")],
            vec![("A=B", "value")],
            vec![("A\0", "value")],
            vec![("A", "value\0")],
            vec![("A", "first"), ("A", "second")],
        ] {
            let result = ChildEnvironment::new(
                entries
                    .into_iter()
                    .map(|(name, value)| (name.into(), value.into())),
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        }
    }
}
