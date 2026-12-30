//! Safe wrappers for the few Windows calls Multiverse needs.
//!
//! This is the only crate in the workspace that may contain `unsafe`. Every
//! public function is safe to call, and every `unsafe` block names what
//! guarantees it. Policy does not belong here: callers decide what to refuse.
//! The one exception is part of a promise: creating something private is
//! refused where it could not be private.
//!
//! On every system other than Windows the crate is empty.

#[cfg(windows)]
mod file;
#[cfg(windows)]
mod private;

#[cfg(windows)]
pub use file::{
    file_identity, link_count, open_for_access_query, open_for_query, reparse_tag, volume_facts,
    FileIdentity, VolumeFacts,
};
#[cfg(windows)]
pub use private::{access_facts, create_private_dir, create_private_file, AccessFacts, Owner};
