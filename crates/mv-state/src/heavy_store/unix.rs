//! A slot on Unix: an exclusive `flock`, which a wrapped child inherits.

use std::os::fd::{AsFd, BorrowedFd};

use rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
use rustix::process::getpgrp;

use super::*;

/// Its lock lasts until the last descriptor to it is closed.
pub(super) type HeldSlot = File;

/// Try once to take the slot, creating its file.
pub(super) fn take_slot(
    _state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<Option<HeldSlot>, StoreError> {
    let file = root
        .open_file(name, true)?
        .ok_or_else(|| invalid(&format!("{name} disappeared")))?;
    Ok(try_lock_file(&file)?.then_some(file))
}

/// Whether the slot is held now. A missing one is not.
pub(super) fn slot_is_held(
    _state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<bool, StoreError> {
    Ok(probe_file(root.open_file(name, false)?)? == Some(true))
}

/// The wrapper's own process group, if it is one to record.
pub(super) fn process_group() -> Option<u32> {
    u32::try_from(getpgrp().as_raw_nonzero().get())
        .ok()
        .filter(|pgid| *pgid > 1)
}

impl SlotGuard {
    /// Replace the holder record's `pgid` with the group the wrapper just
    /// started the command in (`Command::process_group(0)`), so an orphan
    /// left by that command is attributed to its own group. Only this
    /// slot's owner writes its holder record, and the write is an atomic
    /// rename, so no lock is taken. Attribution only: the slot's liveness is
    /// still its `flock`, and nothing here probes or signals the group.
    pub fn record_pgid(&mut self, pgid: u32) -> Result<(), StoreError> {
        if pgid <= 1 {
            return Err(invalid("invalid process group"));
        }
        let mut holder = (*self.holder).clone();
        holder.pgid = Some(pgid);
        let queue = Queue::open(&self.state_dir, false)?
            .ok_or_else(|| invalid("heavy directory disappeared"))?;
        queue
            .root
            .write(&self.holder_name, &holder_bytes(&holder)?)?;
        *self.holder = holder;
        Ok(())
    }

    /// Clear `FD_CLOEXEC` so a child spawned after this call inherits the
    /// slot and keeps it held until it exits. The flag is per-descriptor and
    /// process-wide, so any child spawned from any thread afterwards inherits
    /// it too; call it immediately before spawning the wrapped command.
    pub fn inheritable_fd(&self) -> io::Result<BorrowedFd<'_>> {
        let flags = fcntl_getfd(&self.slot)?;
        fcntl_setfd(&self.slot, flags.difference(FdFlags::CLOEXEC))?;
        Ok(self.slot.as_fd())
    }
}
