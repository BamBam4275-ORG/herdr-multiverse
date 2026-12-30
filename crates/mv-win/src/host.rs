//! Questions to the system itself: random bytes, and free space on a volume.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Security::Cryptography::{
    BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

/// Fill `bytes` from the random number generator that the system prefers. It
/// is fit for secrets. After an error the contents mean nothing.
///
/// Microsoft: [BCryptGenRandom](https://learn.microsoft.com/en-us/windows/win32/api/bcrypt/nf-bcrypt-bcryptgenrandom).
pub fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    let length = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many random bytes"))?;
    // SAFETY: `bytes` is live and writable for `length` bytes, its own length.
    // The algorithm handle must be null together with this flag.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            length,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        // SAFETY: this pure conversion takes any NTSTATUS value.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(())
}

/// The bytes that this user may still write on the volume that holds the
/// existing folder `folder`. A quota for the user is taken into account.
///
/// Microsoft: [GetDiskFreeSpaceExW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getdiskfreespaceexw).
pub fn free_space(folder: &Path) -> io::Result<u64> {
    // The page asks for a trailing separator only for network shares, where
    // joining an empty name adds one everywhere.
    let mut name: Vec<u16> = std::path::absolute(folder)?
        .join("")
        .as_os_str()
        .encode_wide()
        .collect();
    if name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL",
        ));
    }
    name.push(0);
    let mut available = 0u64;
    // SAFETY: `name` is live and NUL-terminated, and `available` is a live,
    // writable output. The two outputs passed as null are optional.
    let ok =
        unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &raw mut available, null_mut(), null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if the buffer is not filled to its end, or if two calls give the
    /// same bytes. 32 random bytes are all zero, or repeat, practically never.
    #[test]
    fn random_bytes_fill_the_whole_buffer_and_differ() {
        let (mut first, mut second) = ([0u8; 64], [0u8; 64]);
        fill_random(&mut first).unwrap();
        fill_random(&mut second).unwrap();
        assert_ne!(first[..32], [0u8; 32]);
        assert_ne!(first[32..], [0u8; 32]);
        assert_ne!(first, second);
        fill_random(&mut []).unwrap();
    }

    /// Fails if a folder on a working volume has no free space, or if a
    /// missing one gets an answer.
    #[test]
    fn free_space_needs_an_existing_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_space(dir.path()).unwrap() > 0);
        free_space(&dir.path().join("missing")).unwrap_err();
    }
}
