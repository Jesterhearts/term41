use std::path::PathBuf;

use percent_encoding::percent_decode;

const MAX_DIRECTORY_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DirectoryAction {
    Clear,
    Set { path: PathBuf, local_uri: bool },
}

pub(super) fn parse_file_uri(rest: &[u8]) -> Option<DirectoryAction> {
    if rest.is_empty() {
        return Some(DirectoryAction::Clear);
    }
    if rest.len() > 3 * MAX_DIRECTORY_BYTES + 256 {
        return None;
    }

    let uri = std::str::from_utf8(rest).ok()?;
    let rest = uri.strip_prefix("file://")?;
    let path_start = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..path_start];
    let encoded_path = &rest[path_start..];
    if encoded_path.is_empty() || !authority.chars().all(super::is_metadata_character) {
        return None;
    }

    let decoded = percent_decode(encoded_path.as_bytes()).collect::<Vec<u8>>();
    let local_uri = authority.is_empty() || authority.eq_ignore_ascii_case("localhost");
    if decoded.len() > MAX_DIRECTORY_BYTES
        || !decoded
            .utf8_chunks()
            .all(|chunk| chunk.valid().chars().all(super::is_metadata_character))
    {
        return None;
    }
    let path = normalize_file_uri_path(authority, &decoded, local_uri)?;
    path.is_absolute()
        .then_some(DirectoryAction::Set { path, local_uri })
}

pub(super) fn parse_absolute_or_file(value: &[u8]) -> Option<DirectoryAction> {
    if value.is_empty() {
        return Some(DirectoryAction::Clear);
    }

    let path = std::str::from_utf8(value).ok()?;
    if path.starts_with("file://") {
        return parse_file_uri(value);
    }
    if path.len() > MAX_DIRECTORY_BYTES {
        return None;
    }
    absolute_directory_action(PathBuf::from(path), false)
}

pub(super) fn apply(
    action: DirectoryAction,
    current_directory: &mut Option<PathBuf>,
    current_directory_is_local_uri: &mut bool,
) {
    let (path, local_uri) = match action {
        DirectoryAction::Clear => (None, false),
        DirectoryAction::Set { path, local_uri } => (Some(path), local_uri),
    };
    *current_directory = path;
    *current_directory_is_local_uri = local_uri;
}

fn absolute_directory_action(
    path: PathBuf,
    local_uri: bool,
) -> Option<DirectoryAction> {
    let text = path.to_str()?;
    (path.is_absolute()
        && text.len() <= MAX_DIRECTORY_BYTES
        && text.chars().all(super::is_metadata_character))
    .then_some(DirectoryAction::Set { path, local_uri })
}

fn normalize_file_uri_path(
    _authority: &str,
    path: &[u8],
    _local_uri: bool,
) -> Option<PathBuf> {
    #[cfg(not(unix))]
    let path = std::str::from_utf8(path).ok()?;
    #[cfg(windows)]
    if let Some(drive_path) = path.strip_prefix('/')
        && drive_path.as_bytes().get(1..3) == Some(b":/")
    {
        return Some(PathBuf::from(drive_path));
    }
    #[cfg(unix)]
    {
        // PowerShell snippets commonly build OSC 7 as
        // `file://$hostName/$escapedPath`. On Unix, `$escapedPath` already
        // starts with `/`, producing `file://host//home/...`. Treat that as
        // the local absolute path the shell intended to report.
        use std::os::unix::ffi::OsStrExt;
        let path = if !_authority.is_empty() && path.starts_with(b"//") {
            &path[1..]
        } else {
            path
        };
        if _local_uri {
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
        } else {
            Some(PathBuf::from(std::str::from_utf8(path).ok()?))
        }
    }

    #[cfg(not(unix))]
    Some(PathBuf::from(path))
}
