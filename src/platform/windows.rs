// SPDX-License-Identifier: MPL-2.0
use anyhow::{ensure, Result};
use std::{
    fs::OpenOptions,
    io,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::Threading::*,
};

pub fn check(result: i32) -> Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn handle(raw: HANDLE) -> Result<OwnedHandle> {
    ensure!(
        !raw.is_null() && raw != INVALID_HANDLE_VALUE,
        "Windows handle creation failed: {}",
        io::Error::last_os_error()
    );
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn status(code: u32) -> Result<()> {
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32).into());
    }
    Ok(())
}

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);
impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

/// Restrict a directory to its owner; optionally grant an ephemeral LPAC SID.
/// Apply before creating children so they inherit the same protected ACL.
pub fn directory_acl(path: &Path, app: Option<(PSID, u32)>) -> Result<()> {
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    ensure!(
        file.metadata()?.is_dir() && !super::is_link(&file.metadata()?),
        "not a regular directory"
    );
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = handle(token)?;
        let mut size = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        ensure!(size > 0, "cannot query current Windows user");
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;
        let user = (*(buffer.as_ptr().cast::<TOKEN_USER>())).User.Sid;
        let mut owner = null_mut();
        let mut sd = SecurityDescriptor(null_mut());
        status(GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd.0,
        ))?;
        if EqualSid(user, owner) == 0 {
            // Elevated Windows tokens may create files owned by the token's
            // default owner group (normally Administrators). Accept only that
            // exact owner, then transfer ownership to the actual user SID.
            let mut size = 0;
            GetTokenInformation(token.as_raw_handle(), TokenOwner, null_mut(), 0, &mut size);
            ensure!(size > 0, "cannot query Windows token owner");
            let mut default_owner = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
            check(GetTokenInformation(
                token.as_raw_handle(),
                TokenOwner,
                default_owner.as_mut_ptr().cast(),
                size,
                &mut size,
            ))?;
            let default_sid = (*(default_owner.as_ptr().cast::<TOKEN_OWNER>())).Owner;
            ensure!(
                EqualSid(default_sid, owner) != 0,
                "state directory must be owned by the current user or token default owner"
            );
            let ownership = OpenOptions::new()
                .access_mode(WRITE_OWNER)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            status(SetSecurityInfo(
                ownership.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                user,
                null_mut(),
                null(),
                null(),
            ))?;
        }
        // ACL header + ACE headers + variable-size SIDs; aligned DWORD storage.
        let bytes = 8 + 8 + GetLengthSid(user) + app.map_or(0, |(sid, _)| 8 + GetLengthSid(sid));
        let mut acl = vec![0u32; (bytes as usize).div_ceil(4)];
        let ptr = acl.as_mut_ptr().cast::<ACL>();
        check(InitializeAcl(ptr, bytes, ACL_REVISION))?;
        let flags = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
        check(AddAccessAllowedAceEx(
            ptr,
            ACL_REVISION,
            flags,
            FILE_ALL_ACCESS,
            user,
        ))?;
        if let Some((sid, access)) = app {
            check(AddAccessAllowedAceEx(ptr, ACL_REVISION, flags, access, sid))?;
        }
        status(SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            ptr,
            null(),
        ))?;
    }
    Ok(())
}
