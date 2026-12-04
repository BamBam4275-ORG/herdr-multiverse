use std::path::PathBuf;

/// Returns the crate's manifest directory from `CARGO_MANIFEST_DIR` at test
/// runtime (which Cargo sets for every `cargo test` run), falling back to the
/// caller's compile-time `env!("CARGO_MANIFEST_DIR")` when unset or empty.
///
/// Reading `CARGO_MANIFEST_DIR` at runtime keeps test binaries reusable across
/// worktrees through a shared Cargo build-dir instead of baking a stale or
/// pruned checkout path into the binary.
pub(crate) fn resolve(compile_time_fallback: &str) -> PathBuf {
    std::env::var("CARGO_MANIFEST_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(compile_time_fallback))
}
