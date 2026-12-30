//! Which processes run and which started which, and ending exactly one of them.
//!
//! The parent that Windows records is only a number, which a stranger may have
//! by now. Here it counts only if that process is older than its child. What
//! may not be looked at is "unknown", never "gone". The working folder of
//! another process is not here: Windows documents no way to read it.

use std::io;

pub use mv_win::{end_process, CreationTime, EndOutcome, Parent, ProcessEntry, ProcessTable};

/// The processes above this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ancestors {
    /// Their numbers, the parent first. Each was proven to have started the one
    /// before it, and ran when it was asked.
    pub ids: Vec<u32>,
    /// Whether the last one's own parent is known to be gone. Otherwise there may
    /// be more: some process has that parent's number, and whether it is the
    /// parent could not be told.
    pub complete: bool,
}

/// Walk up from this process. Whatever is above an ancestor that has ended
/// cannot be found, and is not an ancestor here.
pub fn own_ancestors() -> io::Result<Ancestors> {
    let table = ProcessTable::read()?;
    let mut process = table
        .get(std::process::id())
        .ok_or_else(|| io::Error::other("Windows does not list this process itself"))?;
    let mut ids = Vec::new();
    // Ends, because each one is older than the one before.
    loop {
        process = match table.parent(process) {
            Parent::Running(parent) => parent,
            Parent::Gone => {
                return Ok(Ancestors {
                    ids,
                    complete: true,
                })
            }
            Parent::Unknown(_) => {
                return Ok(Ancestors {
                    ids,
                    complete: false,
                })
            }
        };
        ids.push(process.id());
    }
}
