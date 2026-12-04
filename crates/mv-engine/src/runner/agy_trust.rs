//! Pre-trust only this dispatch's lane, and only beneath an already trusted
//! project. Antigravity's own store is `$HOME/.gemini/antigravity-cli/settings.json`;
//! `trustedWorkspaces` is a string array (the official CLI settings reference).
//! No config-dir environment variable selects this store.

use std::fs;
use std::io;
use std::path::{Component, Path};

use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub(super) enum TrustError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
}

/// `prepare` has created/verified the worktree. Check its exact task identity
/// again here; neither a sibling task nor a symlink escaping the worktrees
/// directory can acquire trust through this helper. A skipped pre-write leaves
/// the usual needs-attention handling in charge of any trust dialog.
pub(super) fn ensure_trusted(
    home: &Path,
    worktree: &Path,
    project_root: &Path,
    task_id: &str,
) -> Result<bool, TrustError> {
    let mut components = Path::new(task_id).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Ok(false);
    }
    let root = fs::canonicalize(project_root)?;
    let lane = fs::canonicalize(worktree)?;
    let expected = root.join(".multiverse/worktrees").join(task_id);
    if lane != expected || !lane.is_dir() {
        return Ok(false);
    }
    let settings = home.join(".gemini/antigravity-cli/settings.json");
    // Do not replace a linked settings file or create a store for a user who
    // has never trusted the project. Even the lock is created only if eligible.
    match fs::symlink_metadata(&settings) {
        Ok(meta) if meta.file_type().is_symlink() => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    // JSON strings cannot identify non-UTF-8 paths without lossy collisions.
    let (Some(root), Some(lane)) = (root.to_str(), lane.to_str()) else {
        return Ok(false);
    };
    if eligible_settings(&settings, root, lane)?.is_none() {
        return Ok(false);
    }
    // Serialize dispatches sharing this HOME, then re-read the trust decision.
    let _guard = mv_core::lock::acquire_default(
        &settings.with_file_name(".settings.json.multiverse.lock"),
        "agy-trust",
    )?;
    let Some(mut doc) = eligible_settings(&settings, root, lane)? else {
        return Ok(false);
    };
    let folders = doc["trustedWorkspaces"]
        .as_array_mut()
        .expect("eligible_settings checked the string array");
    folders.push(Value::String(lane.to_owned()));
    let mut bytes = serde_json::to_vec_pretty(&doc)?;
    bytes.push(b'\n');
    mv_core::atomic::write_atomic(&settings, &bytes)?;
    Ok(true)
}

