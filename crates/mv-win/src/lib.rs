//! Safe wrappers for the few Windows calls Multiverse needs.
//!
//! This is the only crate in the workspace that may contain `unsafe`. Every
//! public function is safe to call, and every `unsafe` block names what
//! guarantees it. Policy does not belong here: callers decide what to refuse,
//! except where no use would be safe: creating something private is refused
//! where it could not be private, and starting a batch file always.
//!
//! On every system other than Windows the crate is empty.

#[cfg(windows)]
mod file;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod job;
#[cfg(any(windows, test))]
mod list;
#[cfg(windows)]
mod lock;
#[cfg(any(windows, test))]
mod open;
#[cfg(windows)]
mod private;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod rename;
#[cfg(windows)]
mod session;
#[cfg(windows)]
mod table;
#[cfg(windows)]
mod this_process;
#[cfg(windows)]
mod time;

#[cfg(windows)]
pub use file::{
    disk_kind, file_identity, file_times, link_count, open_for_access_query, open_for_query,
    reparse_tag, volume_facts, DiskKind, FileIdentity, FileTimes, VolumeFacts,
};
#[cfg(windows)]
pub use host::{fill_random, free_space};
#[cfg(windows)]
pub use job::{take_given, Job, Process};
#[cfg(windows)]
pub use open::{check_name, Directory, DirectoryUse, EntryName};
#[cfg(windows)]
pub use private::{
    access_facts, create_private_dir, create_private_file, write_access_facts, AccessFacts, Owner,
    WriteAccessFacts,
};
#[cfg(windows)]
pub use process::{environment_name_eq, environment_name_has_prefix};
#[cfg(windows)]
pub use process::{spawn_apart, spawn_with_own_streams, JobChild, Pipes};
#[cfg(windows)]
pub use rename::{create_unpublished_file, rename_folder, NameHandle};
#[cfg(windows)]
pub use session::{current_logon_session, logon_session_exists};
#[cfg(windows)]
pub use table::{end_process, CreationTime, EndOutcome, Parent, ProcessEntry, ProcessTable};
#[cfg(windows)]
pub use this_process::{own_creation_time, spawn_console_group, stay_on_ctrl_c, ConsoleGroup};
#[cfg(windows)]
pub use time::{LocalTime, TimeZone};

#[cfg(windows)]
pub use lock::{
    refuse_lock_handover_to_child, remove_entry, remove_file_posix, restrict_access_to_owner,
    try_lock_exclusive, try_lock_shared, unlock, LOCK_BYTE_OFFSET,
};
