use std::ffi::c_void;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
use windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::ACCESS_ALLOWED_ACE;
use windows_sys::Win32::Security::ACE_HEADER;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::Authorization::GetSecurityInfo;
use windows_sys::Win32::Security::Authorization::SDDL_REVISION_1;
use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
use windows_sys::Win32::Security::CONTAINER_INHERIT_ACE;
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::Security::EqualSid;
use windows_sys::Win32::Security::GetAce;
use windows_sys::Win32::Security::GetSecurityDescriptorControl;
use windows_sys::Win32::Security::GetSidSubAuthority;
use windows_sys::Win32::Security::GetSidSubAuthorityCount;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::LABEL_SECURITY_INFORMATION;
use windows_sys::Win32::Security::OBJECT_INHERIT_ACE;
use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
use windows_sys::Win32::Security::PSID;
use windows_sys::Win32::Security::SE_DACL_PROTECTED;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Security::SYSTEM_MANDATORY_LABEL_ACE;
use windows_sys::Win32::Security::TOKEN_GROUPS;
use windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS;
use windows_sys::Win32::Security::TOKEN_MANDATORY_LABEL;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Security::TOKEN_USER;
use windows_sys::Win32::Security::TokenIntegrityLevel;
use windows_sys::Win32::Security::TokenLogonSid;
use windows_sys::Win32::Security::TokenUser;
use windows_sys::Win32::Storage::FileSystem::CREATE_NEW;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::Storage::FileSystem::CreateFileW;
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::Console::GetConsoleProcessList;
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_MEDIUM_RID;
use windows_sys::Win32::System::SystemServices::SYSTEM_MANDATORY_LABEL_ACE_TYPE;
use windows_sys::Win32::System::SystemServices::SYSTEM_MANDATORY_LABEL_NO_READ_UP;
use windows_sys::Win32::System::SystemServices::SYSTEM_MANDATORY_LABEL_NO_WRITE_UP;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::OpenProcessToken;

pub(super) type PrivateDir = File;

pub(super) fn broker_dir_name() -> io::Result<String> {
    let console = console_scope(unsafe { GetConsoleWindow() }, has_console)?;
    let session = graphical_session_id()?;
    let sid = String::from_utf16(&logon_sid_string()?).map_err(io::Error::other)?;
    // Separate election locks as well as proofs for distinct logons in the
    // same desktop session. Neither logon can use the other's broker.
    Ok(match console {
        Some(window) => format!("term41-instance-console-v2-{session}-{sid}-{window:08x}"),
        None => format!("term41-instance-desktop-v2-{session}-{sid}"),
    })
}

fn console_scope(
    window: HWND,
    has_console: impl FnOnce() -> io::Result<bool>,
) -> io::Result<Option<u32>> {
    let window = window as usize as u32;
    if window != 0 {
        Ok(Some(window))
    } else if has_console()? {
        Err(io::Error::other("attached console has no window identity"))
    } else {
        Ok(None)
    }
}

fn has_console() -> io::Result<bool> {
    let mut pid = 0;
    if unsafe { GetConsoleProcessList(&mut pid, 1) } != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_INVALID_HANDLE as i32) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn graphical_session_id() -> io::Result<u32> {
    let mut session = 0;
    // SAFETY: The output pointer refers to a live u32 for the duration of the
    // call.
    let ok = unsafe {
        windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            std::process::id(),
            &mut session,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(session)
    }
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: These Windows APIs allocate their output with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

pub(super) fn create_private_dir(path: &Path) -> io::Result<PrivateDir> {
    let token = query_token(TokenUser, size_of::<TOKEN_USER>())?;
    // SAFETY: The aligned buffer contains a TOKEN_USER and keeps its SID live.
    let sid = unsafe { (*token.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    create_directory(path, sid)?;
    // Deny delete sharing so the validated directory cannot be replaced while
    // in use. Open the reparse point itself so a junction cannot redirect
    // validation.
    let dir = OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !is_private(&dir, sid)?
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "term41 runtime directory is not private: {}",
                path.display()
            ),
        ));
    }
    Ok(dir)
}

