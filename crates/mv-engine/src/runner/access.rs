//! What a launch may read and write before its agent runs: each vendor's folder
//! trust, the Codex permission profile, and the hub's mail directory.

use std::path::{Path, PathBuf};

use super::lane_trust::{self, LaneEntry, LaneRecords};
use super::screens::is_antigravity_kind;
use super::{agy_trust, DispatchStore, PreparedLaunch, RunnerError};
use crate::{codex_trust, codex_worktree_permissions, grok_trust};

/// Python's `_start_agent` (`runner.py:3526-3534`): persists Codex's own
/// directory-trust decision for this launch's worktree and project root
/// before the process is started, so the launch never parks on Codex's
/// interactive trust prompt. A no-op for any other `kind`. `launch.
/// environment` always carries `(account.config_dir_var, account.
/// config_dir value)` as its first pair (`RealDispatchStore::prepare`),
/// which for `kind == "codex"` is always `CODEX_HOME` — `mv_config::load`
/// refuses a codex account whose `config_dir_var` is anything else.
fn ensure_codex_trust(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    if launch.kind != "codex" {
        return Ok(());
    }
    let config_dir = launch
        .environment
        .iter()
        .find(|(key, _)| key == "CODEX_HOME")
        .map(|(_, value)| PathBuf::from(value))
        .ok_or_else(|| {
            RunnerError::Refused(format!(
                "codex launch for {:?} has no CODEX_HOME in its environment",
                launch.cwd
            ))
        })?;
    let refused = |error: String| {
        RunnerError::Refused(format!(
            "could not ensure Codex trust for {}: {error}",
            launch.cwd.display()
        ))
    };
    let records = LaneRecords::for_launch(launch).map_err(|e| refused(e.to_string()))?;
    codex_trust::ensure_codex_trusted(
        &config_dir,
        &launch.cwd,
        &launch.project_root,
        records.as_ref(),
    )
    .map(|_| ())
    .map_err(|e| refused(e.to_string()))
}

/// The Grok counterpart of [`ensure_codex_trust`] (card
/// `20261122-b-1961a6`): pre-writes Grok's folder-trust decision for this
/// launch's worktree and project root into the seat's own
/// `GROK_HOME/trusted_folders.toml` ([`grok_trust::ensure_grok_trusted`]),
/// so a first dispatch into a repo never parks on Grok's "Do you trust the
/// contents of this directory?" dialog. A no-op for any other `kind`, and
/// for a grok launch with no `GROK_HOME` in its environment —
/// `RealDispatchStore::prepare` always puts it there, and falling back to
/// Grok's own default home would mean writing a real `~/.grok` nobody
/// named; the dialog itself is still caught as needs-attention
/// ([`is_trust_dialog`](super::screens::is_trust_dialog)) if it ever appears.
fn ensure_grok_trust(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    if launch.kind != "grok" {
        return Ok(());
    }
    let Some(grok_home) = launch
        .environment
        .iter()
        .find(|(key, _)| key == "GROK_HOME")
        .map(|(_, value)| PathBuf::from(value))
    else {
        return Ok(());
    };
    let refused = |error: String| {
        RunnerError::Refused(format!(
            "could not ensure Grok folder trust for {}: {error}",
            launch.cwd.display()
        ))
    };
    let records = LaneRecords::for_launch(launch).map_err(|e| refused(e.to_string()))?;
    grok_trust::ensure_grok_trusted(
        &grok_home,
        &launch.cwd,
        &launch.project_root,
        records.as_ref(),
    )
    .map(|_| ())
    .map_err(|e| refused(e.to_string()))
}

/// The HOME whose settings an Antigravity launch reads, when this module may
/// pre-trust there. Antigravity shares HOME rather than the account's dummy
/// config-dir variable. Custom commands can select a different HOME/settings
/// file; leave those to the normal trust-dialog path.
fn agy_trust_home(launch: &PreparedLaunch) -> Option<PathBuf> {
    if !is_antigravity_kind(&launch.kind) || launch.command.is_some() {
        return None;
    }
    launch
        .environment
        .iter()
        .rev()
        .find(|(key, _)| key == "HOME")
        .map(|(_, value)| PathBuf::from(value))
        .or_else(mv_config::load::resolve_home_dir)
        .filter(|home| home.is_absolute())
}

/// Pre-write failures must never answer a dialog or stop the existing
/// needs-attention behavior.
fn ensure_agy_trust(store: &mut impl DispatchStore, launch: &PreparedLaunch) {
    let Some(home) = agy_trust_home(launch) else {
        return;
    };
    let hub_root = resolve_dispatch_hub_root(store);
    let hub_root = prepare_dispatch_hub_mail(store, hub_root);
    let trusted = LaneRecords::for_launch(launch)
        .map_err(|error| error.to_string())
        .and_then(|records| {
            agy_trust::ensure_trusted_with_warning(
                &home,
                &launch.cwd,
                &launch.project_root,
                &launch.task_id,
                hub_root.as_deref(),
                records.as_ref(),
                &mut |warning| store.warn(warning),
            )
            .map_err(|error| error.to_string())
        });
    if let Err(error) = trusted {
        store.warn(&format!(
            "could not pre-trust Antigravity lane {}: {error}; leaving any trust dialog for a human",
            launch.cwd.display()
        ));
    }
}

