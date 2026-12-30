//! Primitives shared by every Multiverse crate.
//!
//! No Herdr client, no TOML schema, no CLI parsing — those live in
//! `mv-herdr`, `mv-config`, and `mv-cli` respectively.

pub mod atomic;
pub mod crc32;
pub mod error;
pub mod exit;
#[cfg(windows)]
pub mod folder;
pub mod host;
pub mod id;
#[cfg(windows)]
pub mod in_use;
pub mod lock;
pub mod path;
pub mod private;
pub mod proc;
pub mod redact;
pub mod secure_open;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod time;
