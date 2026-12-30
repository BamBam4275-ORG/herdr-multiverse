//! A slot on Windows: see `mv_core::proc::suite`, which owns the slot files. A
//! child cannot inherit such a slot; the suite is started through it.

use mv_core::proc::suite::{slot_state, Slot, SlotState, TakeSlot};

use super::*;

/// Held until it is dropped, or until the suite started from it has ended.
pub(super) type HeldSlot = Slot;

/// The two sides of the moment in which a slot is opened. Tests change the
/// queue's folder there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Moment {
    Before,
    After,
}

#[cfg(not(test))]
fn reached(_moment: Moment) {}

#[cfg(test)]
fn reached(moment: Moment) {
    AT_SLOT.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(moment);
        }
    });
}

#[cfg(test)]
pub(super) type AtSlot = Box<dyn FnMut(Moment)>;

#[cfg(test)]
thread_local! {
    pub(super) static AT_SLOT: std::cell::RefCell<Option<AtSlot>> =
        const { std::cell::RefCell::new(None) };
}

/// Try once to take the slot, creating its file. The slot is opened in the held
/// folder. It counts only if others find that folder under its path, before and
/// after. If not, this is an error, and a file that it created is gone again.
pub(super) fn take_slot(
    state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<Option<HeldSlot>, StoreError> {
    let folder = heavy_dir(state_dir);
    root.check_path(&folder)?;
    reached(Moment::Before);
    let taken = Slot::try_take(root.folder(), name).map_err(|error| named(name, error))?;
    reached(Moment::After);
    let slot = match taken {
        TakeSlot::Taken(slot) => slot,
        TakeSlot::Held | TakeSlot::CutOff => return Ok(None),
    };
    if let Err(replaced) = root.check_path(&folder) {
        slot.abandon().map_err(|error| {
            let text = format!("{replaced}, and the new slot file is still in it: {error}");
            named(name, io::Error::new(error.kind(), text))
        })?;
        return Err(replaced.into());
    }
    Ok(Some(slot))
}

/// Whether the slot is held now, or not given out because its last suite was cut
/// off: [`SlotState::CutOff`]. Both take it out of the pool's capacity. A missing
/// one is free.
///
/// The slot is looked at in the held folder. If others do not find that folder
/// under its path afterwards, the answer would be about slots that nobody uses,
/// so this is an error.
pub(super) fn slot_is_held(
    state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<bool, StoreError> {
    reached(Moment::Before);
    let state = slot_state(root.folder(), name).map_err(|error| named(name, error))?;
    reached(Moment::After);
    root.check_path(&heavy_dir(state_dir))?;
    Ok(match state {
        SlotState::Held | SlotState::CutOff => true,
        SlotState::Free => false,
    })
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
