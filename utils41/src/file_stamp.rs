use std::fs::File;
use std::fs::Metadata;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
#[cfg(not(windows))]
use std::time::SystemTime;

#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;

/// Identity of a filesystem object. Use a stamp when changes to the object's
/// contents or metadata also matter.
#[cfg(any(unix, windows))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(windows)]
    volume: u32,
    index: u64,
}

#[cfg(any(unix, windows))]
impl FileIdentity {
    pub fn read(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::from_metadata(&path.metadata()?));
        #[cfg(windows)]
        Ok(windows_stamp(&open_for_attributes(path)?)?.identity)
    }

    #[cfg(unix)]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            index: metadata.ino(),
        }
    }
}

/// A filesystem snapshot for checking whether cached work is still current.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileStamp {
    #[cfg(any(unix, windows))]
    identity: FileIdentity,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(not(windows))]
    modified: SystemTime,
    #[cfg(windows)]
    modified: u64,
    #[cfg(windows)]
    created: u64,
    len: u64,
}

impl FileStamp {
    /// Read a stamp for a file or directory, following symlinks.
    pub fn read(path: &Path) -> io::Result<Self> {
        #[cfg(not(windows))]
        return Self::from_metadata(&path.metadata()?);
        #[cfg(windows)]
        windows_stamp(&open_for_attributes(path)?)
    }

    /// Stamp an already opened file. Supply metadata from that same file.
    /// On Windows, query the handle for the identity, timestamps, and length
    /// together. The length can differ from the supplied metadata.
    pub fn from_file(
        _file: &File,
        _metadata: &Metadata,
    ) -> io::Result<Self> {
        #[cfg(not(windows))]
        return Self::from_metadata(_metadata);
        #[cfg(windows)]
        windows_stamp(_file)
    }

    #[cfg(not(windows))]
    pub fn from_metadata(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            identity: FileIdentity::from_metadata(metadata),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            modified: metadata.modified()?,
            len: metadata.len(),
        })
    }

    /// File length in bytes when the stamp was taken.
    pub fn byte_len(&self) -> u64 {
        self.len
    }

    /// Compare the fields that stay stable across a metadata-only Unix change.
    #[cfg(unix)]
    pub fn same_content_stamp(
        &self,
        other: &Self,
    ) -> bool {
        self.identity == other.identity && self.modified == other.modified && self.len == other.len
    }
}

#[cfg(windows)]
fn open_for_attributes(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

    File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_stamp(file: &File) -> io::Result<FileStamp> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;

    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The file keeps the handle live, and a successful call initializes info.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(io::Error::last_os_error());
        }
        info.assume_init()
    };
    Ok(file_stamp_from_windows_info(info))
}

#[cfg(windows)]
fn file_stamp_from_windows_info(info: BY_HANDLE_FILE_INFORMATION) -> FileStamp {
    let wide = |high, low| (u64::from(high) << 32) | u64::from(low);
    FileStamp {
        identity: FileIdentity {
            volume: info.dwVolumeSerialNumber,
            index: wide(info.nFileIndexHigh, info.nFileIndexLow),
        },
        modified: wide(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
        created: wide(
            info.ftCreationTime.dwHighDateTime,
            info.ftCreationTime.dwLowDateTime,
        ),
        len: wide(info.nFileSizeHigh, info.nFileSizeLow),
    }
}

#[cfg(windows)]
pub fn is_reparse_point(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(windows)]
#[test]
fn windows_stamp_changes_when_only_creation_time_changes() {
    use windows_sys::Win32::Foundation::FILETIME;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let before = file_stamp_from_windows_info(info);
    for (high, low) in [(1, 0), (0, 1)] {
        info.ftCreationTime = FILETIME {
            dwHighDateTime: high,
            dwLowDateTime: low,
        };
        assert_ne!(before, file_stamp_from_windows_info(info));
    }
}
