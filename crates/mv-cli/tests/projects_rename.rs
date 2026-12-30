#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::thread;
use std::time::Duration;

use mv_state::queue_store::{self, QueueStore, Ticket};
use support::{assert_code, stderr, stdout, Sandbox};

/// Run `multiverse` inside `sandbox` with `HERDR_PANE_ID` and
/// `HERDR_SOCKET_PATH` explicitly unset so tests never touch a live pane or
/// socket.
fn mv_in(sandbox: &Sandbox, cwd: &Path, args: &[&str]) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

/// Set up a neutral-named fleet (`alpha`, `gamma`, and `multiverse` hub) inside
/// `sandbox` with comments, activity pairs, dashboard_tab, backlog cards,
/// activity messages (plain + open ask), a finished lane worktree + routing
/// rows, an active grant, a standing directive, and an open Herdr workspace.
struct Fixture {
    sandbox: Sandbox,
    alpha: PathBuf,
    gamma: PathBuf,
    hub: PathBuf,
    config_path: PathBuf,
    state_dir: PathBuf,
    finished_task_id: String,
    open_card_id: String,
    done_card_id: String,
    grant_id: String,
    workspace_id: String,
}

impl Fixture {
    fn new() -> Self {
        let sandbox = Sandbox::new();
        let alpha = sandbox.root.join("alpha");
        let gamma = sandbox.root.join("gamma");
        let hub = sandbox.root.join("runtime/home");
        for dir in [&alpha, &gamma, &hub] {
            fs::create_dir_all(dir).unwrap();
            init_git(&sandbox, dir);
        }

        let config_path = sandbox.root.join("config/config.toml");
        let state_dir = sandbox.root.join("runtime");
        let config_text = format!(
            r#"# Fleet top comment must survive rename
max_concurrent = 3

[board]
# Board comment must survive rename
dashboard_tab = ["alpha", "gamma"]

[accounts.seat-a]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:seat-a"
short = "sa"

[accounts.seat-nexus]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{codex_home}'
pool = "claude:nexus"
short = "nx"
interactive = true
command = "claude"

[roles.builder]
write_scope = "declared"
effort = "low"
on_exhausted = "queue"
skills = []

[roles.builder.models]
codex = "gpt-test"

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "queue"
skills = []

[roles.scout.models]
codex = "gpt-test"

[projects.multiverse]
path = '{hub}'
short = "mv"

[projects.alpha]
# Project alpha comment must survive rename
path = '{alpha}'
short = "al"

[projects.alpha.chains]
# Chain comment must survive rename
builder = ["seat-a"]
scout = ["seat-a"]

[projects.gamma]
path = '{gamma}'
short = "gm"

[projects.gamma.chains]
builder = ["seat-a"]

[activity.pairs]
# Activity pair comment must survive rename
alpha = ["gamma"]
gamma = ["alpha"]

[mail.pairs]
alpha = ["gamma"]
gamma = ["alpha"]
"#,
            codex_home = sandbox.root.join("codex-home").display(),
            hub = hub.display(),
            alpha = alpha.display(),
            gamma = gamma.display(),
        );
        fs::write(&config_path, &config_text).unwrap();
        mv_config::load::load_config(&config_path).expect("fixture config must load");

        // 1. Backlog cards (one open, one done) in alpha.
        let add_open = mv_in(
            &sandbox,
            &alpha,
            &[
                "backlog",
                "add",
                "Open card before rename",
                "--why",
                "must stay visible after rename",
            ],
        );
        assert_code(&add_open, 0);
        let open_card_id = extract_card_id(&stdout(&add_open));

        let add_done = mv_in(
            &sandbox,
            &alpha,
            &[
                "backlog",
                "add",
                "Done card before rename",
                "--why",
                "completed pre-rename",
            ],
        );
        assert_code(&add_done, 0);
        let done_card_id = extract_card_id(&stdout(&add_done));
        let mark_done = mv_in(
            &sandbox,
            &alpha,
            &["backlog", "done", &done_card_id, "--evidence", "verified"],
        );
        assert_code(&mark_done, 0);

        // 2. Activity history: one plain message from hub and one open ask from gamma.
        let send_plain = mv_in(
            &sandbox,
            &hub,
            &["activity", "send", "alpha", "pre-rename hub notice"],
        );
        assert_code(&send_plain, 0);

        let send_ask = mv_in(
            &sandbox,
            &gamma,
            &[
                "activity",
                "send",
                "alpha",
                "pre-rename question from gamma",
                "--ask",
            ],
        );
        assert_code(&send_ask, 0);

        // 3. Finished lane worktree + routing log task history in alpha.
        let finished_task_id = "20261206-builder-112233".to_string();
        let wt_dir = alpha.join(".multiverse/worktrees").join(&finished_task_id);
        fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
        let mut wt_add = sandbox.command("git");
        wt_add
            .current_dir(&alpha)
            .args([
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("multiverse/{finished_task_id}"),
            ])
            .arg(&wt_dir);
        assert_code(&wt_add.output().unwrap(), 0);

        let task_dir = alpha.join(".multiverse/tasks").join(&finished_task_id);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("brief.md"), "# finished brief\n").unwrap();
        fs::write(task_dir.join("result.md"), "# finished result\n").unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();

