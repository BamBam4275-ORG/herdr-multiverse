//! Logon sessions.
//!
//! Every process runs in the logon session of its token, and a process gets
//! the token of the one that started it. A session ends when the last token
//! that refers to it is deleted
//! ([LSA_AP_LOGON_TERMINATED](https://learn.microsoft.com/en-us/windows/win32/api/ntsecpkg/nc-ntsecpkg-lsa_ap_logon_terminated)).
//! So once a session is gone, no process of it is left, and a restart of
//! Windows ends them all.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use std::slice;

use windows_sys::Win32::Foundation::LUID;
use windows_sys::Win32::Security::Authentication::Identity::{
    LsaEnumerateLogonSessions, LsaFreeReturnBuffer, LsaNtStatusToWinError,
};
use windows_sys::Win32::Security::{GetTokenInformation, TokenStatistics, TOKEN_STATISTICS};

use crate::private::own_token;

fn number(id: &LUID) -> u64 {
    (u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart)
}

/// The number of the logon session this process runs in. After a restart
/// another session may get the same number.
pub fn current_logon_session() -> io::Result<u64> {
    let token = own_token()?;
    let mut facts = TOKEN_STATISTICS::default();
    let mut length = 0u32;
    // SAFETY: `token` is open for the call. `facts` is a live, writable value
    // of the type this information class fills, and the size passed is its own.
    // `length` is live and writable.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            (&raw mut facts).cast(),
            size_of_val(&facts) as u32,
            &raw mut length,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(number(&facts.AuthenticationId))
}

/// Whether a logon session with this number exists now, whoever it belongs to.
///
/// Microsoft: [LsaEnumerateLogonSessions](https://learn.microsoft.com/en-us/windows/win32/api/ntsecapi/nf-ntsecapi-lsaenumeratelogonsessions).
/// The page names no privilege that a caller needs.
pub fn logon_session_exists(session: u64) -> io::Result<bool> {
    let mut count = 0u32;
    let mut list: *mut LUID = null_mut();
    // SAFETY: both arguments are live and writable outputs.
    let status = unsafe { LsaEnumerateLogonSessions(&raw mut count, &raw mut list) };
    if status != 0 {
        // SAFETY: the function only translates a number.
        let code = unsafe { LsaNtStatusToWinError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    if list.is_null() {
        // This process itself runs in a session, so an empty list is no answer.
        return Err(io::Error::other("Windows listed no logon sessions"));
    }
    // SAFETY: the call succeeded, so `list` leads to `count` LUIDs, which stay
    // alive and unchanged until they are freed below.
    let found = unsafe { slice::from_raw_parts(list, count as usize) }
        .iter()
        .any(|id| number(id) == session);
    // SAFETY: `list` came from the call above, which documents this function
    // for freeing it, and is not used again.
    unsafe { LsaFreeReturnBuffer(list.cast_const().cast()) };
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if the number is put together differently on the two sides, if the
    /// list is read wrongly, or if every number counts as a session.
    #[test]
    fn only_a_real_session_exists() {
        let own = current_logon_session().unwrap();
        assert!(logon_session_exists(own).unwrap());
        // SYSTEM's own session has this fixed number.
        assert!(logon_session_exists(0x3e7).unwrap());
        assert!(!logon_session_exists(u64::MAX).unwrap());
    }
}
