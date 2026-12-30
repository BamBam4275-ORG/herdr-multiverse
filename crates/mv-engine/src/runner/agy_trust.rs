//! Pre-trust only this dispatch's lane, and only beneath an already trusted
//! project. Antigravity's own store is `$HOME/.gemini/antigravity-cli/settings.json`;
//! `trustedWorkspaces` is a string array (the official CLI settings reference).
//! No config-dir environment variable selects this store.
//! `auto` mode also enables its terminal sandbox. A `permissions.allow`
//! `write_file(<hub>/.multiverse/mail)` rule mounts only Home's dedicated
//! mail subdirectory writable — never `<hub>/.multiverse` itself, which also
//! holds fleet-control scripts and the HEAVY queue. Agy's path rules are
//! recursive, without Codex's complement globs: mounting `mail/` covers the
//! log, lock chmod, index sidecars, and atomic sidecar temp files inside it.
//! Never mount `<hub>/.multiverse`, the hub root, fleet state directory or
//! HOME. Existing ask/deny rules still take precedence. See the
//! [sandbox documentation](https://antigravity.google/docs/sandbox/?tab=cli)
//! and [permission rules](https://antigravity.google/docs/permissions/?tab=cli).
//!
//! On Windows only a folder or a rule that is already there is used. A missing
//! one is an error, because the form Antigravity compares there is not known.

use std::fs;
use std::io;
use std::path::{Component, Path};
use std::time::Duration;

use serde_json::Value;

use super::lane_trust::{LaneEntry, LaneRecords, Vendor};
use crate::codex_trust::{refuse_new_entry, spells_on_windows, TrustStore};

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
#[cfg(test)]
pub(super) fn ensure_trusted(
    home: &Path,
    worktree: &Path,
    project_root: &Path,
    task_id: &str,
    hub_root: Option<&Path>,
) -> Result<bool, TrustError> {
    ensure_trusted_with_warning(
        home,
        worktree,
        project_root,
        task_id,
        hub_root,
        None,
        &mut |_| {},
    )
    .map(|(changed, _)| changed)
}

/// Whether the settings changed, and the lane's entry when it is
/// Multiverse's own. `records` and that entry are as for
/// [`crate::codex_trust::ensure_codex_trusted`].
pub(super) fn ensure_trusted_with_warning(
    home: &Path,
    worktree: &Path,
    project_root: &Path,
    task_id: &str,
    hub_root: Option<&Path>,
    records: Option<&LaneRecords>,
    warn: &mut impl FnMut(&str),
) -> Result<(bool, Option<LaneEntry>), TrustError> {
    let mut components = Path::new(task_id).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Ok((false, None));
    }
    let root = fs::canonicalize(project_root)?;
    let lane = fs::canonicalize(worktree)?;
    let expected = root.join(".multiverse").join("worktrees").join(task_id);
    if lane != expected || !lane.is_dir() {
        return Ok((false, None));
    }
    let hub_mail = hub_root
        .and_then(|hub| fs::canonicalize(hub).ok())
        .map(|hub| hub.join(".multiverse").join(mv_state::log::HUB_MAIL_SUBDIR));
    // Do not serialize an unrepresentable permission target. Parentheses
    // delimit Agy rules and `*` has global wildcard semantics.
    let hub_rule = hub_mail.as_ref().and_then(|mail| {
        let path = mail.to_str()?;
        (!path.contains(['(', ')', '*', '\n', '\r'])).then(|| format!("write_file({path})"))
    });
    let settings = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    // Do not replace a linked settings file or create a store for a user who
    // has never trusted the project. Even the lock is created only if eligible.
    match fs::symlink_metadata(&settings) {
        Ok(meta) if meta.file_type().is_symlink() => return Ok((false, None)),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((false, None)),
        Err(e) => return Err(e.into()),
    }
    // JSON strings cannot identify non-UTF-8 paths without lossy collisions.
    let (Some(root), Some(lane)) = (root.to_str(), lane.to_str()) else {
        return Ok((false, None));
    };
    let mut skipped_hub_rule = false;
    let warning = "could not add Antigravity hub mail rule: malformed permissions/allow/ask/deny; preserving policy and lane trust";
    if eligible_settings(
        &settings,
        root,
        lane,
        hub_rule.as_deref(),
        &mut skipped_hub_rule,
    )?
    .is_none()
    {
        if skipped_hub_rule {
            warn(warning);
        }
        return Ok((false, known_entry(records, &settings, lane)));
    }
    // Serialize dispatches sharing this HOME, then re-read the trust decision.
    let _guard = lock_settings(&settings, mv_core::lock::LOCK_ACQUIRE_TIMEOUT)?;
    let store = TrustStore::unlinked(&settings)?;
    store.update(|text| {
        skipped_hub_rule = false;
        let doc = edit_settings(
            text.as_bytes(),
            root,
            lane,
            hub_rule.as_deref(),
            &mut skipped_hub_rule,
        )?;
        if skipped_hub_rule {
            warn(warning);
        }
        let Some((doc, lane_added)) = doc else {
            return Ok((None, (false, known_entry(records, &settings, lane))));
        };
        let entry = match records {
            Some(records) if lane_added => {
                let store = fs::canonicalize(&settings)?;
                let entry = LaneEntry {
                    vendor: Vendor::Antigravity,
                    config_dir: store.parent().unwrap_or(&store).to_path_buf(),
                    store,
                    lane: records.lane().to_path_buf(),
                    decided_at: None,
                };
                records.add(&entry)?;
                Some(entry)
            }
            _ => known_entry(records, &settings, lane),
        };
        let mut bytes = serde_json::to_vec_pretty(&doc)?;
        bytes.push(b'\n');
        Ok((Some(bytes), (true, entry)))
    })
}

