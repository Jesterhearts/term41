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
    snapshot_with_cleanup(name, start, size, limit).map(|(bytes, _)| bytes)
}

/// Copy a range and retain the original shared memory object for later cleanup.
#[cfg(target_os = "macos")]
pub fn snapshot_with_cleanup(
    name: &str,
    start: usize,
    size: usize,
    limit: usize,
) -> Option<(Vec<u8>, SharedMemoryCleanup<'_>)> {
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
    let copied_all = unsafe {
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
        result == 0 && copied == len as u64
    };
    copied_all.then_some((bytes, SharedMemoryCleanup { name, fd }))
}

/// Holds the original shared memory descriptor until cleanup or discard.
#[cfg(target_os = "macos")]
pub struct SharedMemoryCleanup<'a> {
    name: &'a str,
    fd: rustix::fd::OwnedFd,
}

#[cfg(target_os = "macos")]
impl SharedMemoryCleanup<'_> {
    /// Unlink only after verifying that the name still resolves to the
    /// snapshot's object.
    ///
    /// The check is best effort. `shm_unlink` takes only a name, so a
    /// concurrent unlink and replacement between the check and the call can
    /// still win.
    pub fn unlink(self) -> Option<()> {
        use rustix::shm;

        let original = first_page_object_id(&self.fd)?;
        let current = shm::open(self.name, shm::OFlags::RDONLY, shm::Mode::empty()).ok()?;
        if first_page_object_id(&current)? != original {
            return None;
        }
        shm::unlink(self.name).ok()
    }
}

#[cfg(target_os = "macos")]
fn first_page_object_id(fd: &rustix::fd::OwnedFd) -> Option<u64> {
    use mach2::traps::mach_task_self;
    use mach2::vm::mach_vm_region_recurse;
    use mach2::vm_region::vm_region_submap_info_64;
    use rustix::mm::MapFlags;
    use rustix::mm::ProtFlags;
    use rustix::mm::mmap;
    use rustix::mm::munmap;

    // XNU's pshm_stat leaves st_dev and st_ino zero. Separate shared memory
    // objects get separate backing VM objects; MAP_SHARED exposes the same
    // first backing object for each open of a given name. The live fd pins it.
    // SAFETY: The OS chooses a fresh address. We query its region metadata
    // into a buffer with the Mach ABI's layout and do not access mapped bytes.
    unsafe {
        let base = mmap(
            std::ptr::null_mut(),
            1,
            ProtFlags::READ,
            MapFlags::SHARED,
            fd,
            0,
        )
        .ok()?;
        let mut address = base as u64;
        let mut size = 0;
        let mut depth = 0;
        let mut info = vm_region_submap_info_64::default();
        let mut count = vm_region_submap_info_64::count();
        let result = mach_vm_region_recurse(
            mach_task_self(),
            &mut address,
            &mut size,
            &mut depth,
            std::ptr::from_mut(&mut info).cast(),
            &mut count,
        );
        munmap(base, 1).ok()?;
        (result == 0
            && count == vm_region_submap_info_64::count()
            && address == base as u64
            && info.offset == 0
            && info.is_submap == 0
            && info.object_id_full != 0)
            .then_some(info.object_id_full)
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
    let name = format!("/term41-{}", std::process::id());
    create_posix_test_object(&name);
    let (range, cleanup) = snapshot_with_cleanup(&name, 2, 4, 4).unwrap();
    assert!(snapshot(&name, 2, 5, 4).is_none());
    assert_eq!(snapshot(&name, 2, 4, 4), Some(vec![0; 4]));
    cleanup.unlink().unwrap();
    assert_eq!(range, vec![0; 4]);
    assert_eq!(snapshot(&name, 2, 4, 4), None);
}

#[cfg(target_os = "macos")]
#[test]
fn snapshot_cleanup_preserves_a_replacement_with_the_same_size_and_owner() {
    use rustix::shm;
    let name = format!("/term41-replace-{}", std::process::id());
    create_posix_test_object(&name);
    let (_, cleanup) = snapshot_with_cleanup(&name, 0, 4, 4).unwrap();
    shm::unlink(&name).unwrap();
    create_posix_test_object(&name);
    let removed = cleanup.unlink();
    let replacement = snapshot(&name, 0, 4, 4);
    let _ = shm::unlink(&name);
    assert_eq!(removed, None);
    assert_eq!(replacement, Some(vec![0; 4]));
}

#[cfg(all(target_os = "macos", test))]
fn create_posix_test_object(name: &str) {
    use rustix::shm;
    let fd = shm::open(
        name,
        shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
        shm::Mode::RUSR | shm::Mode::WUSR,
    )
    .unwrap();
    rustix::fs::ftruncate(&fd, 16384).unwrap();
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