pub(super) fn can_forward_launch() -> io::Result<bool> {
    let token = query_token(TokenIntegrityLevel, size_of::<TOKEN_MANDATORY_LABEL>())?;
    // SAFETY: Windows returned an aligned label with a valid SID inside token.
    let rid =
        unsafe { integrity_rid((*token.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid) }?;
    // Only ordinary launches participate in IPC. Other integrity levels
    // start their own sessions without exposing a forwarding endpoint.
    Ok(rid == SECURITY_MANDATORY_MEDIUM_RID as u32)
}

// The SID must be valid and live for the duration of the call.
unsafe fn integrity_rid(sid: PSID) -> io::Result<u32> {
    // SAFETY: The caller supplies a valid SID, and the index is in its
    // subauthority list.
    unsafe {
        let last = (*GetSidSubAuthorityCount(sid))
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("empty integrity SID"))?;
        Ok(*GetSidSubAuthority(sid, u32::from(last)))
    }
}

fn query_token(
    class: TOKEN_INFORMATION_CLASS,
    min_size: usize,
) -> io::Result<Vec<usize>> {
    let mut handle = ptr::null_mut();
    // SAFETY: Windows writes an owned token handle on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken transferred ownership of the handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut size = 0;
    // SAFETY: A null buffer requests only the required byte count.
    unsafe { GetTokenInformation(handle.as_raw_handle(), class, ptr::null_mut(), 0, &mut size) };
    if (size as usize) < min_size {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: The buffer has pointer alignment and the requested capacity.
    if unsafe {
        GetTokenInformation(
            handle.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

fn create_directory(
    path: &Path,
    sid: PSID,
) -> io::Result<()> {
    let sid = sid_string(sid)?;
    let descriptor: Vec<u16> = "O:"
        .encode_utf16()
        .chain(sid.iter().copied())
        .chain("D:P(A;OICI;FA;;;".encode_utf16())
        .chain(sid.iter().copied())
        .chain([u16::from(b')'), 0])
        .collect();
    create_directory_with_descriptor(path, &descriptor)
}

fn sid_string(sid: PSID) -> io::Result<Vec<u16>> {
    let mut sid_string = ptr::null_mut();
    // SAFETY: The token buffer containing sid is live throughout this call.
    if unsafe { ConvertSidToStringSidW(sid, &mut sid_string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = LocalAllocation(sid_string.cast());
    // SAFETY: Windows returns a null-terminated SID on success.
    let mut length = 0;
    while unsafe { *sid_string.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: length counts readable code units before the terminator.
    Ok(unsafe { std::slice::from_raw_parts(sid_string, length) }.to_vec())
}

fn logon_sid_string() -> io::Result<Vec<u16>> {
    let token = query_token(TokenLogonSid, size_of::<TOKEN_GROUPS>())?;
    // SAFETY: The aligned buffer contains the group count and first SID.
    let groups = unsafe { &*token.as_ptr().cast::<TOKEN_GROUPS>() };
    if groups.GroupCount != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "missing logon SID",
        ));
    }
    sid_string(groups.Groups[0].Sid)
}

pub(super) fn create_endpoint(path: &Path) -> io::Result<File> {
    let sid = logon_sid_string()?;
    // The launch proof is created with this policy already in force. Scope
    // access to the logon, deny read-up from low integrity, and remove the
    // owner's implicit ability to rewrite the DACL in another logon.
    let descriptor: Vec<u16> = "D:P(A;;RC;;;OW)(A;;FA;;;"
        .encode_utf16()
        .chain(sid.iter().copied())
        .chain(")S:P(ML;;NRNW;;;ME)".encode_utf16())
        .chain([0])
        .collect();
    let security = parse_descriptor(&descriptor)?;
    let attributes = security_attributes(&security);
    let path = wide_path(path)?;
    // SAFETY: The terminated path and security descriptor outlive the call.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW transferred ownership of the handle.
    let endpoint = unsafe { File::from_raw_handle(handle) };
    if !has_endpoint_integrity_label(&endpoint)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "launch endpoint lacks the required integrity label",
        ));
    }
    Ok(endpoint)
}

fn has_endpoint_integrity_label(endpoint: &File) -> io::Result<bool> {
    let mut label = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: The handle and output pointers are valid. The returned
    // descriptor owns the ACL that contains the integrity label.
    let status = unsafe {
        GetSecurityInfo(
            endpoint.as_raw_handle(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut label,
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = LocalAllocation(descriptor);
    // SAFETY: The descriptor is still live. Read the label only after
    // checking the entry's type.
    unsafe {
        if label.is_null() || (*label).AceCount != 1 {
            return Ok(false);
        }
        let mut ace = ptr::null_mut();
        if GetAce(label, 0, &mut ace) == 0 {
            return Err(io::Error::last_os_error());
        }
        if u32::from((*ace.cast::<ACE_HEADER>()).AceType) != SYSTEM_MANDATORY_LABEL_ACE_TYPE {
            return Ok(false);
        }
        let ace = ace.cast::<SYSTEM_MANDATORY_LABEL_ACE>();
        let policy = SYSTEM_MANDATORY_LABEL_NO_READ_UP | SYSTEM_MANDATORY_LABEL_NO_WRITE_UP;
        Ok((*ace).Mask & policy == policy
            && integrity_rid(ptr::addr_of_mut!((*ace).SidStart).cast())?
                == SECURITY_MANDATORY_MEDIUM_RID as u32)
    }
}

fn parse_descriptor(descriptor: &[u16]) -> io::Result<LocalAllocation> {
    if descriptor.last() != Some(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut security = ptr::null_mut();
    // SAFETY: The descriptor is null-terminated and security is an output
    // pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor.as_ptr(),
            SDDL_REVISION_1,
            &mut security,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalAllocation(security))
}

fn security_attributes(security: &LocalAllocation) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    path.push(0);
    Ok(path)
}

fn create_directory_with_descriptor(
    path: &Path,
    descriptor: &[u16],
) -> io::Result<()> {
    let security = parse_descriptor(descriptor)?;
    let attributes = security_attributes(&security);
    let path = wide_path(path)?;
    // SAFETY: The terminated path and descriptor stay live until the call
    // returns.
    if unsafe { CreateDirectoryW(path.as_ptr(), &attributes) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(error);
        }
    }
    Ok(())
}

fn is_private(
    dir: &File,
    user: PSID,
) -> io::Result<bool> {
    let mut owner = ptr::null_mut();
    let mut acl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: The directory handle and output pointers are valid. The returned
    // allocation owns the owner SID and ACL.
    let status = unsafe {
        GetSecurityInfo(
            dir.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = LocalAllocation(descriptor);
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: The descriptor owns the owner and DACL during these checks.
    // Check the ACE type before reading its variable-length access entry.
    unsafe {
        if GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) == 0 {
            return Err(io::Error::last_os_error());
        }
        if owner.is_null()
            || EqualSid(owner, user) == 0
            || control & SE_DACL_PROTECTED == 0
            || acl.is_null()
            || (*acl).AceCount != 1
        {
            return Ok(false);
        }
        let mut entry = ptr::null_mut();
        if GetAce(acl, 0, &mut entry) == 0 {
            return Err(io::Error::last_os_error());
        }
        let header = &*entry.cast::<ACE_HEADER>();
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || u32::from(header.AceFlags) != OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        {
            return Ok(false);
        }
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        Ok((*entry).Mask == FILE_ALL_ACCESS
            && EqualSid(ptr::addr_of_mut!((*entry).SidStart).cast(), user) != 0)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::process::Stdio;

    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::DuplicateTokenEx;
    use windows_sys::Win32::Security::GetLengthSid;
    use windows_sys::Win32::Security::ImpersonateLoggedOnUser;
    use windows_sys::Win32::Security::RevertToSelf;
    use windows_sys::Win32::Security::SID_AND_ATTRIBUTES;
    use windows_sys::Win32::Security::SecurityImpersonation;
    use windows_sys::Win32::Security::SetTokenInformation;
    use windows_sys::Win32::Security::TOKEN_ADJUST_DEFAULT;
    use windows_sys::Win32::Security::TOKEN_DUPLICATE;
    use windows_sys::Win32::Security::TOKEN_IMPERSONATE;
    use windows_sys::Win32::Security::TokenImpersonation;
    use windows_sys::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;
    use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

    use super::*;
    use crate::instance::tests::TestDir;

    const BROKER_TEST: &str = "TERM41_WINDOWS_BROKER_TEST";

    #[test]
    fn missing_console_identity_does_not_use_the_desktop_broker() {
        use crate::instance::windows_forwarding_scope;

        assert_eq!(console_scope(ptr::null_mut(), || Ok(false)).unwrap(), None);
        for (attachment, expected) in [
            (Ok(true), "attached console has no window identity"),
            (
                Err(io::Error::other("attachment lookup failed")),
                "attachment lookup failed",
            ),
        ] {
            let error = windows_forwarding_scope(
                || Ok(true),
                || console_scope(ptr::null_mut(), || attachment).map(|_| "desktop".into()),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    fn probe(
        case: &str,
        root: &Path,
        flags: u32,
    ) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "instance::windows::tests::broker_probe",
            "--nocapture",
        ])
        .env(BROKER_TEST, case)
        .env("TERM41_WINDOWS_BROKER_ROOT", root)
        .creation_flags(flags);
        cmd
    }

    #[test]
    fn distinct_consoles_and_desktop_elect_separately() {
        use std::io::BufRead;
        use std::io::BufReader;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = TestDir::new();
        let start_console = || {
            let mut child = probe("console", &dir.0, CREATE_NEW_CONSOLE)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let (seen, ready) = mpsc::channel();
            let stdout = child.stdout.take().unwrap();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.ends_with("console owns its broker") {
                        let _ = seen.send(());
                    }
                }
            });
            if let Err(error) = ready.recv_timeout(Duration::from_secs(15)) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("console broker did not become ready: {error}");
            }
            child
        };
        let mut first = start_console();
        let mut second = start_console();
        let desktop = probe("desktop", &dir.0, DETACHED_PROCESS).output();
        let first = first.wait();
        let second = second.wait();
        assert!(first.unwrap().success());
        assert!(second.unwrap().success());
        let desktop = desktop.unwrap();
        assert!(desktop.status.success(), "{desktop:?}");
    }

    #[test]
    fn broker_probe() {
        use std::io::Read;
        use std::sync::mpsc;
        use std::time::Duration;
        use std::time::Instant;

        use crate::instance::Election;
        use crate::instance::LaunchReply;
        use crate::instance::elect_before;
        use crate::instance::tests::launch;

        let Ok(case) = std::env::var(BROKER_TEST) else {
            return;
        };
        let root = std::env::var_os("TERM41_WINDOWS_BROKER_ROOT").unwrap();
        let root = Path::new(&root);
        let broker = broker_dir_name().unwrap();
        let prefix = match case.as_str() {
            "console" | "console-client" => "term41-instance-console-v2-",
            "desktop" | "desktop-client" => "term41-instance-desktop-v2-",
            _ => panic!("unexpected probe case: {case}"),
        };
        assert!(broker.starts_with(prefix), "{broker}");
        let dir = root.join(broker);
        let elect = |id| elect_before(&dir, &launch(id), Instant::now() + Duration::from_secs(5));
        if case.ends_with("-client") {
            assert!(matches!(elect(1).unwrap(), Election::Forwarded));
            return;
        }
        let Election::Master(master) = elect(0).unwrap() else {
            panic!("expected a dedicated {case} master");
        };
        let (send, received) = mpsc::channel();
        let server = master
            .listen_or_release(move |id, launch| send.send((id, launch)).is_ok())
            .unwrap();
        let verify_forwarding = || {
            let (client, flags) = if case == "console" {
                ("console-client", 0)
            } else {
                ("desktop-client", DETACHED_PROCESS)
            };
            std::thread::scope(|scope| {
                let client = scope.spawn(|| probe(client, root, flags).output().unwrap());
                let (id, forwarded) = received.recv_timeout(Duration::from_secs(5)).unwrap();
                server.complete(id, LaunchReply::Opened);
                assert_eq!(forwarded.command, launch(1).command);
                let output = client.join().unwrap();
                assert!(output.status.success(), "{output:?}");
            });
        };
        verify_forwarding();
        if case == "console" {
            println!("console owns its broker");
            assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
            verify_forwarding();
        }
    }

    #[test]
    fn rejects_an_existing_directory_that_grants_everyone_access() {
        let scratch = TestDir::unused_path();
        let descriptor: Vec<u16> = "D:P(A;OICI;FA;;;WD)".encode_utf16().chain([0]).collect();
        create_directory_with_descriptor(&scratch.0, &descriptor).unwrap();
        let error = create_private_dir(&scratch.0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("not private"));
    }

    #[test]
    fn endpoint_proof_cannot_be_read_at_low_integrity() {
        let scratch = TestDir::unused_path();
        let _directory = create_private_dir(&scratch.0).unwrap();
        let path = scratch.0.join("endpoint-v2");
        create_endpoint(&path).unwrap().write_all(b"proof").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"proof");

        let low_token = low_integrity_token();
        struct RevertImpersonation;
        impl Drop for RevertImpersonation {
            fn drop(&mut self) {
                // SAFETY: This guard is dropped on the thread that started
                // impersonating.
                if unsafe { RevertToSelf() } == 0 {
                    std::process::abort();
                }
            }
        }
        // SAFETY: The impersonation token stays live throughout the call.
        assert_ne!(
            unsafe { ImpersonateLoggedOnUser(low_token.as_raw_handle()) },
            0
        );
        let guard = RevertImpersonation;
        let result = std::fs::read(&path);
        drop(guard);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    fn low_integrity_token() -> OwnedHandle {
        let mut source = ptr::null_mut();
        // SAFETY: Windows writes a token handle into source.
        assert_ne!(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut source) },
            0
        );
        // SAFETY: A successful call transfers ownership.
        let source = unsafe { OwnedHandle::from_raw_handle(source) };
        let mut token = ptr::null_mut();
        // SAFETY: source is a live token and token points to valid output
        // storage.
        assert_ne!(
            unsafe {
                DuplicateTokenEx(
                    source.as_raw_handle(),
                    TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_IMPERSONATE,
                    ptr::null(),
                    SecurityImpersonation,
                    TokenImpersonation,
                    &mut token,
                )
            },
            0
        );
        // SAFETY: A successful call transfers ownership.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let low_sid: Vec<u16> = "S-1-16-4096".encode_utf16().chain([0]).collect();
        let mut sid = ptr::null_mut();
        // SAFETY: The SID string is terminated and the output pointer is valid.
        assert_ne!(
            unsafe { ConvertStringSidToSidW(low_sid.as_ptr(), &mut sid) },
            0
        );
        let _sid = LocalAllocation(sid);
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_INTEGRITY as u32,
            },
        };
        // SAFETY: The label and its SID stay live during the call. Windows
        // expects the size of the structure plus the referenced SID.
        assert_ne!(
            unsafe {
                SetTokenInformation(
                    token.as_raw_handle(),
                    TokenIntegrityLevel,
                    ptr::from_ref(&label).cast(),
                    size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(sid),
                )
            },
            0
        );
        token
    }
}