/// The trust entry a tentative lane has before its dispatch is admitted.
/// It covers the lane's own path only: the project root's entry is shared
/// with every other dispatch there, so none of them could take it back.
/// `trust_launch_directories` writes that one after admission.
///
/// The entry is recorded in fleet state before the vendor's store has it. A
/// dispatch killed before [`Self::withdraw`] therefore leaves an entry that
/// the next dispatch or drain to prepare the lane owns again, and that
/// [`prune_lane_trust`](super::prune_lane_trust) removes once the lane is gone.
pub struct TentativeTrust {
    records: LaneRecords,
    entry: LaneEntry,
}

impl TentativeTrust {
    /// Pre-trust `launch`'s lane, or `None` when the store then holds no
    /// entry of Multiverse's own for it: there is none to write, or one was
    /// already there that Multiverse has no record of adding, which is not
    /// this attempt's to withdraw. A failure is left for
    /// [`trust_launch_directories`], which meets it again once the dispatch
    /// is admitted and reports it.
    pub(super) fn write(launch: &PreparedLaunch) -> Option<Self> {
        let records = LaneRecords::for_launch(launch).ok()??;
        let lane = records.lane();
        let environment = |name: &str| {
            launch
                .environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| PathBuf::from(value))
        };
        let entry = match launch.kind.as_str() {
            "codex" => {
                let home = environment("CODEX_HOME")?;
                codex_trust::ensure_codex_trusted(&home, lane, lane, Some(&records)).ok()?
            }
            "grok" => {
                let home = environment("GROK_HOME")?;
                grok_trust::ensure_grok_trusted(&home, lane, lane, Some(&records)).ok()?
            }
            _ => {
                let (_, entry) = agy_trust::ensure_trusted_with_warning(
                    &agy_trust_home(launch)?,
                    lane,
                    &launch.project_root,
                    &launch.task_id,
                    None,
                    Some(&records),
                    &mut |_| {},
                )
                .ok()?;
                entry
            }
        }?;
        Some(Self { records, entry })
    }

    /// Take the entry back, and then its record. Only for a lane proven to
    /// be still the one this was written for, with the project lock held
    /// since that was proven.
    pub fn withdraw(self, store: &mut impl DispatchStore) {
        let wait = Some(mv_core::lock::LOCK_ACQUIRE_TIMEOUT);
        if let Err(error) = lane_trust::remove(&self.records, &self.entry, wait) {
            store.warn(&format!(
                "could not withdraw the trust entry of {}: {error}; the next `worktrees --prune --yes` tries again",
                self.records.lane().display()
            ));
        }
    }
}

/// Persist trust for an admitted launch's lane and project root in its
/// seat's own store, whatever its kind. On Windows a launch with a permission
/// rule that may protect nothing there is refused first.
pub(super) fn trust_launch_directories(
    store: &mut impl DispatchStore,
    launch: &PreparedLaunch,
) -> Result<(), RunnerError> {
    crate::trust::check_path_rules(&launch.kind, &launch.native_args)
        .map_err(RunnerError::Refused)?;
    ensure_codex_trust(launch)?;
    ensure_grok_trust(launch)?;
    ensure_agy_trust(store, launch);
    Ok(())
}

/// Port of Python's `_launch_commands` applying `herdr.
/// codex_worktree_permissions` to `agent_args` (`runner.py:3474-3478`): a
/// no-op for any other `kind`. The filesystem table is `None` only for a
/// plan-time call (`codex_worktree_permissions`'s own doc comment) or when
/// canonicalize fails — by this point in [`dispatch`](super::dispatch), `launch.cwd` is the
/// lane (or, for a reader, the project root) `store.prepare()` already
/// resolved, so the override is computed here rather than at `prepare`
/// time, when the worktree the override describes may not exist yet.
/// `launch.task_id` is passed so a reader dispatch can write
/// `.multiverse/tasks/<task-id>` without a whole-root `write`. The
/// writable gitdir and branch ref come from the target worktree (`git
/// rev-parse --git-dir` / `git symbolic-ref HEAD`), not from that id, so
/// a `dispatch --into` round can still commit (card `20261204-b-50ab0a`).
/// Appended after whatever `prepare` already put in `native_args`, the
/// same order Python's `[*agent_args, "-c", permissions]` uses.
///
/// Card `20261122-b-4971ad` plus card `20261122-b-a8b112`: `native_args`
/// always selects `-c default_permissions="fleet"`. Codex refuses an
/// undefined profile, so this function always defines `fleet` via
/// [`codex_worktree_permissions::CODEX_FLEET_PROFILE_EXTENDS`] even when
/// the filesystem table cannot be built. The select and the profile
/// therefore cannot diverge. A table that cannot be expressed (card
/// `20261124-b-2498b4`) refuses the launch instead of running without it.
/// `MULTIVERSE_STATE_DIR` on the launch environment is passed through as
/// `fleet_state` so every role can write `<state>/heavy`.
pub(super) fn apply_codex_worktree_permissions(
    store: &mut impl DispatchStore,
    launch: &mut PreparedLaunch,
) -> Result<(), RunnerError> {
    if launch.kind != "codex" {
        return Ok(());
    }
    launch.native_args.push("-c".to_string());
    launch
        .native_args
        .push(codex_worktree_permissions::CODEX_FLEET_PROFILE_EXTENDS.to_string());
    let hub_root = resolve_dispatch_hub_root(store);
    let hub_root = prepare_dispatch_hub_mail(store, hub_root);
    let fleet_state = launch
        .environment
        .iter()
        .find(|(key, _)| key == "MULTIVERSE_STATE_DIR")
        .map(|(_, value)| PathBuf::from(value));
    if let Some(permissions) = codex_worktree_permissions::codex_worktree_permissions(
        &launch.cwd,
        &launch.project_root,
        &launch.task_id,
        hub_root.as_deref(),
        fleet_state.as_deref(),
    )
    .map_err(|e| RunnerError::Refused(e.to_string()))?
    {
        launch.native_args.push("-c".to_string());
        launch.native_args.push(permissions);
    }
    Ok(())
}

