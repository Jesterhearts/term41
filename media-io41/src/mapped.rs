//! Take a bounded snapshot of a client-owned mapping. Never construct a Rust
//! slice over memory that the client can change or invalidate.

/// Copy a range from an existing POSIX object. Zero size reads to the end.
#[cfg(target_os = "macos")]
pub fn snapshot(
    name: &str,
    start: usize,
    size: usize,
    limit: usize,
) -> Option<Vec<u8>> {
    use mach2::traps::mach_task_self;
    use mach2::vm::mach_vm_read_overwrite;
    use rustix::mm::MapFlags;
    use rustix::mm::ProtFlags;
    use rustix::mm::mmap;
    use rustix::mm::munmap;
    use rustix::shm;
    let fd = shm::open(name, shm::OFlags::RDONLY, shm::Mode::empty()).ok()?;
    let stat = rustix::fs::fstat(&fd).ok()?;
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return None;
    }
    let available = usize::try_from(stat.st_size).ok()?.checked_sub(start)?;
    let len = if size == 0 { available } else { size };
    if len == 0 || len > available || len > limit {
        return None;
    }
    let mut bytes = vec![0; len];
    let extent = start.checked_add(len)?;
    // SAFETY: The OS chooses a fresh address for a nonempty read-only
    // mapping. The kernel copies into our owned buffer before we unmap.
    // No pointer to the mapped region escapes this block.
    unsafe {
        let base = mmap(
            std::ptr::null_mut(),
            extent,
            ProtFlags::READ,
            MapFlags::SHARED,
            &fd,
            0,
        )
        .ok()?;
        let mut copied = 0;
        let result = mach_vm_read_overwrite(
            mach_task_self(),
            base.wrapping_byte_add(start) as u64,
            len as u64,
            bytes.as_mut_ptr() as u64,
            &mut copied,
        );
        munmap(base, extent).ok()?;
        (result == 0 && copied == len as u64).then_some(bytes)
    }
}

/// Copy a nonempty range from an existing Windows named mapping.
#[cfg(windows)]
pub fn snapshot(
    name: &str,
    start: usize,
    len: usize,
    limit: usize,
) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Memory::FILE_MAP_READ;
    use windows_sys::Win32::System::Memory::MapViewOfFile;
    use windows_sys::Win32::System::Memory::OpenFileMappingW;
    use windows_sys::Win32::System::Memory::UnmapViewOfFile;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if len == 0 || len > limit || name.contains('\0') {
        return None;
    }
    let extent = start.checked_add(len)?;
    let mut bytes = vec![0; len];
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: The name is NUL-terminated. Map only the requested extent,
    // then ask the kernel to copy into a buffer of exactly `len` bytes.
    // The view keeps the mapping alive independently of the open handle.
    unsafe {
        let handle = OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr());
        if handle.is_null() {
            return None;
        }
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, extent);
        CloseHandle(handle);
        if view.Value.is_null() {
            return None;
        }
        let mut copied = 0;
        let ok = ReadProcessMemory(
            GetCurrentProcess(),
            view.Value.wrapping_byte_add(start),
            bytes.as_mut_ptr().cast(),
            len,
            &mut copied,
        );
        UnmapViewOfFile(view);
        (ok != 0 && copied == len).then_some(bytes)
    }
}

/// Open an existing regular file for reading and possible deletion.
#[cfg(windows)]
pub fn open_temporary(path: &std::path::Path) -> Option<std::fs::File> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::DELETE;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = std::fs::File::options()
        .access_mode(GENERIC_READ | DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        .then_some(file)
}

/// Mark the opened file for removal without looking up its path again.
#[cfg(windows)]
pub fn delete_on_close(file: std::fs::File) -> Option<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
    use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: The file owns this live handle and the disposition record is
    // valid for this synchronous call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    (ok != 0).then_some(())
}

#[cfg(target_os = "macos")]
#[test]
fn snapshot_respects_posix_range_and_keeps_the_name_until_cleanup() {
    use rustix::shm;
    let name = format!("/term41-{}", std::process::id());
    let fd = shm::open(
        &name,
        shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
        shm::Mode::RUSR | shm::Mode::WUSR,
    )
    .unwrap();
    rustix::fs::ftruncate(&fd, 16384).unwrap();
    let range = snapshot(&name, 2, 4, 4);
    let oversized = snapshot(&name, 2, 5, 4);
    shm::unlink(&name).unwrap();
    assert_eq!(range, Some(vec![0; 4]));
    assert_eq!(oversized, None);
    assert_eq!(snapshot(&name, 2, 4, 4), None);
}

#[cfg(windows)]
#[test]
fn snapshot_releases_its_windows_mapping() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::CreateFileMappingW;
    use windows_sys::Win32::System::Memory::PAGE_READWRITE;
    let name = format!("term41-{}", std::process::id());
    let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    // SAFETY: A page-file mapping uses the sentinel file handle. The name
    // is NUL-terminated and stays alive throughout the call.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            4096,
            wide.as_ptr(),
        )
    };
    assert!(!handle.is_null());
    let range = snapshot(&name, 2, 4, 4);
    let oversized = snapshot(&name, 2, 5, 4);
    // SAFETY: This is the sole handle returned by CreateFileMappingW.
    unsafe { CloseHandle(handle) };
    assert_eq!(range, Some(vec![0; 4]));
    assert_eq!(oversized, None);
    assert_eq!(snapshot(&name, 2, 4, 4), None);
}
