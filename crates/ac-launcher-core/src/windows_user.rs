//! What only the user the launcher runs as may open, on Windows: the access
//! list for the control pipe and for a file that holds a secret; and which
//! paths are not on this computer.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, GetDriveTypeW,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

/// A kernel handle closed once, when dropped.
pub(crate) struct Owned(pub(crate) HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Owned {}
// SAFETY: as above; the operations used on it are thread-safe.
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was returned open by the system and is closed
        // exactly once, here.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// NUL-terminated UTF-16.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The current user's SID as text (`S-1-5-...`).
fn current_user_sid() -> io::Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the process pseudo-handle needs no closing; `token` receives
    // an open handle on success, owned below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Owned(token);
    let mut needed = 0u32;
    // SAFETY: a null buffer of length 0 asks for the size only.
    unsafe {
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &raw mut needed);
    }
    // The buffer is u64-aligned, as a TOKEN_USER (pointers) needs.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    let length = u32::try_from(buffer.len() * 8).unwrap_or(u32::MAX);
    // SAFETY: `buffer` holds `length` writable bytes.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            length,
            &raw mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above filled the buffer with a TOKEN_USER whose SID
    // points into the same buffer, which outlives its use here.
    let user: TOKEN_USER = unsafe { std::ptr::read(buffer.as_ptr().cast()) };
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: the SID is valid (above); `text` receives a LocalAlloc'd
    // string on success, freed below.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `text` is a NUL-terminated UTF-16 string from the system.
    let sid = unsafe {
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    };
    // SAFETY: allocated by ConvertSidToStringSidW with LocalAlloc.
    unsafe {
        LocalFree(text.cast());
    }
    Ok(sid)
}

/// A descriptor that grants the current user everything and nobody else
/// anything, whatever the folder would hand down.
pub(crate) struct UserOnly(PSECURITY_DESCRIPTOR);

impl UserOnly {
    pub(crate) fn new() -> io::Result<Self> {
        descriptor_of(&format!("D:P(A;;GA;;;{})", current_user_sid()?))
    }

    /// For a create call; valid while `self` lives.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for UserOnly {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion in `new`, freed once, here;
        // what was created with it keeps its own copy.
        unsafe {
            LocalFree(self.0.cast());
        }
    }
}

/// The descriptor an access list written as text (SDDL) describes.
fn descriptor_of(sddl: &str) -> io::Result<UserOnly> {
    let sddl = wide(sddl);
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `descriptor` receives a LocalAlloc'd
    // descriptor on success, freed on drop.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(UserOnly(descriptor))
}

/// Creates a new file (failing when it exists) that only the current user
/// opens. A rename inside the volume keeps it so.
pub(crate) fn create_for_this_user(path: &Path) -> io::Result<File> {
    let only_me = UserOnly::new()?;
    let attributes = only_me.attributes();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `path` is NUL-terminated and `attributes` points at a valid
    // descriptor for the duration of the call.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            0,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just opened and is owned by nothing else.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Whether `path`'s drive letter is another computer's folder.
pub(crate) fn is_on_network_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = wide(&format!("{}:\\", char::from(letter)));
    // SAFETY: `root` is NUL-terminated.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

/// The access list of `path` as text (SDDL).
#[cfg(test)]
pub(crate) fn access_list_of(path: &Path) -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `path` is NUL-terminated; the parts not asked for may be null;
    // `descriptor` receives a LocalAlloc'd descriptor, freed below.
    let error = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error.cast_signed()));
    }
    access_list_text(&UserOnly(descriptor))
}

/// A descriptor's access list as the system writes it (SDDL).
#[cfg(test)]
fn access_list_text(descriptor: &UserOnly) -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: the descriptor is valid (above); `text` receives a LocalAlloc'd
    // string of `length` units, freed below.
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &raw mut text,
            &raw mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the system wrote `length` units at `text`.
    let shown =
        unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(text, length as usize)) };
    // SAFETY: allocated by the conversion with LocalAlloc.
    unsafe {
        LocalFree(text.cast());
    }
    Ok(shown.trim_end_matches('\0').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_file_lets_in_its_user_only() {
        let folder =
            std::env::temp_dir().join(format!("openac-secret-file-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("secret.json");
        // An ordinary file there first: it is replaced, its access list too.
        std::fs::write(&file, "old").unwrap();
        crate::fsutil::write_secret(&file, b"new").unwrap();
        let sid = current_user_sid().unwrap();
        // This user, with full access, and nobody else; nothing handed down
        // by the folder. Written as the system writes it: some users have a
        // short name there instead of their SID.
        let expected = descriptor_of(&format!("D:P(A;;FA;;;{sid})")).unwrap();
        assert_eq!(
            access_list_of(&file).unwrap(),
            access_list_text(&expected).unwrap()
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        crate::fsutil::write_secret(&file, b"again").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"again");
        let _ = std::fs::remove_dir_all(folder);
    }
}
