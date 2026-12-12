use std::io;
use std::mem::size_of;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::Security::ACCESS_ALLOWED_ACE;
use windows_sys::Win32::Security::ACL;
use windows_sys::Win32::Security::ACL_REVISION;
use windows_sys::Win32::Security::AddAccessAllowedAce;
use windows_sys::Win32::Security::CreateWellKnownSid;
use windows_sys::Win32::Security::GetLengthSid;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::InitializeAcl;
use windows_sys::Win32::Security::InitializeSecurityDescriptor;
use windows_sys::Win32::Security::SE_DACL_PROTECTED;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Security::SECURITY_DESCRIPTOR;
use windows_sys::Win32::Security::SECURITY_MAX_SID_SIZE;
use windows_sys::Win32::Security::SetSecurityDescriptorControl;
use windows_sys::Win32::Security::SetSecurityDescriptorDacl;
use windows_sys::Win32::Security::TOKEN_GROUPS;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Security::TokenLogonSid;
use windows_sys::Win32::Security::WinCreatorOwnerRightsSid;
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::OpenProcessToken;
use windows_sys::core::BOOL;

use super::raw;

pub(super) struct PipeSecurity {
    descriptor: SECURITY_DESCRIPTOR,
    _acl: Vec<u32>,
}

impl PipeSecurity {
    pub(super) fn new() -> io::Result<Self> {
        let mut token = null_mut();
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut bytes = 0;
        if unsafe { GetTokenInformation(raw(&token), TokenLogonSid, null_mut(), 0, &mut bytes) }
            == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(error);
            }
        }
        if (bytes as usize) < size_of::<TOKEN_GROUPS>() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "No Windows logon SID for ConPTY pipes",
            ));
        }
        let mut groups = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        check(unsafe {
            GetTokenInformation(
                raw(&token),
                TokenLogonSid,
                groups.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        })?;
        let groups = unsafe { &*groups.as_ptr().cast::<TOKEN_GROUPS>() };
        let logon = groups.Groups[0].Sid;
        if groups.GroupCount != 1 || logon.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "No Windows logon SID for ConPTY pipes",
            ));
        }
        let mut owner = [0u32; SECURITY_MAX_SID_SIZE as usize / size_of::<u32>()];
        let mut owner_bytes = SECURITY_MAX_SID_SIZE;
        let owner = owner.as_mut_ptr().cast();
        check(unsafe {
            CreateWellKnownSid(
                WinCreatorOwnerRightsSid,
                null_mut(),
                owner,
                &mut owner_bytes,
            )
        })?;
        let acl_bytes = size_of::<ACL>()
            + 2 * (size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>())
            + unsafe { GetLengthSid(logon) } as usize
            + owner_bytes as usize;
        let mut storage = vec![0u32; acl_bytes.div_ceil(size_of::<u32>())];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = (&raw mut descriptor).cast();
        unsafe {
            check(InitializeAcl(acl, acl_bytes as u32, ACL_REVISION))?;
            check(AddAccessAllowedAce(acl, ACL_REVISION, READ_CONTROL, owner))?;
            check(AddAccessAllowedAce(
                acl,
                ACL_REVISION,
                FILE_ALL_ACCESS,
                logon,
            ))?;
            check(InitializeSecurityDescriptor(
                sd,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
            check(SetSecurityDescriptorControl(
                sd,
                SE_DACL_PROTECTED,
                SE_DACL_PROTECTED,
            ))?;
        }
        Ok(Self {
            descriptor,
            _acl: storage,
        })
    }

    pub(super) fn attributes(&mut self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&raw mut self.descriptor).cast(),
            bInheritHandle: 0,
        }
    }
}

fn check(result: BOOL) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
