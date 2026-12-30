//! Questions to the operating system: random bytes and free disk space.

use std::io;
use std::path::Path;

/// Fill `bytes` with random bytes that are fit for a secret: from
/// `/dev/urandom` on Unix, and from the system's preferred generator on
/// Windows.
pub fn random_bytes(bytes: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(bytes)
    }
    #[cfg(windows)]
    {
        mv_win::fill_random(bytes)
    }
}

/// The bytes an ordinary user may still write on the volume of `path`. On
/// Windows `path` must be a folder.
pub fn free_space(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path)?;
        if stat.f_frsize == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "statvfs fragment size is 0",
            ));
        }
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    #[cfg(windows)]
    {
        mv_win::free_space(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if the bytes are not filled in, or are the same twice.
    #[test]
    fn random_bytes_differ_each_time() {
        let (mut first, mut second) = ([0u8; 32], [0u8; 32]);
        random_bytes(&mut first).unwrap();
        random_bytes(&mut second).unwrap();
        assert_ne!(first, [0u8; 32]);
        assert_ne!(first, second);
    }

    /// Fails if a working folder has no free space, or a missing one some.
    #[test]
    fn free_space_is_that_of_an_existing_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_space(dir.path()).unwrap() > 0);
        free_space(&dir.path().join("missing")).unwrap_err();
    }
}