/// Resolve mail access from the same loaded config that selected the project.
/// `mv-config` already supplies the pathless hub's default root.
///
/// # Errors
///
/// Returns an error if the configured hub is unresolved or cannot be canonicalized.
pub fn configured_hub_root(config: &mv_config::load::Config) -> Result<Option<PathBuf>, String> {
    let Some(project) = config.projects.get(mv_state::activity::HUB_PROJECT_NAME) else {
        return Ok(None);
    };
    let root = project
        .path
        .value()
        .ok_or_else(|| "hub project has no usable configured root".to_string())?;
    Path::new(root)
        .canonicalize()
        .map(Some)
        .map_err(|error| error.to_string())
}

/// An absent hub needs no grant or warning. Resolution failures use the same
/// dispatch warning channel as other launch preparation failures.
pub(super) fn resolve_dispatch_hub_root(store: &mut impl DispatchStore) -> Option<PathBuf> {
    match store.hub_root() {
        Ok(root) => root,
        Err(error) => {
            store.warn(&format!(
                "could not resolve hub mail root: {error}; granting no extra hub access"
            ));
            None
        }
    }
}

/// Prepare the hub's live mail directory before granting sandbox access,
/// including when the lane belongs to the hub project itself.
pub(super) fn prepare_dispatch_hub_mail(
    store: &mut impl DispatchStore,
    hub_root: Option<PathBuf>,
) -> Option<PathBuf> {
    let hub = hub_root?;
    let mail = hub.join(".multiverse").join(mv_state::log::HUB_MAIL_SUBDIR);
    let (reason, tail) = match mv_state::log::prepare_hub_mail_dir(&hub) {
        Ok(dir) if dir == mail => return Some(hub),
        Ok(dir) => (
            format!("the live log remains in {}", dir.display()),
            format!(
                "fix permissions on {} or {}",
                hub.join(".multiverse")
                    .join(mv_state::log::ROUTING_LOG_LOCK_FILENAME)
                    .display(),
                mail.display()
            ),
        ),
        Err(error) if mv_state::log::is_forked_hub_log_error(&error) => (
            error.to_string(),
            "stop old binaries and reconcile both logs".to_string(),
        ),
        Err(error) => (
            error.to_string(),
            "the lane will not be able to mail home until a non-sandboxed caller migrates the hub"
                .to_string(),
        ),
    };
    store.warn(&format!(
        "could not prepare hub mail directory {}: {reason}; granting no extra hub access; {tail}",
        mail.display()
    ));
    None
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// Revert: launch anyway and the agent waits for an answer nobody gives,
    /// or runs without the denies it was promised.
    #[test]
    fn a_launch_whose_trust_or_rules_cannot_be_written_is_refused() {
        let root = mv_core::test_support::private_tempdir();
        let home = root.path().join("seat");
        let launch = |kind: &str, variable: &str| PreparedLaunch {
            project_root: root.path().to_path_buf(),
            project: "sandbox".into(),
            cwd: root.path().to_path_buf(),
            task_id: "20261230-builder-4ded0d".into(),
            agent_name: "example-builder".into(),
            role: "builder".into(),
            kind: kind.into(),
            model: "test-model".into(),
            seat: "test-seat".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: vec![(variable.into(), home.to_string_lossy().into())],
            clear_auth: Vec::new(),
            command: None,
        };
        for result in [
            ensure_codex_trust(&launch("codex", "CODEX_HOME")),
            ensure_grok_trust(&launch("grok", "GROK_HOME")),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(error, RunnerError::Refused(_)), "{error}");
            let error = error.to_string();
            assert!(error.contains("not supported on Windows yet"), "{error}");
        }
    }
}