        let routing_log = alpha.join(".multiverse/routing.log");
        let existing_log = fs::read_to_string(&routing_log).unwrap_or_default();
        let task_rows = format!(
            "2026-12-06T10:00:00Z\tevent=dispatch\ttask={finished_task_id}\trole=builder\taccount=seat-a\tagent=al-buil-sa\tbranch=multiverse/{finished_task_id}\n\
             2026-12-06T10:00:05Z\tevent=started\ttask={finished_task_id}\tpane=w53:p9\n\
             2026-12-06T10:05:00Z\tevent=result\ttask={finished_task_id}\tstatus=done\tstate=done\tpane=w53:p9\n"
        );
        fs::write(&routing_log, format!("{existing_log}{task_rows}")).unwrap();

        // 4. Active grant for alpha.
        let grant_out = mv_in(
            &sandbox,
            &hub,
            &[
                "grant",
                "alpha",
                "--lanes",
                "2",
                "--for",
                "4h",
                "--reason",
                "pre-rename capacity",
            ],
        );
        assert_code(&grant_out, 0);
        let grant_id = extract_grant_id(&stdout(&grant_out));

        // 5. Standing directive for alpha.
        let dir_root = state_dir.join("directives");
        fs::create_dir_all(&dir_root).unwrap();
        fs::write(dir_root.join("alpha.md"), "keep tests green\n").unwrap();

        // 6. Open Herdr workspace labeled "alpha" in fake-herdr.
        let ws_create = sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            "alpha",
            "--cwd",
            alpha.to_str().unwrap(),
            "--no-focus",
        ]);
        let ws_json: serde_json::Value = serde_json::from_str(&stdout(&ws_create)).unwrap();
        let workspace_id = ws_json["result"]["workspace"]["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();

        Self {
            sandbox,
            alpha,
            gamma,
            hub,
            config_path,
            state_dir,
            finished_task_id,
            open_card_id,
            done_card_id,
            grant_id,
            workspace_id,
        }
    }
}

fn init_git(sandbox: &Sandbox, dir: &Path) {
    let mut init = sandbox.command("git");
    init.current_dir(dir).args(["init", "-q", "-b", "main"]);
    assert_code(&init.output().unwrap(), 0);
    fs::write(dir.join("README.md"), "fixture\n").unwrap();
    let mut add = sandbox.command("git");
    add.current_dir(dir).args(["add", "README.md"]);
    assert_code(&add.output().unwrap(), 0);
    let mut commit = sandbox.command("git");
    commit.current_dir(dir).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
        "commit",
        "-qm",
        "init",
    ]);
    assert_code(&commit.output().unwrap(), 0);
}

fn extract_card_id(out: &str) -> String {
    out.split_whitespace()
        .find(|tok| tok.contains("-b-"))
        .unwrap_or_else(|| panic!("no card id in stdout:\n{out}"))
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .to_string()
}

fn extract_grant_id(out: &str) -> String {
    out.split_whitespace()
        .find(|tok| tok.contains("-grant-"))
        .unwrap_or_else(|| panic!("no grant id in stdout:\n{out}"))
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .to_string()
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(base, &path, out);
            } else if meta.is_file() {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    walk(root, root, &mut out);
    out
}

