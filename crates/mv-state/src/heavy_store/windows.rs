//! A slot on Windows: see `mv_core::proc::suite`, which owns the slot files. A
//! child cannot inherit such a slot; the suite is started through it.

use mv_core::proc::suite::{slot_state, Slot, SlotState, TakeSlot};

use super::*;

/// Held until it is dropped, or until the suite started from it has ended.
pub(super) type HeldSlot = Slot;

/// Try once to take the slot, creating its file.
pub(super) fn take_slot(
    state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<Option<HeldSlot>, StoreError> {
    let folder = heavy_dir(state_dir);
    root.check_path(&folder)?;
    let taken = Slot::try_take(&folder.join(name)).map_err(|error| named(name, error))?;
    // The path may have led somewhere else meanwhile. Then this is no slot.
    root.check_path(&folder)?;
    Ok(match taken {
        TakeSlot::Taken(slot) => Some(slot),
        TakeSlot::Held | TakeSlot::CutOff => None,
    })
}

/// Whether the slot is held now, or not given out because its last suite was cut
/// off: [`SlotState::CutOff`]. Both take it out of the pool's capacity. A missing
/// one is free.
pub(super) fn slot_is_held(
    state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<bool, StoreError> {
    let folder = heavy_dir(state_dir);
    root.check_path(&folder)?;
    match slot_state(&folder.join(name)).map_err(|error| named(name, error))? {
        SlotState::Held | SlotState::CutOff => Ok(true),
        SlotState::Free => Ok(false),
    }
}

fn named(name: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("heavy/{name}: {error}"))
}

/// Windows has no process groups, and no number would stand for the job.
pub(super) fn process_group() -> Option<u32> {
    None
}

impl SlotGuard {
    /// The slot itself, to start the wrapped command in: see
    /// [`Slot::start`]. Until then it is held as before.
    pub fn into_slot(self) -> Slot {
        self.slot
    }
}
