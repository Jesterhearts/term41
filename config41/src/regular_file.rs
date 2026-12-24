use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;

#[cfg(target_os = "linux")]
pub(crate) mod read_lease;

#[cfg(feature = "file-config")]
pub(super) fn read_regular_text(
    path: &Path,
    max_bytes: u64,
) -> io::Result<String> {
    read_regular_file(&open_regular_file(path)?, max_bytes)
}

/// Read a bounded regular text file. On Windows and on Linux with read leases
/// available, return `WouldBlock` if another handle is open for writing.
pub fn read_completed_text(
    path: &Path,
    max_bytes: u64,
) -> io::Result<String> {
    read_completed_file(&open_regular_file(path)?, max_bytes)
}

/// The phase that failed while reading an optional regular text file.
#[derive(Debug)]
pub enum CompletedTextError {
    Inspect(io::Error),
    Read(io::Error),
}

/// Read like [`read_completed_text`], returning `None` if the path is missing
/// or is not a regular file. Other failures retain their phase.
pub fn read_completed_text_if_regular(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>, CompletedTextError> {
    match try_open_regular_file(path) {
        Ok(file) => read_completed_file(&file, max_bytes)
            .map(Some)
            .map_err(CompletedTextError::Read),
        Err(RegularOpenError::NonRegular) => Ok(None),
        Err(RegularOpenError::Inspect(error) | RegularOpenError::Open(error))
            if error.kind() == io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(RegularOpenError::Inspect(error)) => Err(CompletedTextError::Inspect(error)),
        Err(RegularOpenError::Open(error)) => Err(CompletedTextError::Read(error)),
    }
}

fn read_completed_file(
    file: &fs::File,
    max_bytes: u64,
) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    if let Err(error) = read_lease::acquire(file)
        && error.kind() == io::ErrorKind::WouldBlock
    {
        return Err(error);
    }
    read_regular_file(file, max_bytes)
}

pub(super) fn open_regular_file(path: &Path) -> io::Result<fs::File> {
    try_open_regular_file(path).map_err(|error| match error {
        RegularOpenError::NonRegular => {
            io::Error::new(io::ErrorKind::InvalidData, "expected a regular file")
        }
        RegularOpenError::Inspect(error) | RegularOpenError::Open(error) => error,
    })
}

enum RegularOpenError {
    NonRegular,
    Inspect(io::Error),
    Open(io::Error),
}

fn try_open_regular_file(path: &Path) -> Result<fs::File, RegularOpenError> {
    let metadata =
        fs::metadata(path).map_err(|error| RegularOpenError::Inspect(file_open_error(error)))?;
    if !metadata.is_file() {
        return Err(RegularOpenError::NonRegular);
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // The path can be replaced by a FIFO between metadata and open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        // Keep readers and atomic replacement possible while excluding writers
        // for the lifetime of this handle.
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let open_error = |error| RegularOpenError::Open(file_open_error(error));
    let file = options.open(path).map_err(open_error)?;
    if !file.metadata().map_err(open_error)?.is_file() {
        return Err(RegularOpenError::NonRegular);
    }
    Ok(file)
}

fn file_open_error(error: io::Error) -> io::Error {
    #[cfg(windows)]
    {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            return io::ErrorKind::WouldBlock.into();
        }
    }
    error
}

pub(super) fn read_regular_file(
    file: &fs::File,
    max_bytes: u64,
) -> io::Result<String> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds the {max_bytes}-byte limit"),
        )
    };
    if file.metadata()?.len() > max_bytes {
        return Err(too_large());
    }
    let mut contents = String::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut contents)?;
    if contents.len() as u64 > max_bytes {
        return Err(too_large());
    }
    Ok(contents)
}

/// Read a completed file without waiting for an open writer.
#[cfg(feature = "file-config")]
pub(crate) fn read_strictly_completed_text(
    path: &Path,
    max_bytes: u64,
) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        let file = open_regular_file(path)?;
        read_lease::acquire(&file)?;
        read_regular_file(&file, max_bytes)
    }
    #[cfg(target_os = "windows")]
    {
        read_completed_text(path, max_bytes)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (path, max_bytes);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot exclude an active config writer on this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_text_accepts_the_maximum_read_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.txt");
        fs::write(&path, "text").unwrap();
        assert_eq!(read_completed_text(&path, u64::MAX).unwrap(), "text");
        assert_eq!(read_completed_text(&path, 4).unwrap(), "text");
        assert_eq!(
            read_completed_text(&path, 3).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