#[test]
fn rename_preserves_all_history_open_cards_grants_directives_and_workspace() {
    let fx = Fixture::new();

    // Capture routing.log bytes before rename to verify append-only history is NOT rewritten.
    let routing_log_before = fs::read(fx.alpha.join(".multiverse/routing.log")).unwrap();

    let out = mv_in(
        &fx.sandbox,
        &fx.hub,
        &["projects", "rename", "alpha", "beta"],
    );
    assert_code(&out, 0);
    let rename_stdout = stdout(&out);
    assert!(
        rename_stdout.contains("Renamed project alpha -> beta"),
        "{rename_stdout}"
    );
    let backup_line = rename_stdout
        .lines()
        .find(|l| l.starts_with("backup: "))
        .unwrap_or_else(|| panic!("missing backup line:\n{rename_stdout}"));
    let backup_dir = PathBuf::from(backup_line.strip_prefix("backup: ").unwrap().trim());
    assert!(backup_dir.is_dir(), "backup dir must exist: {backup_dir:?}");
    assert!(backup_dir.starts_with(&fx.state_dir));
    assert!(backup_dir.join("manifest.json").is_file());

    // Append-only routing.log was NOT rewritten.
    assert_eq!(
        fs::read(fx.alpha.join(".multiverse/routing.log")).unwrap(),
        routing_log_before
    );

    // Config comments survived and previous_names recorded.
    let cfg_text = fs::read_to_string(&fx.config_path).unwrap();
    assert!(cfg_text.contains("# Fleet top comment must survive rename"));
    assert!(cfg_text.contains("# Project alpha comment must survive rename"));
    assert!(cfg_text.contains("# Activity pair comment must survive rename"));
    assert!(cfg_text.contains("[projects.beta]"));
    assert!(cfg_text.contains("previous_names = [\"alpha\"]"));
    assert!(cfg_text.contains("dashboard_tab = [\"beta\", \"gamma\"]"));

    // Herdr workspace label updated in fake-herdr.
    let ws_list = fx.sandbox.herdr(&["workspace", "list"]);
    let ws_json: serde_json::Value = serde_json::from_str(&stdout(&ws_list)).unwrap();
    let ws = ws_json["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace_id"] == fx.workspace_id)
        .unwrap();
    assert_eq!(ws["label"], "beta");

    // `projects --names` shows beta, not alpha.
    let projects_out = mv_in(&fx.sandbox, &fx.hub, &["projects", "--names"]);
    assert_code(&projects_out, 0);
    let projects_text = stdout(&projects_out);
    let names: Vec<&str> = projects_text.lines().collect();
    assert!(names.contains(&"beta"), "{names:?}");
    assert!(!names.contains(&"alpha"), "{names:?}");

    // `backlog list beta` shows the open card; `--done` shows the done card.
    let bl_open = mv_in(&fx.sandbox, &fx.hub, &["backlog", "list", "beta"]);
    assert_code(&bl_open, 0);
    assert!(
        stdout(&bl_open).contains(&fx.open_card_id)
            && stdout(&bl_open).contains("Open card before rename"),
        "open card missing under beta:\n{}",
        stdout(&bl_open)
    );
    let bl_done = mv_in(&fx.sandbox, &fx.hub, &["backlog", "list", "beta", "--done"]);
    assert_code(&bl_done, 0);
    assert!(
        stdout(&bl_done).contains(&fx.done_card_id)
            && stdout(&bl_done).contains("Done card before rename"),
        "done card missing under beta:\n{}",
        stdout(&bl_done)
    );

    // `tasks beta` shows pre-rename task history.
    let tasks_out = mv_in(&fx.sandbox, &fx.hub, &["tasks", "beta", "--read-only"]);
    assert_code(&tasks_out, 0);
    assert!(
        stdout(&tasks_out).contains(&fx.finished_task_id),
        "task history missing under beta:\n{}",
        stdout(&tasks_out)
    );

    // `activity inbox --peek` under beta shows BOTH pre-rename activity rows!
    // (Falsifier: dropping alias resolution makes this assertion fail!)
    let inbox_out = mv_in(&fx.sandbox, &fx.alpha, &["activity", "inbox", "--peek"]);
    assert_code(&inbox_out, 0);
    let inbox_text = stdout(&inbox_out);
    assert!(
        inbox_text.contains("pre-rename hub notice"),
        "pre-rename hub message missing in beta inbox:\n{inbox_text}"
    );
    assert!(
        inbox_text.contains("pre-rename question from gamma"),
        "pre-rename ask missing in beta inbox:\n{inbox_text}"
    );

    // `grant --list beta` shows the active grant under beta.
    let grant_list = mv_in(&fx.sandbox, &fx.hub, &["grant", "--list", "beta"]);
    assert_code(&grant_list, 0);
    assert!(
        stdout(&grant_list).contains(&fx.grant_id) && stdout(&grant_list).contains("beta"),
        "grant missing under beta:\n{}",
        stdout(&grant_list)
    );

    // `board beta --read-only` shows beta, open card, grant, and unread mail / owed reply.
    let board_out = mv_in(&fx.sandbox, &fx.hub, &["board", "beta", "--read-only"]);
    assert_code(&board_out, 0);
    let board_text = stdout(&board_out);
    assert!(
        board_text.contains("Open card before rename"),
        "open card missing on board:\n{board_text}"
    );
    assert!(
        board_text.contains("beta"),
        "project name beta missing on board:\n{board_text}"
    );
    assert!(
        board_text.contains("GRANTS (2)") && board_text.contains("beta  2 left"),
        "grant missing on board:\n{board_text}"
    );
    assert!(
        board_text.contains("OWED REPLIES (1)"),
        "pre-rename owed reply missing on board:\n{board_text}"
    );
    assert!(
        board_text.contains("MAIL (3)"),
        "pre-rename unread mail missing on board:\n{board_text}"
    );

    // `workers --read-only` shows beta in projects line and grant under beta.
    let workers_out = mv_in(&fx.sandbox, &fx.hub, &["workers", "--read-only"]);
    assert_code(&workers_out, 0);
    let workers_text = stdout(&workers_out);
    assert!(
        workers_text.contains("beta"),
        "beta missing in workers output:\n{workers_text}"
    );
    assert!(
        workers_text.contains("project beta"),
        "grant not attributed to beta in workers output:\n{workers_text}"
    );

    // `directives show beta` shows the moved standing directive.
    let dir_out = mv_in(&fx.sandbox, &fx.hub, &["directives", "show", "beta"]);
    assert_code(&dir_out, 0);
    assert!(
        stdout(&dir_out).contains("keep tests green"),
        "directive missing under beta:\n{}",
        stdout(&dir_out)
    );

    // Old-name lookups across commands exit 3 with clear "renamed to beta" message.
    for (cwd, args) in [
        (&fx.hub, vec!["backlog", "list", "alpha"]),
        (&fx.hub, vec!["tasks", "alpha", "--read-only"]),
        (&fx.hub, vec!["grant", "--list", "alpha"]),
        (&fx.hub, vec!["board", "alpha", "--read-only"]),
        (&fx.gamma, vec!["activity", "send", "alpha", "hello"]),
        (&fx.hub, vec!["directives", "show", "alpha"]),
        (&fx.hub, vec!["projects", "rename", "alpha", "delta"]),
    ] {
        let res = mv_in(&fx.sandbox, cwd, &args);
        assert_code(&res, 3);
        let combined = format!("{}\n{}", stdout(&res), stderr(&res));
        assert!(
            combined.contains("renamed to beta"),
            "args {args:?} did not mention 'renamed to beta':\n{combined}"
        );
    }
}

