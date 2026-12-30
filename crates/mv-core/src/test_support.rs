//! Platform-specific test support primitives.

// Unix security and process tests need Windows equivalents before they can run there.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(unix, windows)))]
compile_error!("mv-core supports only Unix and Windows targets");
