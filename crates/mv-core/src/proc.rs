//! Platform-specific proc primitives.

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

/// What one standard stream of a [`GroupChild`] is connected to. There is no
/// way to share the caller's own stream: nobody who bounds a child wants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildStream {
    /// A pipe that [`GroupChild::finish`] feeds or drains.
    Piped,
    /// The null device: reads as empty, and takes and forgets every byte.
    Null,
}

/// The three standard streams [`GroupChild::spawn`] gives its child. They
/// replace whatever stdio the command itself was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildStreams {
    pub stdin: ChildStream,
    pub stdout: ChildStream,
    pub stderr: ChildStream,
}

impl ChildStreams {
    /// All three on the null device.
    pub const NULL: Self = Self {
        stdin: ChildStream::Null,
        stdout: ChildStream::Null,
        stderr: ChildStream::Null,
    };

    /// Both outputs piped, and stdin as given.
    pub const fn capture(stdin: ChildStream) -> Self {
        Self {
            stdin,
            stdout: ChildStream::Piped,
            stderr: ChildStream::Piped,
        }
    }
}