/// The entry an earlier call recorded for `lane`, when the settings still
/// hold it.
fn known_entry(records: Option<&LaneRecords>, settings: &Path, lane: &str) -> Option<LaneEntry> {
    let entry = records?.known(Vendor::Antigravity, &fs::canonicalize(settings).ok()?)?;
    let doc: Value = serde_json::from_slice(&fs::read(settings).ok()?).ok()?;
    is_listed_once(&doc, lane).then_some(entry)
}

/// Whether the trusted workspaces name `lane` exactly once, as
/// [`ensure_trusted_with_warning`] leaves them. A second one is not its work.
fn is_listed_once(doc: &Value, lane: &str) -> bool {
    doc.get("trustedWorkspaces")
        .and_then(Value::as_array)
        .is_some_and(|folders| {
            folders
                .iter()
                .filter(|folder| folder.as_str() == Some(lane))
                .count()
                == 1
        })
}

/// The Antigravity counterpart of [`crate::codex_trust::remove_codex_lane`].
/// The hub mail rule is shared by every lane, so it stays.
pub(super) fn remove_lane(
    records: &LaneRecords,
    entry: &LaneEntry,
    wait: Option<Duration>,
) -> Result<bool, TrustError> {
    let settings = &entry.store;
    match fs::symlink_metadata(settings) {
        Ok(meta) if meta.is_file() => {}
        // `ensure_trusted` writes through no link.
        Ok(_) => {
            return Err(io::Error::other("trust store is no longer a regular file").into());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if wait.is_some() {
                records.remove(entry)?;
            }
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    }
    let _guard = wait.map(|wait| lock_settings(settings, wait)).transpose()?;
    // Without its record, nothing says the entry is ours.
    if records.read(Vendor::Antigravity, settings)?.is_none() {
        return Ok(false);
    }
    let store = TrustStore::unlinked(settings)?;
    let removed = store.update(|text| -> Result<_, TrustError> {
        let mut doc: Value = serde_json::from_str(text)?;
        let removed = entry
            .lane
            .to_str()
            .is_some_and(|lane| is_listed_once(&doc, lane));
        let bytes = if wait.is_some() && removed {
            if let Some(folders) = doc
                .get_mut("trustedWorkspaces")
                .and_then(Value::as_array_mut)
            {
                folders
                    .retain(|folder| folder.as_str().map(Path::new) != Some(entry.lane.as_path()));
            }
            let mut bytes = serde_json::to_vec_pretty(&doc)?;
            bytes.push(b'\n');
            Some(bytes)
        } else {
            None
        };
        Ok((bytes, removed))
    })?;
    if wait.is_some() {
        records.remove(entry)?;
    }
    Ok(removed)
}

fn lock_settings(settings: &Path, wait: Duration) -> Result<mv_core::lock::LockGuard, TrustError> {
    Ok(mv_core::lock::acquire(
        &settings.with_file_name(".settings.json.multiverse.lock"),
        "agy-trust",
        wait,
    )?)
}

/// The settings to write, and whether the lane is new in them. `None` when
/// there is nothing to write.
fn eligible_settings(
    settings: &Path,
    root: &str,
    lane: &str,
    hub_rule: Option<&str>,
    skipped_hub_rule: &mut bool,
) -> Result<Option<(Value, bool)>, TrustError> {
    let bytes = match fs::read(settings) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    edit_settings(&bytes, root, lane, hub_rule, skipped_hub_rule)
}

/// Whether a trusted workspace is `folder`: by its exact text, and on Windows
/// in any spelling.
fn names_folder(workspace: &Value, folder: &str) -> bool {
    workspace
        .as_str()
        .is_some_and(|text| text == folder || (cfg!(windows) && spells_on_windows(text, folder)))
}

/// Whether an entry of `permissions.allow` is `rule`, with the path in it
/// compared like [`names_folder`] does.
fn is_rule(entry: &Value, rule: &str) -> bool {
    fn path(rule: &str) -> Option<&str> {
        rule.strip_prefix("write_file(")?.strip_suffix(')')
    }
    entry.as_str().is_some_and(|text| {
        text == rule
            || (cfg!(windows)
                && path(text)
                    .zip(path(rule))
                    .is_some_and(|(one, other)| spells_on_windows(one, other)))
    })
}

/// Refuse to add `rule` on Windows, for the reason
/// [`refuse_new_entry`] has for a folder.
fn refuse_new_rule(rule: &str) -> io::Result<()> {
    if cfg!(windows) {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "adding the Antigravity permission {rule} is not supported on Windows yet; \
                 add it to permissions.allow in Antigravity's settings"
            ),
        ))
    } else {
        Ok(())
    }
}

