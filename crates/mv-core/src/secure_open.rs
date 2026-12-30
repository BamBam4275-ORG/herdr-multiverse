//! Platform-specific secure open primitives.

// Unix security and process tests need Windows equivalents before they can run there.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::open_absolute_file;
#[cfg(windows)]
pub use windows::open_regular;

#[cfg(not(any(unix, windows)))]
compile_error!("mv-core supports only Unix and Windows targets");
