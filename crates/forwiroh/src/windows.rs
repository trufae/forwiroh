//! Owner-only Windows security for the state directory and local control pipe.
use std::{
    ffi::CStr,
    io,
    mem::MaybeUninit,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidA, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SE_KERNEL_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
        SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

// Owner Rights and SYSTEM only; child files/directories inherit this ACL.
const OWNER_DACL: &str = "D:P(A;OICI;GA;;;OW)(A;OICI;GA;;;SY)";

pub struct OwnerSecurity(*mut core::ffi::c_void);

impl OwnerSecurity {
    pub fn new() -> io::Result<Self> {
        Self::from_sddl(OWNER_DACL)
    }

    pub fn for_control_pipe() -> io::Result<Self> {
        with_current_user_sid(|sid| {
            let mut owner = ptr::null_mut();
            // SAFETY: sid is live and owner is a writable output slot.
            if unsafe { ConvertSidToStringSidA(sid, &mut owner) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the conversion allocated a NUL-terminated SID string with LocalAlloc.
            let sddl = unsafe {
                let description = format!(
                    "O:{}{OWNER_DACL}",
                    CStr::from_ptr(owner.cast()).to_string_lossy()
                );
                LocalFree(owner.cast());
                description
            };
            // A token's default owner can be a group. Use the actual user SID for the pipe.
            Self::from_sddl(&sddl)
        })
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: SDDL is NUL terminated and descriptor is a valid output slot.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }

    pub fn apply(&self, path: &Path) -> io::Result<()> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: path is NUL terminated; the descriptor lives through this call.
        if unsafe {
            SetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                self.0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for OwnerSecurity {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by Windows with LocalAlloc or is null.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn with_current_user_sid<T>(f: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    let mut token = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a process pseudohandle and token is a writable output slot.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a newly owned, valid handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };

    #[repr(C)]
    struct TokenUserBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut user = MaybeUninit::<TokenUserBuffer>::uninit();
    let mut length = 0;
    // SAFETY: the buffer is aligned and has room for TOKEN_USER and the largest Windows SID.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of::<TokenUserBuffer>() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation initialized TOKEN_USER. Its SID stays live during f.
    f(unsafe { (*user.as_ptr()).user.User.Sid })
}

pub fn verify_control_pipe_owner(pipe: BorrowedHandle<'_>) -> io::Result<()> {
    with_current_user_sid(|sid| verify_pipe_owner(pipe, sid))
}

fn verify_pipe_owner(pipe: BorrowedHandle<'_>, expected: PSID) -> io::Result<()> {
    let mut owner = ptr::null_mut();
    let mut descriptor = OwnerSecurity(ptr::null_mut());
    // SAFETY: pipe is live, and the returned owner SID borrows the allocated descriptor.
    let error = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor.0,
        )
    };
    if error != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    // SAFETY: expected and any returned owner are valid SIDs for the duration of this call.
    if owner.is_null() || unsafe { EqualSid(owner, expected) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "control pipe owner mismatch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsHandle;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
    use windows_sys::Win32::Security::{CreateWellKnownSid, WinWorldSid};

    #[tokio::test]
    async fn control_pipe_owner_must_match() {
        let name = format!(
            r"\\.\pipe\forwiroh-owner-test-{}",
            crate::pairing::random().unwrap()
        );
        let security = OwnerSecurity::for_control_pipe().unwrap();
        let mut attributes = security.attributes();
        // SAFETY: the test retains the descriptor and attributes during pipe creation.
        let _server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .create_with_security_attributes_raw(&name, ptr::from_mut(&mut attributes).cast())
        }
        .unwrap();
        let client = ClientOptions::new().open(name).unwrap();
        verify_control_pipe_owner(client.as_handle()).unwrap();

        let mut other_sid = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u32>())];
        let mut length = size_of_val(&other_sid) as u32;
        let other_sid = other_sid.as_mut_ptr().cast();
        // SAFETY: other_sid points to an aligned buffer large enough for a well-known SID.
        assert_ne!(
            unsafe { CreateWellKnownSid(WinWorldSid, ptr::null_mut(), other_sid, &mut length) },
            0
        );
        let error = verify_pipe_owner(client.as_handle(), other_sid).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