fn edit_settings(
    bytes: &[u8],
    root: &str,
    lane: &str,
    hub_rule: Option<&str>,
    skipped_hub_rule: &mut bool,
) -> Result<Option<(Value, bool)>, TrustError> {
    let mut doc: Value = serde_json::from_slice(bytes)?;
    let Some(folders) = doc.get("trustedWorkspaces").and_then(Value::as_array) else {
        return Ok(None);
    };
    if folders.iter().any(|value| !value.is_string())
        || !folders.iter().any(|value| names_folder(value, root))
    {
        return Ok(None);
    }
    let lane_added = !folders.iter().any(|value| names_folder(value, lane));
    let mut changed = lane_added;
    if lane_added {
        refuse_new_entry("Antigravity", Path::new(lane))?;
        doc["trustedWorkspaces"]
            .as_array_mut()
            .expect("checked string array")
            .push(Value::String(lane.to_owned()));
    }
    if let Some(rule) = hub_rule {
        let permissions = doc
            .as_object_mut()
            .expect("trustedWorkspaces requires an object")
            .entry("permissions")
            .or_insert_with(|| serde_json::json!({}));
        let Some(permissions) = permissions.as_object_mut() else {
            *skipped_hub_rule = true;
            return Ok(changed.then_some((doc, lane_added)));
        };
        // Refuse malformed policy rather than silently replacing it.
        if ["allow", "ask", "deny"].iter().any(|key| {
            permissions.get(*key).is_some_and(|rules| {
                !rules
                    .as_array()
                    .is_some_and(|rules| rules.iter().all(Value::is_string))
            })
        }) {
            *skipped_hub_rule = true;
            return Ok(changed.then_some((doc, lane_added)));
        }
        let rules = permissions
            .entry("allow")
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .expect("checked rule array");
        if !rules.iter().any(|value| is_rule(value, rule)) {
            refuse_new_rule(rule)?;
            rules.push(Value::String(rule.to_owned()));
            changed = true;
        }
    }
    Ok(changed.then_some((doc, lane_added)))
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
            let temp = mv_core::test_support::private_tempdir();
            let home = temp.path().join("home");
            let root = temp.path().join("project");
            let lane = root.join(".multiverse").join("worktrees").join("own-task");
            fs::create_dir_all(&lane).unwrap();
            let root = fs::canonicalize(root).unwrap();
            let lane = fs::canonicalize(lane).unwrap();
            let settings = home
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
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
            ensure_trusted(&self.home, &self.lane, &self.root, "own-task", None)
        }
    }

    // Revert note: mounting hub `.multiverse` instead of `.multiverse/mail` fails the exact rule assertion.
    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn hub_mail_mount_preserves_trust_and_existing_policy() {
        let f = Fixture::new();
        let hub = f.home.join("state/home");
        fs::create_dir_all(&hub).unwrap();
        let hub = hub.canonicalize().unwrap();
        let before = json!({
            "trustedWorkspaces": [f.root, f.lane],
            "permissions": {
                "allow": ["command(git status)"],
                "ask": ["command(git push)"],
                "deny": ["write_file(.env)"]
            },
            "model": "kept"
        });
        f.seed(before.clone());
        // A previously trusted lane must still acquire the new mail mount.
        assert!(ensure_trusted(&f.home, &f.lane, &f.root, "own-task", Some(&hub)).unwrap());
        let expected_rule = format!(
            "write_file({})",
            hub.join(".multiverse").join("mail").display()
        );
        let forbidden_root_rule = format!("write_file({})", hub.join(".multiverse").display());
        let mut expected = before;
        expected["permissions"]["allow"]
            .as_array_mut()
            .unwrap()
            .push(json!(expected_rule));
        let bytes = fs::read(&f.settings).unwrap();
        let actual: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(actual, expected);
        assert!(
            !actual["permissions"]["allow"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some(forbidden_root_rule.as_str())),
            "hub .multiverse root must never be granted to Agy"
        );
        assert!(!ensure_trusted(&f.home, &f.lane, &f.root, "own-task", Some(&hub)).unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), bytes);
        // Equality above proves no mount/trust was added for HOME, state,
        // the hub root, hub `.multiverse`, tune scripts, HEAVY queue, or another lane.
    }

    /// Card `20261229-b-fce3b7`. Revert: remove every entry that names the
    /// lane, recorded or not, and the one that was there before goes too.
    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn a_removed_lane_keeps_every_other_workspace_and_setting() {
        let f = Fixture::new();
        let state = fs::canonicalize(f._temp.path()).unwrap().join("state");
        let records = LaneRecords::for_test(&state, &f.lane);
        let trust = || {
            ensure_trusted_with_warning(
                &f.home,
                &f.lane,
                &f.root,
                "own-task",
                None,
                Some(&records),
                &mut |_| {},
            )
            .unwrap()
        };
        let remove = |entry: &LaneEntry| {
            remove_lane(&records, entry, Some(Duration::from_secs(30))).unwrap()
        };
        // No settings file: nothing to trust, and none is created.
        assert_eq!(trust(), (false, None));
        assert!(!f.settings.exists());

        let before = json!({"trustedWorkspaces": [f.root, "/elsewhere"], "model": "kept"});
        f.seed(before.clone());
        let (changed, entry) = trust();
        let entry = entry.unwrap();
        assert!(changed);
        assert_eq!(trust(), (false, Some(entry.clone())), "still its own");
        assert!(remove(&entry));
        let bytes = fs::read(&f.settings).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), before);
        assert!(!remove(&entry));
        assert_eq!(fs::read(&f.settings).unwrap(), bytes);

        // Without a record the same entry is somebody else's.
        let bytes = f.seed(json!({"trustedWorkspaces": [f.root, f.lane]}));
        assert_eq!(trust(), (false, None));
        assert!(!remove(&entry));
        assert_eq!(fs::read(&f.settings).unwrap(), bytes);
    }

    // Revert note: emitting a rule for an unresolved hub breaks the no-policy assertion.
    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn unresolved_hub_adds_no_mail_policy() {
        let f = Fixture::new();
        let missing = f.home.join("missing-hub");
        for hub in [Some(missing.as_path()), None] {
            f.seed(json!({"trustedWorkspaces": [f.root]}));
            assert!(ensure_trusted(&f.home, &f.lane, &f.root, "own-task", hub).unwrap());
            let doc: Value = serde_json::from_slice(&fs::read(&f.settings).unwrap()).unwrap();
            assert_eq!(doc, json!({"trustedWorkspaces": [f.root, f.lane]}));
        }
    }

    // Revert note: emitting anything other than the single `mail/` write_file rule fails the exact settings assertion.
    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn new_lane_and_hub_mount_are_added_together() {
        let f = Fixture::new();
        let hub = f.home.join("hub");
        fs::create_dir_all(&hub).unwrap();
        let hub = hub.canonicalize().unwrap();
        f.seed(json!({"trustedWorkspaces": [f.root], "model": "kept"}));
        assert!(ensure_trusted(&f.home, &f.lane, &f.root, "own-task", Some(&hub)).unwrap());
        let doc: Value = serde_json::from_slice(&fs::read(&f.settings).unwrap()).unwrap();
        assert_eq!(
            doc,
            json!({
                "trustedWorkspaces": [f.root, f.lane],
                "model": "kept",
                "permissions": {"allow": [format!("write_file({})", hub.join(".multiverse").join("mail").display())]}
            })
        );
    }

    // Revert note: dropping policy validation mounts an untrusted project or replaces its malformed policy.
    #[test]
    fn untrusted_project_gets_no_hub_mount() {
        let f = Fixture::new();
        let hub = f.home.join("hub");
        fs::create_dir_all(&hub).unwrap();
        let bytes = f.seed(json!({"trustedWorkspaces": [], "permissions": {}}));
        assert!(!ensure_trusted(&f.home, &f.lane, &f.root, "own-task", Some(&hub)).unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), bytes);
        assert!(!f
            .settings
            .with_file_name(".settings.json.multiverse.lock")
            .exists());
    }

    // Revert note: returning None for malformed policy drops lane trust; rewriting policy or warning twice fails these assertions.
    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn malformed_policy_preserves_lane_trust_and_warns_once() {
        let f = Fixture::new();
        for policy in [
            json!(false),
            json!({"allow": false}),
            json!({"ask": [false]}),
            json!({"deny": [false]}),
        ] {
            f.seed(json!({"trustedWorkspaces": [f.root], "permissions": policy}));
            for already_trusted in [false, true] {
                let mut warnings = Vec::new();
                let (changed, _) = ensure_trusted_with_warning(
                    &f.home,
                    &f.lane,
                    &f.root,
                    "own-task",
                    Some(&f.root),
                    None,
                    &mut |message| warnings.push(message.to_owned()),
                )
                .unwrap();
                assert_eq!(changed, !already_trusted);
                let doc: Value = serde_json::from_slice(&fs::read(&f.settings).unwrap()).unwrap();
                assert_eq!(
                    doc,
                    json!({"trustedWorkspaces": [f.root, f.lane], "permissions": policy})
                );
                assert_eq!(warnings.len(), 1);
                assert!(warnings[0].contains("malformed permissions/allow/ask/deny"));
            }
        }
    }

    // Revert note: filtering out the project's own hub omits its live mail mount.
    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn same_project_hub_adds_mail_policy() {
        let f = Fixture::new();
        f.seed(json!({"trustedWorkspaces": [f.root]}));
        assert!(ensure_trusted(&f.home, &f.lane, &f.root, "own-task", Some(&f.root)).unwrap());
        let doc: Value = serde_json::from_slice(&fs::read(&f.settings).unwrap()).unwrap();
        assert_eq!(
            doc,
            json!({
                "trustedWorkspaces": [f.root, f.lane],
                "permissions": {"allow": [format!("write_file({})", f.root.join(".multiverse").join("mail").display())]}
            })
        );
    }

    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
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
            f.root
                .join(".multiverse")
                .join("worktrees")
                .join("sibling-task"),
            f.lane.join("nested"),
            f.home
                .join(".multiverse")
                .join("worktrees")
                .join("own-task"),
        ] {
            fs::create_dir_all(&path).unwrap();
            assert!(!ensure_trusted(&f.home, &path, &f.root, "own-task", None).unwrap());
            assert_eq!(fs::read(&f.settings).unwrap(), before);
        }
        for task in ["", ".", "..", "../own-task", "own-task/nested", "/own-task"] {
            assert!(!ensure_trusted(&f.home, &f.lane, &f.root, task, None).unwrap());
        }
    }

    #[test]
    fn symlinked_lane_or_worktrees_directory_cannot_escape_the_project() {
        use mv_core::test_support::link_dir;
        let f = Fixture::new();
        let before = f.seed(json!({"trustedWorkspaces": [f.root]}));
        // Not `f.lane`, whose text is in a form that no link can be made in.
        let worktrees = f
            ._temp
            .path()
            .join("project")
            .join(".multiverse")
            .join("worktrees");
        let lane = worktrees.join("own-task");
        let elsewhere = f.home.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::remove_dir(&lane).unwrap();
        link_dir(&elsewhere, &lane);
        assert!(!f.trust().unwrap());
        // Removes the link: a junction is a kind of folder.
        #[cfg(windows)]
        fs::remove_dir(&lane).unwrap();
        #[cfg(unix)]
        fs::remove_file(&lane).unwrap();
        fs::remove_dir(&worktrees).unwrap();
        fs::create_dir(elsewhere.join("own-task")).unwrap();
        link_dir(&elsewhere, &worktrees);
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
        let lane = root.join(".multiverse").join("worktrees").join("own-task");
        fs::create_dir_all(&lane).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let before = f.seed(json!({"trustedWorkspaces": [root.to_string_lossy()]}));
        assert!(!ensure_trusted(&f.home, &lane, &root, "own-task", None).unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), before);
    }

    // Unix only: a link to a file needs a right on Windows; see the folder link below.
    #[cfg(unix)]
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

    // Unix only: on Windows no workspace and no rule is added yet.
    #[cfg(unix)]
    #[test]
    fn concurrent_dispatches_preserve_each_others_lane_entries() {
        let f = Fixture::new();
        f.seed(json!({"trustedWorkspaces": [f.root]}));
        let other = f
            .root
            .join(".multiverse")
            .join("worktrees")
            .join("other-task");
        fs::create_dir_all(&other).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let run = |lane: &Path, task: &str| {
            barrier.wait();
            assert!(ensure_trusted(&f.home, lane, &f.root, task, None).unwrap());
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

    #[cfg(windows)]
    #[test]
    fn windows_uses_what_the_settings_hold_and_adds_nothing() {
        let f = Fixture::new();
        let hub = f.home.join("hub");
        fs::create_dir_all(&hub).unwrap();
        let ensure =
            |hub: Option<&Path>| ensure_trusted(&f.home, &f.lane, &f.root, "own-task", hub);
        // As a person would write it.
        let plain = |path: &Path| {
            let text = path.to_str().unwrap().to_lowercase();
            text.trim_start_matches(r"\\?\").to_owned()
        };

        let before = f.seed(json!({"trustedWorkspaces": [plain(&f.root)]}));
        let error = ensure(None).unwrap_err().to_string();
        assert!(error.contains("not supported on Windows yet"), "{error}");
        assert_eq!(fs::read(&f.settings).unwrap(), before);

        let folders = [plain(&f.root), plain(&f.lane)];
        let before = f.seed(json!({"trustedWorkspaces": folders}));
        assert!(!ensure(None).unwrap());
        let error = ensure(Some(&hub)).unwrap_err().to_string();
        assert!(error.contains("write_file("), "{error}");
        assert_eq!(fs::read(&f.settings).unwrap(), before);

        let mail = hub.join(".multiverse").join("mail");
        let before = f.seed(json!({
            "trustedWorkspaces": folders,
            "permissions": {"allow": [format!("write_file({})", plain(&mail))]}
        }));
        assert!(!ensure(Some(&hub)).unwrap());
        assert_eq!(fs::read(&f.settings).unwrap(), before);
    }

    #[test]
    fn a_folder_link_in_place_of_the_settings_is_left_alone() {
        let f = Fixture::new();
        fs::create_dir_all(f.settings.parent().unwrap()).unwrap();
        let linked = f.home.join("linked");
        fs::create_dir(&linked).unwrap();
        mv_core::test_support::link_dir(&linked, &f.settings);
        assert!(!f.trust().unwrap());
        assert_eq!(fs::read_dir(&linked).unwrap().count(), 0);
    }
}
