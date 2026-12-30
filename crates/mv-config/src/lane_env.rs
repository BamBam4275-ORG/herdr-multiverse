//! Validation of a project environment file, without retaining its values.
//!
//! Callers open without following links or blocking on special files. Ownership
//! and privacy are checked on that same handle before reading any content.

use std::fs::File;
use std::io::Read;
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
    #[cfg(windows)]
    let normalized = key.to_ascii_uppercase();
    #[cfg(windows)]
    let key = normalized.as_str();
    #[cfg(windows)]
    if matches!(
        key,
        "USERPROFILE"
            | "HOMEDRIVE"
            | "HOMEPATH"
            | "APPDATA"
            | "LOCALAPPDATA"
            | "PROGRAMDATA"
            | "COMSPEC"
            | "PATHEXT"
            | "SYSTEMROOT"
            | "WINDIR"
            | "TEMP"
            | "TMP"
            | "USERNAME"
            | "PSMODULEPATH"
    ) {
        return true;
    }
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
pub fn validate(
    path: &Path,
    file: File,
    #[cfg(unix)] current_uid: u32,
) -> Result<Vec<String>, ConfigError> {
    read_validated(
        path,
        file,
        #[cfg(unix)]
        current_uid,
    )
    .map(|(keys, _)| keys)
}

/// [`validate`], also returning the exact bytes that passed validation so a
/// launch can source those bytes rather than re-reading the live path, which
/// its owner could replace in between. The bytes are read once, from the
/// checked descriptor; errors still carry no file contents.
pub fn read_validated(
    path: &Path,
    file: File,
    #[cfg(unix)] current_uid: u32,
) -> Result<(Vec<String>, Vec<u8>), ConfigError> {
    let fail = |reason: &str| error(path, 1, reason);
    mv_core::secure_open::validate_private_file(
        &file,
        #[cfg(unix)]
        current_uid,
    )
    .map_err(|reason| fail(&reason.to_string()))?;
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
        // Windows resolves environment names without regard to ASCII case.
        #[cfg(windows)]
        if reserved(key) {
            return Err(error(path, number, "reserved key"));
        }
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
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const CANARY: &str = "private-canary-456";

    #[cfg(unix)]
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

    #[cfg(windows)]
    fn check(bytes: &[u8], _unix_mode: u32, wrong_uid: bool) -> Result<Vec<String>, ConfigError> {
        assert!(!wrong_uid, "Unix uid test must stay Unix-only");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lane.env");
        mv_core::atomic::create_owner_read_write_only(&path, bytes).unwrap();
        let result = validate(
            &path,
            mv_core::secure_open::open_private_regular(&path).unwrap(),
        );
        if let Err(ref error) = result {
            let message = error.to_string();
            assert!(message.contains(path.to_str().unwrap()));
            assert!(message.contains("line "));
            assert!(!message.contains(CANARY));
        }
        result
    }

    /// Fails if Windows-specific reservations or case folding leak into Unix.
    #[cfg(unix)]
    #[test]
    fn unix_reservations_stay_case_sensitive() {
        assert!(!reserved("Path"));
        assert!(!reserved("git_dir"));
        assert_eq!(
            check(b"TEMP=ok\nUSERPROFILE=ok\n", 0o600, false).unwrap(),
            ["TEMP", "USERPROFILE"]
        );
    }

    /// Fails if Windows compares names by case, or forgets a code/path selector.
    #[cfg(windows)]
    #[test]
    fn windows_reserves_mixed_case_environment_selectors() {
        for key in [
            "Path",
            "home",
            "UserProfile",
            "HomeDrive",
            "HomePath",
            "AppData",
            "LocalAppData",
            "ProgramData",
            "ComSpec",
            "PathExt",
            "SystemRoot",
            "WinDir",
            "Temp",
            "Tmp",
            "UserName",
            "PSModulePath",
            "git_dir",
            "herdr_token",
            "multiverse_token",
            "Node_Options",
            "ld_preload",
            "dyld_test",
        ] {
            let error =
                check(format!("OK=1\n{key}={CANARY}\n").as_bytes(), 0o600, false).unwrap_err();
            assert!(
                error.to_string().ends_with("line 2: reserved key"),
                "{key}: {error}"
            );
        }
        assert_eq!(
            check(b"PATH_SUFFIX=ok\nTEMPORARY=ok\n", 0o600, false).unwrap(),
            ["PATH_SUFFIX", "TEMPORARY"]
        );
    }

    /// Fails if either public entrypoint skips the open-handle privacy check,
    /// checks a replacement at `path`, or exposes file values in its error.
    #[cfg(windows)]
    #[test]
    fn windows_validation_refuses_a_public_handle_even_after_its_name_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lane.env");
        let moved = dir.path().join("moved.env");
        mv_core::atomic::create_owner_read_write_only(
            &path,
            format!("TOKEN={CANARY}\n").as_bytes(),
        )
        .unwrap();
        let held = File::open(&path).unwrap();
        crate::load::set_fixture_acl(&path, "O:@USER@D:P(A;;FA;;;@USER@)(A;;FR;;;WD)");
        std::fs::rename(&path, &moved).unwrap();
        mv_core::atomic::create_owner_read_write_only(&path, b"TOKEN=safe\n").unwrap();
        let error = validate(&path, held).unwrap_err().to_string();
        assert!(error.contains("protected access list"), "{error}");
        assert!(!error.contains(CANARY));
        let error = read_validated(&path, File::open(&moved).unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("protected access list"), "{error}");
        assert!(!error.contains(CANARY));
    }

    /// Fails if the Windows reader skips either bound or changes CRLF bytes
    /// into accepted shell input. The file grammar remains LF-only everywhere.
    #[cfg(windows)]
    #[test]
    fn windows_enforces_limits_and_refuses_crlf() {
        let entries: String = (0..65).map(|i| format!("KEY_{i}=x\n")).collect();
        assert!(check(entries.as_bytes(), 0o600, false)
            .unwrap_err()
            .to_string()
            .contains("line 65:"));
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
            format!("TOKEN={}", "a".repeat(MAX_BYTES)).as_bytes(),
            0o600,
            false,
        )
        .unwrap_err();
        assert_eq!(
            check(
                format!("TOKEN={}", "a".repeat(MAX_BYTES - 6)).as_bytes(),
                0o600,
                false
            )
            .unwrap(),
            ["TOKEN"]
        );
        check(b"TOKEN=x\r\n", 0o600, false).unwrap_err();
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

    // Unix uid and mode bits; Windows stored-list counterparts are in mv-core.
    #[cfg(unix)]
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
        #[cfg(unix)]
        fs::write(&path, &contents).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(unix)]
        let uid = fs::metadata(&path).unwrap().uid();
        #[cfg(windows)]
        mv_core::atomic::create_owner_read_write_only(&path, contents.as_bytes()).unwrap();
        let file = mv_core::secure_open::open_private_regular(&path).unwrap();
        let (keys, bytes) = read_validated(
            &path,
            file,
            #[cfg(unix)]
            uid,
        )
        .unwrap();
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
