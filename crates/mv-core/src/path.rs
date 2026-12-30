//! One spelling for the paths this program builds and compares.
//!
//! Windows takes `/` and `\` alike, so a folder joined with `"a/b"` works there
//! but reads `C:\project\a/b`. Such a path looks wrong in a prompt or a report,
//! and is another text than the same path joined part by part.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

/// `base` with `parts`, names separated by `/`, below it, and the system's own
/// separator between them. On Unix this is [`Path::join`]. `parts` is a
/// relative text without `.`, `..` or an empty name; what comes from outside
/// the program is joined name by name instead.
pub fn join(base: &Path, parts: &str) -> PathBuf {
    debug_assert!(
        parts.split('/').all(is_one_name),
        "not plain names separated by '/': {parts:?}"
    );
    if cfg!(windows) {
        let mut path = base.to_path_buf();
        path.extend(parts.split('/'));
        path
    } else {
        base.join(parts)
    }
}

fn is_one_name(part: &str) -> bool {
    let mut components = Path::new(part).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// `text` with every `/` as `\` on Windows, and unchanged elsewhere: what two
/// texts that name paths are brought to before they are compared. A record, a
/// prompt or a config can hold either separator, or both.
pub fn one_spelling(text: &str) -> Cow<'_, str> {
    if cfg!(windows) && text.contains('/') {
        Cow::Owned(text.replace('/', r"\"))
    } else {
        Cow::Borrowed(text)
    }
}

/// The path of an existing entry with every link resolved, in the form that
/// `git` prints and takes: [`std::fs::canonicalize`], on Windows without the
/// `\\?\` in front. No path from the current folder or the config has that
/// prefix, so a comparison with one would always fail. Two paths in this form
/// are equal as [`Path`]s, whichever way the separators lean, when they name
/// the same entry.
pub fn canonical(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(|path| plain(&path))
}

/// `\\?\C:\folder` as `C:\folder` on Windows. Any other path stays as it is.
pub fn plain(path: &Path) -> PathBuf {
    if cfg!(windows) {
        if let Some(rest) = path.to_str().and_then(without_verbatim) {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// What follows `\\?\` in front of a path on a drive.
fn without_verbatim(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\?\")?;
    let bytes = rest.as_bytes();
    let on_drive =
        bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    on_drive.then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if a joined path differs in one byte from the same path joined
    /// name by name, which on Unix is also what `Path::join` gives.
    #[test]
    fn joined_parts_read_like_parts_joined_one_by_one() {
        for base in ["", "project", "/a", "/a/", "/"] {
            let base = Path::new(base);
            let joined = join(base, ".multiverse/tasks/t1");
            let one_by_one = base.join(".multiverse").join("tasks").join("t1");
            assert_eq!(joined.as_os_str(), one_by_one.as_os_str());
            if cfg!(unix) {
                let whole = base.join(".multiverse/tasks/t1");
                assert_eq!(joined.as_os_str(), whole.as_os_str());
            }
            assert_eq!(join(base, "one").as_os_str(), base.join("one").as_os_str());
        }
    }

    /// Fails if a path below a drive, or below a `\\?\` path, mixes separators.
    #[cfg(windows)]
    #[test]
    fn a_joined_path_has_one_separator_on_windows() {
        for base in [r"C:\project", r"\\?\C:\project", r"\\host\share"] {
            assert_eq!(
                join(Path::new(base), ".multiverse/worktrees/t1").to_str(),
                Some(format!(r"{base}\.multiverse\worktrees\t1").as_str())
            );
        }
    }

    /// Fails if a text that could leave the base, or replace it, passes.
    #[test]
    fn only_plain_names_are_joined() {
        for part in ["", ".", "..", "/"] {
            assert!(!is_one_name(part), "{part:?}");
        }
        for part in [".multiverse", "tasks", "a b.md"] {
            assert!(is_one_name(part), "{part:?}");
        }
        if cfg!(windows) {
            for part in ["C:", "C:a", r"\a", r"a\b"] {
                assert!(!is_one_name(part), "{part:?}");
            }
        }
    }

    /// Fails if two spellings of a path stay two texts on Windows, or if a
    /// backslash, an ordinary letter of a name on Unix, is touched there.
    #[test]
    fn the_spellings_of_a_path_become_one_text() {
        let spellings = [r"C:\p\a\b", "C:/p/a/b", r"C:\p\a/b"];
        for text in spellings {
            let expected = if cfg!(windows) { spellings[0] } else { text };
            assert_eq!(one_spelling(text), expected);
        }
    }

    /// Fails if a drive path keeps the prefix that `git` does not take, or if a
    /// network, device or other path loses it and becomes another path.
    #[test]
    fn only_a_drive_path_loses_the_verbatim_prefix() {
        assert_eq!(without_verbatim(r"\\?\C:\a\b"), Some(r"C:\a\b"));
        for other in [r"C:\a", r"\\?\UNC\host\a", r"\\?\C:", r"\\.\C:\a", "/a"] {
            assert_eq!(without_verbatim(other), None, "{other}");
        }
    }
}