fn eligible_settings(settings: &Path, root: &str, lane: &str) -> Result<Option<Value>, TrustError> {
    let bytes = match fs::read(settings) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let doc: Value = serde_json::from_slice(&bytes)?;
    let Some(folders) = doc.get("trustedWorkspaces").and_then(Value::as_array) else {
        return Ok(None);
    };
    if folders.iter().any(|value| !value.is_string())
        || !folders.iter().any(|value| value.as_str() == Some(root))
        || folders.iter().any(|value| value.as_str() == Some(lane))
    {
        return Ok(None);
    }
    Ok(Some(doc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        _temp: tempfile::TempDir,
        home: std::path::PathBuf,
        root: std::path::PathBuf,
        lane: std::path::PathBuf,
        settings: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().join("home");
            let root = temp.path().join("project");
            let lane = root.join(".multiverse/worktrees/own-task");
            fs::create_dir_all(&lane).unwrap();
            let root = fs::canonicalize(root).unwrap();
            let lane = fs::canonicalize(lane).unwrap();
            let settings = home.join(".gemini/antigravity-cli/settings.json");
            Self {
                _temp: temp,
                home,
                root,
                lane,
                settings,
            }
        }

        fn seed(&self, value: Value) -> Vec<u8> {
            fs::create_dir_all(self.settings.parent().unwrap()).unwrap();
            let bytes = serde_json::to_vec(&value).unwrap();
            fs::write(&self.settings, &bytes).unwrap();
            bytes
        }

        fn trust(&self) -> Result<bool, TrustError> {
            ensure_trusted(&self.home, &self.lane, &self.root, "own-task")
        }
    }

    #[test]
    fn trusted_project_adds_only_its_lane_and_preserves_all_settings() {
        let f = Fixture::new();
        let before = json!({
            "trustedWorkspaces": [f.root, "/another/trusted/project"],
            "model": "kept", "permissions": {"deny": ["write_file(.env)"]},
            "unknownFutureSetting": {"enabled": false}
        });
        f.seed(before.clone());
        assert!(f.trust().unwrap());
        let after: Value = serde_json::from_slice(&fs::read(&f.settings).unwrap()).unwrap();
        let mut expected = before;
        expected["trustedWorkspaces"]
            .as_array_mut()
            .unwrap()
            .push(json!(f.lane));
        assert_eq!(after, expected);
        let first = fs::read(&f.settings).unwrap();
        assert!(!f.trust().unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), first);
        // The store uses the repository's atomic writer: private mode, no
        // leftover staging files beside the settings and dispatch lock.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&f.settings).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_dir(f.settings.parent().unwrap()).unwrap().count(),
            2
        );
    }

    #[test]
    fn untrusted_project_does_not_write_even_a_lock() {
        let f = Fixture::new();
        for value in [
            json!({"trustedWorkspaces": []}),
            json!({"model": "kept"}),
            json!({"trustedWorkspaces": [f.root.parent().unwrap()]}),
            json!({"trustedWorkspaces": ["/another/project"]}),
        ] {
            let before = f.seed(value);
            assert!(!f.trust().unwrap());
            assert_eq!(fs::read(&f.settings).unwrap(), before);
            assert_eq!(
                fs::read_dir(f.settings.parent().unwrap()).unwrap().count(),
                1
            );
        }
    }

    #[test]
    fn missing_settings_never_create_an_antigravity_home() {
        let f = Fixture::new();
        assert!(!f.trust().unwrap());
        assert!(!f.home.exists());
    }

    #[test]
    fn parent_sibling_other_project_and_nested_paths_are_refused() {
        let f = Fixture::new();
        let before = f.seed(json!({"trustedWorkspaces": [f.root]}));
        for path in [
            f.root.clone(),
            f.root.join("outside"),
            f.root.join(".multiverse/worktrees/sibling-task"),
            f.lane.join("nested"),
            f.home.join(".multiverse/worktrees/own-task"),
        ] {
            fs::create_dir_all(&path).unwrap();
            assert!(!ensure_trusted(&f.home, &path, &f.root, "own-task").unwrap());
            assert_eq!(fs::read(&f.settings).unwrap(), before);
        }
        for task in ["", ".", "..", "../own-task", "own-task/nested", "/own-task"] {
            assert!(!ensure_trusted(&f.home, &f.lane, &f.root, task).unwrap());
        }
    }

    #[test]
    fn symlinked_lane_or_worktrees_directory_cannot_escape_the_project() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let before = f.seed(json!({"trustedWorkspaces": [f.root]}));
        let elsewhere = f.home.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::remove_dir(&f.lane).unwrap();
        symlink(&elsewhere, &f.lane).unwrap();
        assert!(!f.trust().unwrap());
        fs::remove_file(&f.lane).unwrap();
        fs::remove_dir(f.lane.parent().unwrap()).unwrap();
        fs::create_dir(elsewhere.join("own-task")).unwrap();
        symlink(&elsewhere, f.lane.parent().unwrap()).unwrap();
        assert!(!f.trust().unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), before);
    }

    #[test]
    fn malformed_settings_and_non_string_entries_are_never_rewritten() {
        let f = Fixture::new();
        for value in [
            json!({"trustedWorkspaces": [f.root, false]}),
            json!({"trustedWorkspaces": true}),
            json!([]),
        ] {
            let before = f.seed(value);
            assert!(!f.trust().unwrap());
            assert_eq!(fs::read(&f.settings).unwrap(), before);
        }
        fs::write(&f.settings, b"{broken json").unwrap();
        assert!(f.trust().is_err());
        assert_eq!(fs::read(&f.settings).unwrap(), b"{broken json");
    }

    // Linux permits arbitrary filename bytes; macOS rejects this fixture.
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_paths_cannot_borrow_trust_from_a_lossy_string() {
        use std::os::unix::ffi::OsStringExt;
        let f = Fixture::new();
        let root = f
            .home
            .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
        let lane = root.join(".multiverse/worktrees/own-task");
        fs::create_dir_all(&lane).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let before = f.seed(json!({"trustedWorkspaces": [root.to_string_lossy()]}));
        assert!(!ensure_trusted(&f.home, &lane, &root, "own-task").unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), before);
    }

    #[test]
    fn linked_settings_are_left_untouched() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let before = f.seed(json!({"trustedWorkspaces": [f.root]}));
        let linked = f.home.join("linked-settings.json");
        fs::rename(&f.settings, &linked).unwrap();
        symlink(&linked, &f.settings).unwrap();
        assert!(!f.trust().unwrap());
        assert!(fs::symlink_metadata(&f.settings)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&linked).unwrap(), before);
    }

    #[test]
    fn concurrent_dispatches_preserve_each_others_lane_entries() {
        let f = Fixture::new();
        f.seed(json!({"trustedWorkspaces": [f.root]}));
        let other = f.root.join(".multiverse/worktrees/other-task");
        fs::create_dir_all(&other).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let run = |lane: &Path, task: &str| {
            barrier.wait();
            assert!(ensure_trusted(&f.home, lane, &f.root, task).unwrap());
        };
        std::thread::scope(|scope| {
            scope.spawn(|| run(&f.lane, "own-task"));
            scope.spawn(|| run(&other, "other-task"));
        });
        let after: Value = serde_json::from_slice(&fs::read(&f.settings).unwrap()).unwrap();
        let folders = after["trustedWorkspaces"].as_array().unwrap();
        assert_eq!(folders.len(), 3);
        for path in [&f.root, &f.lane, &other] {
            assert!(folders.contains(&json!(path)));
        }
    }
}
