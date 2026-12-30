//! Which file names built from ids and project names Windows can keep apart,
//! and which spellings of a path mean the same one.
//!
//! The rules are plain text rules, so they are tested on every system. They
//! are applied on Windows only: names on Unix do not change.

use std::path::{Path, PathBuf};

/// Whether Windows takes `name` for one ordinary file in a folder, and gives
/// it back unchanged. It drops a trailing dot or space, and leads a device
/// name such as `NUL`, with any extension, to the device. Microsoft: "Naming
/// Files, Paths, and Namespaces".
pub(crate) fn is_plain_on_windows(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c.is_control() || r#"\/:<>"|?*"#.contains(c))
    {
        return false;
    }
    let base = name.split('.').next().unwrap_or_default();
    let base = base.trim_end_matches(' ').to_uppercase();
    let numbered = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
        .is_some_and(|rest| {
            let mut rest = rest.chars();
            matches!(rest.next(), Some('0'..='9' | '¹' | '²' | '³')) && rest.next().is_none()
        });
    !numbered
        && !matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        )
}

/// Whether two ids name the same file on this system. Windows does not tell
/// upper and lower case apart. Ids are ASCII, so nothing else can differ.
pub(crate) fn same_file(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// `text` as one file name: ASCII letters, digits, `-` and `_` stay, and any
/// other byte becomes `%XX`. For Windows, capital letters are encoded too, so
/// that names that differ only in case stay two files, and so is the first
/// letter of a device name. [`decode`] reads both forms.
pub(crate) fn encode(text: &str, for_windows: bool) -> String {
    let escape = |byte: u8| format!("%{byte:02X}");
    let mut name = String::new();
    for byte in text.bytes() {
        let plain = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        if plain && !(for_windows && byte.is_ascii_uppercase()) {
            name.push(char::from(byte));
        } else {
            name.push_str(&escape(byte));
        }
    }
    if for_windows && !name.is_empty() && !is_plain_on_windows(&name) {
        // Only ASCII is left, so the first byte is a whole letter.
        name.replace_range(..1, &escape(name.as_bytes()[0]));
    }
    name
}

/// The text that [`encode`] made a file name of, on either system.
pub(crate) fn decode(name: &str) -> std::io::Result<String> {
    let invalid = |error: Box<dyn std::error::Error + Send + Sync>| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, error)
    };
    let mut decoded = Vec::new();
    let mut bytes = name.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hex: String = bytes.by_ref().take(2).map(char::from).collect();
            decoded.push(u8::from_str_radix(&hex, 16).map_err(|error| invalid(error.into()))?);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).map_err(|error| invalid(error.into()))
}

/// The path of an existing entry with every link resolved, in the form that
/// `git` prints and takes: [`std::fs::canonicalize`], on Windows without the
/// `\\?\` in front. Two paths in this form are equal as [`Path`]s, whichever way
/// the separators lean, when they name the same entry.
pub(crate) fn canonical(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(|path| plain(&path))
}

/// `\\?\C:\folder` as `C:\folder` on Windows. Any other path stays as it is.
pub(crate) fn plain(path: &Path) -> PathBuf {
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

/// The rest of `path` below `root`, by text alone and whether or not either of
/// them has `\\?\` in front.
pub(crate) fn below(path: &Path, root: &Path) -> Option<PathBuf> {
    let (path, root) = (plain(path), plain(root));
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

/// `path` as a record or a message names it: below `root` with `/` on every
/// system, elsewhere in full.
pub(crate) fn recorded_path(path: &Path, root: &Path) -> String {
    let Some(relative) = below(path, root) else {
        return path.display().to_string();
    };
    let parts: Vec<_> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if a record written on Windows names a path as no other does.
    #[test]
    fn a_recorded_path_has_forward_slashes_below_its_root() {
        let root = std::env::temp_dir();
        let path = root.join(".multiverse/tasks").join("t1").join("result.md");
        assert_eq!(
            recorded_path(&path, &root),
            ".multiverse/tasks/t1/result.md"
        );
        let elsewhere = root.join("other").join("result.md");
        assert_eq!(
            recorded_path(&elsewhere, &root.join("project")),
            elsewhere.display().to_string()
        );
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

    /// Fails if a path outside the root is taken for one below it, or if on
    /// Windows one of the spellings of a root hides what is below it.
    #[test]
    fn below_finds_the_rest_of_a_path() {
        let rest = Some(PathBuf::from("b/c"));
        assert_eq!(below(Path::new("/a/b/c"), Path::new("/a")), rest);
        assert_eq!(below(Path::new("/ab/c"), Path::new("/a")), None);
        if cfg!(windows) {
            for root in [r"C:\a", "C:/a", r"\\?\C:\a"] {
                assert_eq!(below(Path::new(r"\\?\C:\a\b\c"), Path::new(root)), rest);
                assert_eq!(below(Path::new("C:/a/b/c"), Path::new(root)), rest);
            }
        }
    }

    /// Fails if a name that Windows would change, or lead to a device, passes,
    /// or if an ordinary id does not.
    #[test]
    fn names_that_windows_would_reinterpret_are_told_apart() {
        for name in [
            "20261101-fixer-abc123",
            "A.b_c-2",
            "console",
            "com",
            "com12",
        ] {
            assert!(is_plain_on_windows(name), "{name}");
        }
        for name in [
            "",
            "t1.",
            "t1 ",
            "nul",
            "NUL.md",
            "Con",
            "aux.tar.gz",
            "com1",
            "LPT9.x",
            "lpt²",
            "a:b",
            "a/b",
            "a\\b",
            "a*",
            "a\nb",
        ] {
            assert!(!is_plain_on_windows(name), "{name:?}");
        }
    }

    /// Fails if the Unix form changes, if two projects share a file on Windows,
    /// or if one system cannot read back what the other wrote.
    #[test]
    fn encoded_names_are_distinct_plain_and_reversible() {
        for (text, unix, windows) in [
            ("alpha", "alpha", "alpha"),
            ("Alpha", "Alpha", "%41lpha"),
            ("nul", "nul", "%6Eul"),
            ("com1", "com1", "%63om1"),
            ("a.b", "a%2Eb", "a%2Eb"),
            ("../c", "%2E%2E%2Fc", "%2E%2E%2Fc"),
            ("日", "%E6%97%A5", "%E6%97%A5"),
        ] {
            assert_eq!(encode(text, false), unix);
            assert_eq!(encode(text, true), windows);
            assert!(is_plain_on_windows(windows), "{windows}");
            assert_eq!(decode(unix).unwrap(), text);
            assert_eq!(decode(windows).unwrap(), text);
        }
        for damaged in ["%", "%zz", "%FF"] {
            decode(damaged).unwrap_err();
        }
    }

    /// Fails if Windows itself does not keep a name that the rules above pass.
    #[cfg(windows)]
    #[test]
    fn windows_keeps_the_encoded_names() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["nul", "Alpha", "alpha", "com1", "a.", "a b "] {
            std::fs::write(dir.path().join(encode(text, true)), text).unwrap();
        }
        let mut found: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| decode(entry.unwrap().file_name().to_str().unwrap()).unwrap())
            .collect();
        found.sort();
        assert_eq!(found, ["Alpha", "a b ", "a.", "alpha", "com1", "nul"]);
    }
}