/// The permission bits of a file. Windows has none, so there it is whether the
/// file is private, which is what rewriting it would change.
fn rights(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }
    #[cfg(windows)]
    {
        u32::from(mv_core::test_support::is_private(path))
    }
}

/// Every file's bytes plus its [`rights`], keyed by path.
fn snapshot_tree_with_rights(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
    snapshot_tree(root)
        .into_iter()
        .map(|(rel, bytes)| {
            let rights = rights(&root.join(&rel));
            (rel, (bytes, rights))
        })
        .collect()
}

#[test]
fn dry_run_prints_plan_and_leaves_tree_byte_identical() {
    let fx = Fixture::new();
    // A malformed hub episode table: the store's own loader would move it
    // aside to `notify-state.json.corrupt-*`; planning must not.
    let hub_episodes = fx.hub.join(".multiverse/notify-state.json");
    fs::create_dir_all(hub_episodes.parent().unwrap()).unwrap();
    fs::write(&hub_episodes, "{\"picker_blocked|alpha|q\": not json").unwrap();
    // Not what a rewrite would leave. On Windows the new file is not private,
    // which is the same there.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hub_episodes, fs::Permissions::from_mode(0o640)).unwrap();
    }
    #[cfg(windows)]
    assert_eq!(rights(&hub_episodes), 0);
    let mtime_before = fs::metadata(&hub_episodes).unwrap().modified().unwrap();
    let before = snapshot_tree_with_rights(&fx.sandbox.root);

    let moved_target = fx.sandbox.root.join("beta-moved");
    let mut args = vec!["projects", "rename", "alpha", "beta", "--dry-run"];
    // Windows refuses `--path`, see `project_rename`.
    if !cfg!(windows) {
        args.extend(["--path", moved_target.to_str().unwrap()]);
    }
    let out = mv_in(&fx.sandbox, &fx.hub, &args);
    assert_code(&out, 0);
    let text = stdout(&out);
    assert!(
        text.contains("Dry run: would rename project alpha -> beta"),
        "{text}"
    );
    assert_eq!(text.contains("move repo:"), !cfg!(windows), "{text}");
    assert!(text.contains("move directive:"), "{text}");
    assert!(text.contains("herdr workspace rename:"), "{text}");

    assert!(
        text.contains("leave untouched:") && text.contains("not a valid episode table"),
        "{text}"
    );

    let after = snapshot_tree_with_rights(&fx.sandbox.root);
    assert_eq!(
        before, after,
        "--dry-run must leave every file name, byte, and mode identical"
    );
    assert_eq!(
        fs::metadata(&hub_episodes).unwrap().modified().unwrap(),
        mtime_before
    );
}