// Unix only: the fixtures start their fake Herdr through a shell script.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::failed_start::failed_to_start_reason;
    use crate::runner::orchestration::dispatch;
    use crate::runner::screens::is_trust_dialog;
    use crate::runner::test_support::{
        agy_fixture, fixture, grok_fixture, seed_agy_settings, timing, Sandbox, Store, AGY_TRUST,
    };
    use mv_herdr::argv;
    use serde_json::{json, Value};
    use std::fs::{self, OpenOptions};

    /// Card `20261102-b-07fc14`: a writer lane's own gitdir is outside
    /// Codex's automatic workspace allow-list, so `codex_worktree_
    /// permissions`'s `-c permissions.fleet.filesystem=...` override must
    /// reach the real `agent start` call, computed only once the worktree
    /// `prepare` created actually exists.
    #[test]
    fn codex_worktree_permissions_native_arg_is_appended_for_a_real_writer_lane() {
        let (_sandbox, mut store, mut fake) = fixture();
        let project_root = store.launch.project_root.clone();
        let lane = store.launch.cwd.clone();
        let git = |dir: &Path, args: &[&str]| {
            let output = mv_state::worktrees::test_support::git()
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&project_root, &["init", "-q"]);
        git(
            &project_root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
        git(
            &project_root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "multiverse/example-builder",
                lane.to_str().unwrap(),
            ],
        );

        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        let tail = &start[boundary + 1..];
        assert!(
            tail.windows(2)
                .any(|w| w[0] == "-c" && w[1].starts_with("permissions.fleet.filesystem=")),
            "{tail:?}"
        );
        // Card `20261122-b-4971ad`: the profile `default_permissions`
        // selects must be defined on the same launch, with its read
        // boundary — `native_args` names it, this override defines it.
        assert!(
            tail.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "default_permissions=\"fleet\""),
            "{tail:?}"
        );
        assert!(
            tail.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "permissions.fleet.extends=\":workspace\""),
            "{tail:?}"
        );
        assert!(
            !tail.iter().any(|arg| arg == "--sandbox" || arg == "-s"),
            "{tail:?}"
        );
        // The returned `Dispatched::launch` is the same mutated `launch`
        // `agent start` was actually called with, so it carries the
        // override too — unlike the earlier `record_dispatch` snapshot,
        // taken before this override is computed and so never sees it.
        assert_eq!(tail, task.launch.native_args.as_slice());
    }

    /// Card `20261204-b-50ab0a`: an `--into` dispatch's new task id is
    /// not the target lane's worktree or branch. The rendered fleet
    /// profile still grants that lane's gitdir and checked-out branch
    /// ref, and denies a sibling lane's gitdir. Fake Herdr only.
    #[test]
    fn into_dispatch_codex_profile_grants_the_target_lane_git_paths() {
        let (_sandbox, mut store, mut fake) = fixture();
        let project_root = store.launch.project_root.clone();
        let owner = "20261102-builder-owner01";
        let sibling = "20261102-builder-other01";
        let worktrees = project_root.join(".multiverse").join("worktrees");
        let lane = worktrees.join(owner);
        store.launch.cwd = lane.clone();
        store.launch.native_args = argv::native_args("test-model", "codex", Some("high"), &lane);
        assert_ne!(store.launch.task_id, owner);

        let git = |dir: &Path, args: &[&str]| {
            let output = mv_state::worktrees::test_support::git()
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&project_root, &["init", "-q"]);
        git(
            &project_root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
        for (name, dest) in [(owner, &lane), (sibling, &worktrees.join(sibling))] {
            git(
                &project_root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("multiverse/{name}"),
                    dest.to_str().unwrap(),
                ],
            );
        }

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        let tail = &start[boundary + 1..];
        let table = tail
            .windows(2)
            .find(|w| w[0] == "-c" && w[1].starts_with("permissions.fleet.filesystem="))
            .map(|w| w[1].as_str())
            .unwrap_or_else(|| panic!("missing filesystem table in {tail:?}"));

        let common = project_root.canonicalize().unwrap().join(".git");
        let own_gitdir = common.join("worktrees").join(owner);
        let other_gitdir = common.join("worktrees").join(sibling);
        let own_ref = common.join("refs/heads/multiverse").join(owner);
        let other_ref = common.join("refs/heads/multiverse").join(sibling);
        let new_id_ref = common
            .join("refs/heads/multiverse")
            .join(&store.launch.task_id);
        assert!(
            table.contains(&format!("\"{}\"=\"write\"", own_gitdir.display())),
            "{table}"
        );
        assert!(
            table.contains(&format!("\"{}\"=\"write\"", own_ref.display())),
            "{table}"
        );
        assert!(
            table.contains(&format!("\"{}\"=\"deny\"", other_gitdir.display())),
            "{table}"
        );
        assert!(
            !table.contains(&format!("\"{}\"=\"write\"", other_ref.display())),
            "{table}"
        );
        assert!(
            !table.contains(&format!("\"{}\"=\"write\"", new_id_ref.display())),
            "{table}"
        );
    }

    fn hub_resolution_fixture() -> (Sandbox, Store, PathBuf) {
        let (sandbox, mut store, _fake) = fixture();
        let config = sandbox.0.join("hub-config.toml");
        store.launch.cwd = store
            .launch
            .project_root
            .join(".multiverse/worktrees")
            .join(&store.launch.task_id);
        fs::create_dir_all(&store.launch.cwd).unwrap();
        store.launch.environment.extend([
            ("MULTIVERSE_CONFIG".into(), config.to_string_lossy().into()),
            (
                "HOME".into(),
                sandbox.0.join("home").to_string_lossy().into(),
            ),
        ]);
        (sandbox, store, config)
    }

    // Revert note: restoring ambient config lookup adds the hub warning to
    // the startup-failure fixture on a host with a populated HOME config.
    #[test]
    fn hub_default_fixture_dispatch_has_no_hub_warning() {
        let (_sandbox, mut store, mut fake) = fixture();
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    // Revert note: reloading launch.environment's MULTIVERSE_CONFIG reads
    // this conflicting, unresolved hub and breaks the no-warning assertion.
    #[test]
    fn hub_resolution_without_a_configured_hub_is_none_without_warnings() {
        let (sandbox, mut store, config) = hub_resolution_fixture();
        let loaded = mv_config::load::load_config_str("[projects]\n", &config).unwrap();
        assert_eq!(configured_hub_root(&loaded).unwrap(), None);
        fs::write(
            &config,
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                sandbox.0.join("missing-hub").to_str().unwrap()
            ),
        )
        .unwrap();
        for config_present in [true, false] {
            if !config_present {
                store
                    .launch
                    .environment
                    .retain(|(key, _)| key != "MULTIVERSE_CONFIG");
            }
            for kind in ["codex", "antigravity", "agy"] {
                let mut launch = store.launch.clone();
                launch.kind = kind.into();
                ensure_agy_trust(&mut store, &launch);
                apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
                assert!(store.warnings.is_empty(), "{kind}: {:?}", store.warnings);
            }
        }
    }

    // Revert note: ignoring the store's resolution error, reloading the
    // empty config file, or warning twice fails the exact one-warning check.
    #[test]
    fn hub_resolution_of_an_unresolvable_configured_hub_warns_once() {
        let (sandbox, mut store, config) = hub_resolution_fixture();
        fs::write(&config, "[projects]\n").unwrap();
        for content in [
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                sandbox.0.join("missing-hub").to_str().unwrap()
            ),
            "[projects.multiverse]\npath = \"<<PLACEHOLDER: hub root>>\"\n".into(),
        ] {
            let loaded = mv_config::load::load_config_str(&content, &config).unwrap();
            store.hub_root = configured_hub_root(&loaded);
            assert!(store.hub_root.is_err());
            for kind in ["codex", "antigravity", "agy"] {
                store.warnings.clear();
                let mut launch = store.launch.clone();
                launch.kind = kind.into();
                ensure_agy_trust(&mut store, &launch);
                apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
                assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
                assert!(store.warnings[0].starts_with("could not resolve hub mail root: "));
                assert!(store.warnings[0].ends_with("; granting no extra hub access"));
            }
        }
    }

    // Revert note: ignoring the supplied root (or rereading the conflicting
    // config on disk) drops the Codex mail grant and Antigravity allow rule.
    #[test]
    fn hub_root_from_loaded_dispatch_config_gets_mail_grants() {
        let (sandbox, mut store, config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        fs::create_dir(&hub).unwrap();
        let hub = hub.canonicalize().unwrap();
        let loaded = mv_config::load::load_config_str(
            &format!(
                "[projects.multiverse]\npath = {:?}\n",
                hub.to_str().unwrap()
            ),
            &config,
        )
        .unwrap();
        fs::write(&config, "[projects]\n").unwrap();
        store.hub_root = configured_hub_root(&loaded);
        assert_eq!(store.hub_root, Ok(Some(hub.clone())));
        let mail = hub.join(".multiverse/mail");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        let mut launch = store.launch.clone();
        apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
        let table = launch
            .native_args
            .iter()
            .find(|arg| arg.starts_with("permissions.fleet.filesystem="))
            .expect("Codex filesystem table");
        assert!(
            table.contains(&format!("\"{}\"=\"write\"", mail.display())),
            "{table}"
        );
        assert!(
            !table.contains(&format!(
                "\"{}\"=\"write\"",
                hub.join(".multiverse").display()
            )),
            "{table}"
        );
        assert!(
            mail.is_dir(),
            "the host must prepare the narrow mail directory"
        );
        for kind in ["antigravity", "agy"] {
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            let rule = Value::String(format!("write_file({})", mail.display()));
            assert!(doc["permissions"]["allow"]
                .as_array()
                .unwrap()
                .contains(&rule));
        }
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        fs::remove_dir_all(&hub).unwrap();
        assert!(configured_hub_root(&loaded).is_err());
    }

    // Revert note: granting mail/ after a permission-denied legacy fallback drops this warning and emits an inactive mail grant.
    #[test]
    fn legacy_hub_migration_fallback_warns_once_and_grants_no_mail_access() {
        use std::os::unix::fs::PermissionsExt;
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        let state = hub.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("routing.log"), b"legacy\n").unwrap();
        let lock = state.join("routing.log.lock");
        fs::write(&lock, b"").unwrap();
        let hub_root = hub.canonicalize().unwrap();
        store.hub_root = Ok(Some(hub_root.clone()));
        let expected_mail = hub_root.join(".multiverse").join("mail");
        let expected_lock = hub_root.join(".multiverse").join("routing.log.lock");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        for kind in ["codex", "antigravity", "agy"] {
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o400)).unwrap();
            // chmod 0o400 is the production "sandbox cannot open the legacy
            // lock" path (`is_sandbox_or_readonly_error` → `migrate_hub_mail`
            // returns Ok(legacy state_dir)). A directory or dangling symlink
            // at the lock fails open with EISDIR/ELOOP, which is a different
            // `prepare_dispatch_hub_mail` branch (host-migration tail).
            if OpenOptions::new().write(true).open(&lock).is_ok() {
                eprintln!(
                    "skipping legacy_hub_migration_fallback_warns_once_and_grants_no_mail_access: \
                     this process can still write routing.log.lock after chmod 0o400 \
                     (permission bits not enforced, e.g. uid 0)"
                );
                let _ = fs::set_permissions(&lock, fs::Permissions::from_mode(0o600));
                return;
            }
            store.warnings.clear();
            let mut launch = store.launch.clone();
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            let result = apply_codex_worktree_permissions(&mut store, &mut launch);
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
            result.unwrap();
            assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
            let warning = &store.warnings[0];
            assert!(
                warning.starts_with(&format!(
                    "could not prepare hub mail directory {}",
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(warning.contains("the live log remains in"), "{warning}");
            assert!(
                warning.contains("; granting no extra hub access; "),
                "{warning}"
            );
            assert!(
                warning.contains(&format!(
                    "fix permissions on {} or {}",
                    expected_lock.display(),
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(
                !warning.contains("until a non-sandboxed caller migrates"),
                "{warning}"
            );
            assert!(!state.join("mail").exists());
            assert!(!launch
                .native_args
                .iter()
                .any(|arg| arg.contains("/mail\"=\"write\"")));
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(doc["permissions"], json!({"deny": ["write_file(.env)"]}));
        }
    }

    // Revert note: bypassing preparation failures at either dispatch caller emits a mail grant or loses the warning.
    #[test]
    fn forked_hub_dispatch_warns_once_and_grants_no_mail_access() {
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        let mail = hub.join(".multiverse/mail");
        fs::create_dir_all(&mail).unwrap();
        fs::write(mail.join("routing.log"), b"migrated\n").unwrap();
        fs::write(hub.join(".multiverse/routing.log"), b"fork\n").unwrap();
        let hub_root = hub.canonicalize().unwrap();
        store.hub_root = Ok(Some(hub_root.clone()));
        let expected_mail = hub_root.join(".multiverse").join("mail");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        for kind in ["codex", "antigravity", "agy"] {
            store.warnings.clear();
            let mut launch = store.launch.clone();
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
            assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
            let warning = &store.warnings[0];
            assert!(
                warning.starts_with(&format!(
                    "could not prepare hub mail directory {}",
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(warning.contains("forked hub routing logs"), "{warning}");
            assert!(
                warning.contains("; granting no extra hub access; "),
                "{warning}"
            );
            assert!(
                warning.contains("stop old binaries and reconcile both logs"),
                "{warning}"
            );
            assert!(
                !warning.contains("until a non-sandboxed caller migrates"),
                "{warning}"
            );
            assert!(!launch
                .native_args
                .iter()
                .any(|arg| arg.contains(&format!("\"{}\"=\"write\"", expected_mail.display()))));
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(doc["permissions"], json!({"deny": ["write_file(.env)"]}));
        }
    }

    // Revert note: using the forked or fallback tail here hides a generic
    // prepare error behind the wrong remedy.
    #[test]
    fn hub_mail_prepare_error_warns_with_host_migration_tail() {
        use std::os::unix::fs::PermissionsExt;
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        let state = hub.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        let tomb = state.join("routing.log");
        fs::write(&tomb, b"").unwrap();
        fs::set_permissions(&tomb, fs::Permissions::from_mode(0o400)).unwrap();
        let hub_root = hub.canonicalize().unwrap();
        store.hub_root = Ok(Some(hub_root.clone()));
        let expected_mail = hub_root.join(".multiverse").join("mail");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        for kind in ["codex", "antigravity", "agy"] {
            store.warnings.clear();
            let mut launch = store.launch.clone();
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
            assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
            let warning = &store.warnings[0];
            assert!(
                warning.starts_with(&format!(
                    "could not prepare hub mail directory {}",
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(warning.contains("tombstone"), "{warning}");
            assert!(
                warning.contains("; granting no extra hub access; "),
                "{warning}"
            );
            assert!(
                warning.contains(
                    "the lane will not be able to mail home until a non-sandboxed caller migrates the hub"
                ),
                "{warning}"
            );
            assert!(!warning.contains("fix permissions on"), "{warning}");
            assert!(!launch
                .native_args
                .iter()
                .any(|arg| arg.contains(&format!("\"{}\"=\"write\"", expected_mail.display()))));
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(doc["permissions"], json!({"deny": ["write_file(.env)"]}));
        }
    }

    // Revert note: skipping hub == project leaves its legacy log unmigrated and drops mail access for writer/reader Codex and Agy lanes.
    #[test]
    fn dispatch_into_hub_project_migrates_before_granting_mail() {
        for kind in ["codex", "antigravity", "agy"] {
            for reader in [false, true] {
                if reader && kind != "codex" {
                    continue;
                }
                let (sandbox, mut store, _config) = hub_resolution_fixture();
                let root = store.launch.project_root.canonicalize().unwrap();
                fs::write(root.join(".multiverse/routing.log"), b"legacy\n").unwrap();
                store.hub_root = Ok(Some(root.clone()));
                let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
                let mut launch = store.launch.clone();
                launch.kind = kind.into();
                if reader {
                    launch.cwd = root.clone();
                }
                ensure_agy_trust(&mut store, &launch);
                apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
                let mail = root.join(".multiverse/mail");
                assert_eq!(fs::read(mail.join("routing.log")).unwrap(), b"legacy\n");
                assert!(fs::read(root.join(".multiverse/routing.log"))
                    .unwrap()
                    .is_empty());
                if kind == "codex" {
                    assert!(launch
                        .native_args
                        .iter()
                        .any(|arg| arg.contains(&format!("\"{}\"=\"write\"", mail.display()))));
                } else {
                    let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
                    assert_eq!(
                        doc["permissions"]["allow"],
                        json!([format!("write_file({})", mail.display())])
                    );
                }
                assert!(store.warnings.is_empty(), "{:?}", store.warnings);
            }
        }
    }

    // Revert note: discarding the malformed-policy warning or aborting the trust update breaks the dispatch warning/trust assertions.
    #[test]
    fn agy_malformed_hub_policy_warns_through_dispatch_and_keeps_lane_trust() {
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        fs::create_dir(&hub).unwrap();
        store.hub_root = Ok(Some(hub.canonicalize().unwrap()));
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        fs::write(
            &settings,
            serde_json::to_vec(
                &json!({"trustedWorkspaces": [root], "permissions": {"allow": false}}),
            )
            .unwrap(),
        )
        .unwrap();
        let mut launch = store.launch.clone();
        launch.kind = "agy".into();
        ensure_agy_trust(&mut store, &launch);
        let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        assert!(doc["trustedWorkspaces"]
            .as_array()
            .unwrap()
            .contains(&json!(launch.cwd.canonicalize().unwrap())));
        assert_eq!(doc["permissions"], json!({"allow": false}));
        assert_eq!(store.warnings.len(), 1);
        assert!(store.warnings[0].contains("malformed permissions/allow/ask/deny"));
    }

    /// Card `20261122-b-a8b112`: `native_args` always selects
    /// `default_permissions="fleet"`, but the filesystem table is `None`
    /// when `cwd` does not exist. Codex refuses an undefined profile, so
    /// apply must still define `fleet` via the extends override. Restoring
    /// the None branch to a no-op fails this test.
    #[test]
    fn a_missing_codex_cwd_still_defines_the_fleet_profile_native_args_selects() {
        let (sandbox, mut store, _fake) = fixture();
        let missing = sandbox.0.join("not-created-yet");
        let mut launch = PreparedLaunch {
            project_root: sandbox.0.clone(),
            project: "sandbox".into(),
            cwd: missing.clone(),
            task_id: "20261122-builder-a8b112".into(),
            agent_name: "example-builder".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "test-model".into(),
            seat: "test-seat".into(),
            brief: String::new(),
            native_args: argv::native_args("test-model", "codex", None, &missing),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };
        assert!(
            !missing.exists(),
            "this test is the None path: cwd must not exist"
        );
        apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();

        let selected = launch
            .native_args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "default_permissions=\"fleet\"");
        let defined = launch
            .native_args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "permissions.fleet.extends=\":workspace\"");
        assert!(selected, "{:?}", launch.native_args);
        assert!(defined, "{:?}", launch.native_args);
        assert!(
            !launch
                .native_args
                .iter()
                .any(|a| a.starts_with("permissions.fleet.filesystem=")),
            "a missing cwd cannot describe a filesystem table: {:?}",
            launch.native_args
        );
        assert!(
            !launch
                .native_args
                .iter()
                .any(|a| a == "--sandbox" || a == "-s"),
            "{:?}",
            launch.native_args
        );
    }

    /// Card `20261117-b-249af1`: Codex has no flag that restricts what it
    /// can *read* on macOS, so the only enforceable mitigation is pinning
    /// its working root with `-C`/`--cd` to the lane `prepare` already
    /// created, rather than letting it inherit the pane's shell `cd`
    /// alone. Asserts against the argv `agent start` actually received,
    /// the same fake-herdr round trip as the permissions-override test
    /// above — proving the pin without ever invoking real Codex.
    #[test]
    fn codex_is_launched_with_its_worktree_pinned_as_the_root() {
        let (_sandbox, mut store, mut fake) = fixture();
        let lane = store.launch.cwd.clone();

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        let tail = &start[boundary + 1..];
        let dash_c = tail
            .iter()
            .position(|s| s == "-C")
            .expect("a codex lane must pin its root with -C");
        assert_eq!(tail[dash_c + 1], lane.to_str().unwrap());
    }

    #[test]
    fn a_grok_dispatch_pre_trusts_the_project_root_and_lane_in_its_own_grok_home() {
        let (sandbox, mut store, mut fake) = grok_fixture();
        let grok_home = sandbox.0.join("grok-home");
        store
            .launch
            .environment
            .retain(|(key, _)| key == "MULTIVERSE_STATE_DIR");
        store
            .launch
            .environment
            .push(("GROK_HOME".into(), grok_home.to_string_lossy().into()));
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let rendered = fs::read_to_string(grok_home.join("trusted_folders.toml")).unwrap();
        let doc: toml_edit::DocumentMut = rendered.parse().unwrap();
        for path in [&store.launch.project_root, &store.launch.cwd] {
            let key = fs::canonicalize(path)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                doc["folders"][key.as_str()]["trusted"].as_bool(),
                Some(true),
                "{key} not pre-trusted in {rendered}"
            );
        }
    }

    #[test]
    fn a_codex_dispatch_writes_no_grok_trust_store() {
        let (sandbox, mut store, mut fake) = fixture();
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert!(!sandbox.0.join("config/trusted_folders.toml").exists());
    }

    #[test]
    fn an_agy_dispatch_pre_trusts_only_its_task_lane_in_the_launch_home() {
        for kind in ["antigravity", "agy"] {
            let (sandbox, mut store, mut fake) = agy_fixture();
            store.launch.kind = kind.into();
            let root = fs::canonicalize(&store.launch.project_root).unwrap();
            let (path, before) = seed_agy_settings(&sandbox, json!([root, "/existing/project"]));
            dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            let after: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            let mut expected: Value = serde_json::from_slice(&before).unwrap();
            expected["trustedWorkspaces"]
                .as_array_mut()
                .unwrap()
                .push(json!(fs::canonicalize(&store.launch.cwd).unwrap()));
            assert_eq!(after, expected);
            assert_eq!(fake.called("agent", "start").len(), 1);
        }
    }

    #[test]
    fn an_untrusted_agy_project_keeps_its_settings_and_trust_dialog_behavior() {
        let (sandbox, mut store, mut fake) = agy_fixture();
        let (path, before) = seed_agy_settings(&sandbox, json!(["/another/project"]));
        fake.banner = Some(AGY_TRUST);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(
            failed_to_start_reason(&error),
            "needs-attention:trust-dialog"
        );
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_settings_error_warns_and_still_leaves_the_dialog_unanswered() {
        let (sandbox, mut store, mut fake) = agy_fixture();
        let (path, _) = seed_agy_settings(&sandbox, json!([]));
        fs::write(&path, b"{broken json").unwrap();
        fake.banner = Some(AGY_TRUST);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_trust_dialog(&error));
        assert_eq!(fs::read(path).unwrap(), b"{broken json");
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("could not pre-trust Antigravity")));
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn agy_pre_trust_skips_custom_commands_other_kinds_and_outside_paths() {
        for variant in ["custom", "codex", "outside"] {
            let (sandbox, mut store, _fake) = agy_fixture();
            let root = fs::canonicalize(&store.launch.project_root).unwrap();
            let (path, before) = seed_agy_settings(&sandbox, json!([root]));
            match variant {
                "custom" => store.launch.command = Some("wrapped-agy".into()),
                "codex" => store.launch.kind = "codex".into(),
                "outside" => store.launch.cwd = sandbox.0.join("outside"),
                _ => unreachable!(),
            }
            fs::create_dir_all(&store.launch.cwd).unwrap();
            let launch = store.launch.clone();
            ensure_agy_trust(&mut store, &launch);
            assert_eq!(fs::read(path).unwrap(), before);
        }
    }

    #[test]
    fn an_agy_shared_checkout_seer_dispatch_passes_readiness_without_modifying_settings() {
        // Shared-checkout read-only role (Seer) on Antigravity: the readiness
        // probe has no lane-worktree-only marker and passes against `AGY_IDLE`,
        // while `ensure_agy_trust` obeys the own-lane-only pre-trust rule and
        // leaves `settings.json` untouched.
        let (sandbox, mut store, mut fake) = agy_fixture();
        store.launch.role = "seer".into();
        store.launch.cwd = store.launch.project_root.clone();
        let root = fs::canonicalize(&store.launch.project_root).unwrap();
        let (path, before) = seed_agy_settings(&sandbox, json!([root]));

        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }
}
