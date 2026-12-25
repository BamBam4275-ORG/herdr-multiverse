//! Validation of a project environment file, without retaining its values.
//!
//! The CLI opens with `O_NOFOLLOW | O_NONBLOCK` and supplies the current uid;
//! metadata is checked on that same descriptor before reading any content.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::error::ConfigError;

const MAX_BYTES: usize = 64 * 1024;
const MAX_ENTRIES: usize = 64;

/// A diagnostic that names only the file, line number and static reason.
/// Metadata and open failures use line 1 because no content was read.
pub fn error(path: &Path, line: usize, reason: &str) -> ConfigError {
    ConfigError::new(format!(
        "lane_env_file {}: line {line}: {reason}",
        path.display()
    ))
}

fn allowed_value_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_./:@%+,=-".contains(&byte)
}

fn reserved(key: &str) -> bool {
    matches!(
        key,
        "PATH"
            | "HOME"
            | "SHELL"
            | "USER"
            | "CODEX_HOME"
            | "CLAUDE_CONFIG_DIR"
            | "GROK_HOME"
            | "ANTIGRAVITY_HOME"
            // Each names code that a shell, Node or Python loads at startup.
            | "BASH_ENV"
            | "ENV"
            | "ZDOTDIR"
            | "NODE_OPTIONS"
            | "PYTHONPATH"
    ) || ["MULTIVERSE_", "HERDR_", "DYLD_", "LD_", "GIT_"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

/// Validate an already securely opened descriptor and return key names only.
/// The caller must open without following a final symlink and without blocking
/// on special files. No file contents are included in any error or return value.
pub fn validate(path: &Path, file: File, current_uid: u32) -> Result<Vec<String>, ConfigError> {
    read_validated(path, file, current_uid).map(|(keys, _)| keys)
}

/// [`validate`], also returning the exact bytes that passed validation so a
/// launch can source those bytes rather than re-reading the live path, which
/// its owner could replace in between. The bytes are read once, from the
/// checked descriptor; errors still carry no file contents.
pub fn read_validated(
    path: &Path,
    file: File,
    current_uid: u32,
) -> Result<(Vec<String>, Vec<u8>), ConfigError> {
    let fail = |reason| error(path, 1, reason);
    let metadata = file.metadata().map_err(|_| fail("cannot read metadata"))?;
    if !metadata.is_file() {
        return Err(fail("must be a regular file"));
    }
    if metadata.uid() != current_uid {
        return Err(fail("must be owned by the current uid"));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(fail("must have no group or world permissions"));
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| fail("cannot read file"))?;
    if bytes.len() > MAX_BYTES {
        let line = 1 + bytes[..MAX_BYTES].iter().filter(|&&b| b == b'\n').count();
        return Err(error(path, line, "exceeds 64 KiB"));
    }
    let text = std::str::from_utf8(&bytes).map_err(|invalid| {
        let line = 1 + bytes[..invalid.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        error(path, line, "must be UTF-8")
    })?;
    let mut keys = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        let number = index + 1;
        if line.bytes().all(|b| b == b' ' || b == b'\t') || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| error(path, number, "expected KEY=VALUE"))?;
        if !key.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            || !key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(error(path, number, "key must match ^[A-Z_][A-Z0-9_]*$"));
        }
        if reserved(key) {
            return Err(error(path, number, "reserved key"));
        }
        if !value.bytes().all(allowed_value_byte) {
            return Err(error(
                path,
                number,
                "value contains a byte outside [A-Za-z0-9_./:@%+,=-]",
            ));
        }
        if keys.len() == MAX_ENTRIES {
            return Err(error(path, number, "exceeds 64 entries"));
        }
        keys.push(key.to_owned());
    }
    keys.sort();
    keys.dedup();
    Ok((keys, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const CANARY: &str = "private-canary-456";

    fn check(bytes: &[u8], mode: u32, wrong_uid: bool) -> Result<Vec<String>, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lane.env");
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let uid = fs::metadata(&path).unwrap().uid();
        let result = validate(
            &path,
            File::open(&path).unwrap(),
            if wrong_uid { uid.wrapping_add(1) } else { uid },
        );
        if let Err(ref e) = result {
            let text = e.to_string();
            assert!(text.contains(path.to_str().unwrap()));
            assert!(text.contains("line "));
            assert!(!text.contains(CANARY));
        }
        result
    }

    #[test]
    fn rejects_each_printable_ascii_byte_outside_the_allowlist() {
        for byte in 32..=126 {
            if !b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_./:@%+,=-"
                .contains(&byte)
            {
                let line = format!("# comment\nTOKEN={CANARY}{}\n", char::from(byte));
                let error = check(line.as_bytes(), 0o600, false).unwrap_err();
                assert!(error.to_string().contains("line 2:"), "byte {byte}");
            }
        }
    }

    #[test]
    fn rejects_control_non_ascii_malformed_keys_and_missing_assignment() {
        for line in [
            format!("TOKEN={CANARY}\0"),
            format!("TOKEN={CANARY}\r"),
            format!("TOKEN={CANARY}\t"),
            format!("TOKEN={CANARY}é"),
            format!("token={CANARY}"),
            format!("0KEY={CANARY}"),
            format!("BAD-KEY={CANARY}"),
            format!("={CANARY}"),
            format!("export TOKEN={CANARY}"),
            format!("TOKEN={CANARY}\n{CANARY}"),
        ] {
            check(line.as_bytes(), 0o600, false).unwrap_err();
        }
        check(b"TOKEN=\xff", 0o600, false).unwrap_err();
        // Rust's Unicode trim accepts these as blank; a POSIX shell can
        // interpret them as commands, so only spaces and tabs are blank.
        for line in ["\r", "\x0b", "\x0c", "\u{2003}"] {
            check(line.as_bytes(), 0o600, false).unwrap_err();
        }
    }

    #[test]
    fn rejects_every_reserved_key_and_prefix() {
        for key in [
            "PATH",
            "HOME",
            "SHELL",
            "USER",
            "CODEX_HOME",
            "CLAUDE_CONFIG_DIR",
            "GROK_HOME",
            "ANTIGRAVITY_HOME",
            "MULTIVERSE_TOKEN",
            "HERDR_TOKEN",
            "DYLD_TEST",
            "LD_TEST",
        ] {
            check(format!("{key}={CANARY}\n").as_bytes(), 0o600, false).unwrap_err();
        }
    }

    /// Finding A22: these make a shell, Node, Python or git run or load
    /// something else, so a lane env file must not set them.
    #[test]
    fn rejects_startup_loader_and_git_keys_but_not_similar_names() {
        for key in [
            "BASH_ENV",
            "ENV",
            "ZDOTDIR",
            "NODE_OPTIONS",
            "PYTHONPATH",
            "GIT_DIR",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_COUNT",
        ] {
            let error = check(format!("OK=1\n{key}={CANARY}\n").as_bytes(), 0o600, false)
                .unwrap_err()
                .to_string();
            assert!(error.ends_with("line 2: reserved key"), "{key}: {error}");
        }
        for key in ["ENVIRONMENT", "NODE_ENV", "PYTHONUTF8", "GITHUB_ORG", "GIT"] {
            assert_eq!(
                check(format!("{key}={CANARY}\n").as_bytes(), 0o600, false).unwrap(),
                [key]
            );
        }
    }

    #[test]
    fn rejects_permissions_owner_and_limits() {
        for mode in [0o644, 0o640, 0o620, 0o604, 0o602, 0o610, 0o601] {
            check(format!("TOKEN={CANARY}\n").as_bytes(), mode, false).unwrap_err();
        }
        // Supplying a different current uid tests descriptor ownership without
        // requiring privileged chown in an ordinary developer's test run.
        check(format!("TOKEN={CANARY}\n").as_bytes(), 0o600, true).unwrap_err();
        let entries: String = (0..65).map(|i| format!("KEY_{i}={CANARY}\n")).collect();
        assert!(check(entries.as_bytes(), 0o600, false)
            .unwrap_err()
            .to_string()
            .contains("line 65:"));
        check(
            format!("TOKEN={CANARY}{}", "a".repeat(MAX_BYTES)).as_bytes(),
            0o600,
            false,
        )
        .unwrap_err();
        assert_eq!(
            check(
                &entries.as_bytes()[..entries.rfind("KEY_64=").unwrap()],
                0o600,
                false
            )
            .unwrap()
            .len(),
            64
        );
        check(
            format!("TOKEN={}", "a".repeat(MAX_BYTES - 6)).as_bytes(),
            0o400,
            false,
        )
        .unwrap();
    }

    #[test]
    fn read_validated_returns_exactly_the_checked_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lane.env");
        let contents = format!("# note\nTOKEN={CANARY}\n\n");
        fs::write(&path, &contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let uid = fs::metadata(&path).unwrap().uid();
        let (keys, bytes) = read_validated(&path, File::open(&path).unwrap(), uid).unwrap();
        assert_eq!(keys, ["TOKEN"]);
        assert_eq!(bytes, contents.as_bytes());
    }

    #[test]
    fn returns_only_key_names_and_ignores_comments_and_blank_lines() {
        assert_eq!(
            check(
                format!("# $ ignored\n\nTOKEN={CANARY}\n_EMPTY=\n").as_bytes(),
                0o600,
                false
            )
            .unwrap(),
            ["TOKEN", "_EMPTY"]
        );
    }
}