// Unix only: the failure comes from a folder without write permission.
#[cfg(unix)]
#[test]
fn midway_failure_restores_every_file_byte_identically() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();

    // Seed notify-state.json so multiple state files are modified before the failure point.
    let notify_path = fx.state_dir.join("notify-state.json");
    fs::write(
        &notify_path,
        "{\n  \"fleet_sends\": [],\n  \"projects\": {\n    \"alpha\": {\n      \"sends\": [],\n      \"titles\": {}\n    }\n  }\n}\n",
    )
    .unwrap();

    let cfg_before = fs::read(&fx.config_path).unwrap();
    let grant_before = fs::read(fx.state_dir.join("grant-state.json")).unwrap();
    let notify_before = fs::read(&notify_path).unwrap();
    let directive_before = fs::read(fx.state_dir.join("directives/alpha.md")).unwrap();

    // Make directives/ read-only so config.toml, grant-state.json, and notify-state.json
    // are rewritten first, then moving directives/alpha.md -> beta.md fails with EACCES.
    let directives_dir = fx.state_dir.join("directives");
    fs::set_permissions(&directives_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let probe = directives_dir.join(".mode-probe");
    if fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok()
    {
        let _ = fs::remove_file(&probe);
        fs::set_permissions(&directives_dir, fs::Permissions::from_mode(0o700)).unwrap();
        eprintln!(
            "skipping midway_failure_restores_every_file_byte_identically: \
             this process can still create a file in directives/ after chmod 0o500 \
             (permission bits not enforced, e.g. uid 0)"
        );
        return;
    }

    let out = mv_in(
        &fx.sandbox,
        &fx.hub,
        &["projects", "rename", "alpha", "beta"],
    );

    // Restore permissions immediately so tempdir cleanup always works even on assert failure.
    fs::set_permissions(&directives_dir, fs::Permissions::from_mode(0o700)).unwrap();

    assert_code(&out, 1);
    let err = stderr(&out);
    assert!(
        err.contains("rolled back from backup") && err.contains("backup kept at"),
        "expected rollback message in stderr:\n{err}"
    );
    assert_eq!(fs::read(&fx.config_path).unwrap(), cfg_before);
    assert_eq!(
        fs::read(fx.state_dir.join("grant-state.json")).unwrap(),
        grant_before
    );
    assert_eq!(fs::read(&notify_path).unwrap(), notify_before);
    assert_eq!(
        fs::read(directives_dir.join("alpha.md")).unwrap(),
        directive_before
    );
    assert!(!directives_dir.join("beta.md").exists());
}

