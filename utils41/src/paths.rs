use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;

/// Return the session's absolute home directory, if it has one.
pub fn home_directory(get_env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    get_env("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| {
            if cfg!(windows) {
                get_env("USERPROFILE")
            } else {
                None
            }
        })
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Return the shell configured in the session environment.
pub fn default_shell_path(get_env: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    let shell = get_env("SHELL").filter(|shell| !shell.is_empty());
    shell.or_else(|| {
        if cfg!(windows) {
            get_env("ComSpec").filter(|shell| !shell.is_empty())
        } else {
            None
        }
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Nushell,
}

/// Recognize a shell by its executable name, with or without `.exe`.
pub fn detect_shell_kind(path: &OsStr) -> Option<ShellKind> {
    let name = Path::new(path).file_name()?.to_str()?.to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "bash" => Some(ShellKind::Bash),
        "zsh" => Some(ShellKind::Zsh),
        "fish" => Some(ShellKind::Fish),
        "pwsh" | "powershell" => Some(ShellKind::PowerShell),
        "nu" => Some(ShellKind::Nushell),
        _ => None,
    }
}

/// Create a directory and reject symlinks at the final path component.
/// On Unix, also require effective-user ownership and no group or other access.
pub fn ensure_private_dir(
    path: &Path,
    label: &str,
) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    let private = metadata.is_dir();
    #[cfg(unix)]
    let private = {
        use std::os::unix::fs::MetadataExt;
        private && metadata.uid() == effective_uid() && metadata.mode() & 0o077 == 0
    };
    if !private {
        return Err(io::Error::other(format!(
            "{label} is not a private directory: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid takes no arguments and has no preconditions.
    unsafe { geteuid() }
}