#[test]
fn running_lane_refuses_and_wait_succeeds_once_finished() {
    let fx = Fixture::new();

    // Append an active, unfinished task (no terminal status file, no event=result).
    let active_task = "20261206-builder-998877";
    let task_dir = fx.alpha.join(".multiverse/tasks").join(active_task);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("brief.md"), "# active brief\n").unwrap();
    let log_path = fx.alpha.join(".multiverse/routing.log");
    let mut log_text = fs::read_to_string(&log_path).unwrap();
    log_text.push_str(&format!(
        "2026-12-06T12:00:00Z\tevent=dispatch\ttask={active_task}\trole=builder\taccount=seat-a\tagent=al-buil-sa-2\tbranch=multiverse/{active_task}\n\
         2026-12-06T12:00:02Z\tevent=started\ttask={active_task}\tpane=w53:p12\n"
    ));
    fs::write(&log_path, log_text).unwrap();

    // Without --wait, rename refuses with exit 1.
    let refused = mv_in(
        &fx.sandbox,
        &fx.hub,
        &["projects", "rename", "alpha", "beta"],
    );
    assert_code(&refused, 1);
    assert!(
        stderr(&refused).contains(active_task),
        "refusal should name running task:\n{}",
        stderr(&refused)
    );

    // Invalid and colliding new names also refuse with exit 1.
    let bad_name = mv_in(
        &fx.sandbox,
        &fx.hub,
        &["projects", "rename", "alpha", "../escape"],
    );
    assert_code(&bad_name, 1);
    let existing_name = mv_in(
        &fx.sandbox,
        &fx.hub,
        &["projects", "rename", "alpha", "gamma"],
    );
    assert_code(&existing_name, 1);

    // Allow the background finisher and rename process ample scheduling time.
    let status_file = task_dir.join("status");
    let finisher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        fs::write(status_file, "done\n").unwrap();
    });
    let waited = mv_in(
        &fx.sandbox,
        &fx.hub,
        &["projects", "rename", "alpha", "beta", "--wait", "120s"],
    );
    finisher.join().unwrap();
    assert_code(&waited, 0);
    assert!(stdout(&waited).contains("Renamed project alpha -> beta"));
}

// Unix only: Windows refuses `--path`, see `project_rename`.
#[cfg(unix)]
#[test]
fn rename_with_path_moves_repo_and_repairs_worktrees() {
    let fx = Fixture::new();

    // Refuses when target path already exists.
    let existing_dir = fx.sandbox.root.join("already-here");
    fs::create_dir_all(&existing_dir).unwrap();
    let refused = mv_in(
        &fx.sandbox,
        &fx.hub,
        &[
            "projects",
            "rename",
            "alpha",
            "beta",
            "--path",
            existing_dir.to_str().unwrap(),
        ],
    );
    assert_code(&refused, 1);
    assert!(stderr(&refused).contains("already exists"));

    // Move to a fresh target directory.
    let new_dir = fx.sandbox.root.join("beta-repo");
    let out = mv_in(
        &fx.sandbox,
        &fx.hub,
        &[
            "projects",
            "rename",
            "alpha",
            "beta",
            "--path",
            new_dir.to_str().unwrap(),
        ],
    );
    assert_code(&out, 0);
    assert!(!fx.alpha.exists(), "old dir must be moved away");
    assert!(new_dir.is_dir(), "new dir must exist");

    // Registered worktree inside the moved repo still works with git!
    let moved_wt = new_dir
        .join(".multiverse/worktrees")
        .join(&fx.finished_task_id);
    assert!(moved_wt.is_dir());
    let mut git_status = fx.sandbox.command("git");
    git_status.args(["-C", moved_wt.to_str().unwrap(), "status", "--short"]);
    let status_out = git_status.output().unwrap();
    assert_code(&status_out, 0);

    // Backlog, tasks, and activity inbox all work under the moved repo!
    let bl = mv_in(&fx.sandbox, &fx.hub, &["backlog", "list", "beta"]);
    assert_code(&bl, 0);
    assert!(stdout(&bl).contains(&fx.open_card_id));

    let inbox = mv_in(&fx.sandbox, &new_dir, &["activity", "inbox", "--peek"]);
    assert_code(&inbox, 0);
    assert!(stdout(&inbox).contains("pre-rename hub notice"));
}

fn enqueue_waiting_ticket(state_dir: &Path, task_id: &str, project: &str) {
    let ticket = Ticket {
        schema_version: queue_store::SCHEMA_VERSION,
        task_id: task_id.to_string(),
        project: project.to_string(),
        card: String::new(),
        role: "builder".to_string(),
        priority: 0,
        enqueued_at: "2026-12-09T10:00:00+00:00".to_string(),
        seat_chain: vec!["seat-a".to_string()],
        prefer: Vec::new(),
        pin: "unpinned".to_string(),
        pool: "fleet".to_string(),
        reviewing: Vec::new(),
        into: None,
        exclude_vendor: Vec::new(),
        commits: Vec::new(),
        scope: Vec::new(),
        input: Vec::new(),
        title: None,
        column: None,
        full: false,
        from_revise: None,
    };
    QueueStore::new(state_dir)
        .enqueue(
            &ticket,
            &format!("# Task {task_id}\n"),
            &serde_json::json!({ "task": task_id }),
        )
        .unwrap();
}

#[test]
fn rename_preview_includes_dispatch_queue_ticket_rewrite_count() {
    let sandbox = Sandbox::new();
    let local = sandbox.root.join("local");
    let shared = sandbox.root.join("shared");
    for dir in [&local, &shared] {
        fs::create_dir_all(dir).unwrap();
        init_git(&sandbox, dir);
    }
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[projects.local]\npath = '{local}'\nshort = \"lo\"\n\n[projects.local.chains]\nbuilder = [\"test-seat\"]\n\n[projects.shared]\npath = '{shared}'\nshort = \"sh\"\n\n[projects.shared.chains]\nbuilder = [\"test-seat\"]\n",
        local = local.display(),
        shared = shared.display(),
    ));
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();

    let state_dir = sandbox.root.join("runtime");
    enqueue_waiting_ticket(&state_dir, "20261209-builder-local01", "local");
    enqueue_waiting_ticket(&state_dir, "20261209-builder-shared01", "shared");
    let telemetry = queue_store::telemetry_path(&state_dir);
    fs::write(
        &telemetry,
        concat!(
            r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"20261209-builder-local01","project":"local","event":"enqueue","wait_seconds":0,"reason":null}"#,
            "\n",
        ),
    )
    .unwrap();
    let telemetry_before = fs::read(&telemetry).unwrap();

    let preview = mv_in(
        &sandbox,
        &local,
        &["projects", "rename", "local", "renamed", "--dry-run"],
    );
    assert_code(&preview, 0);
    let text = stdout(&preview);
    assert!(
        text.contains("1 waiting ticket") && text.contains("local -> renamed"),
        "{text}"
    );
    assert_eq!(fs::read(&telemetry).unwrap(), telemetry_before);

    let applied = mv_in(
        &sandbox,
        &local,
        &["projects", "rename", "local", "renamed"],
    );
    assert_code(&applied, 0);
    let snap = QueueStore::new(&state_dir).snapshot().unwrap();
    let by_id: BTreeMap<_, _> = snap
        .waiting
        .iter()
        .map(|entry| (entry.ticket.task_id.as_str(), entry.ticket.project.as_str()))
        .collect();
    assert_eq!(by_id["20261209-builder-local01"], "renamed");
    assert_eq!(by_id["20261209-builder-shared01"], "shared");
    assert_eq!(fs::read(&telemetry).unwrap(), telemetry_before);
}
