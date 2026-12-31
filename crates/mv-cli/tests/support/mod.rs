use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

#[path = "../../../../tests/support/manifest_dir.rs"]
mod manifest_dir_helper;

pub fn manifest_dir() -> PathBuf {
    manifest_dir_helper::resolve(env!("CARGO_MANIFEST_DIR"))
}

// Cargo does not refresh another package's executable for `cargo test -p
// mv-cli`. Build the repository's fake once, using Cargo's artifact path rather
// than assuming target/debug (custom target directories are supported).
fn fake_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let mut build = Command::new(env!("CARGO"));
        if let Some(rustc) = nested_build_rustc() {
            build.env("RUSTC", rustc);
        }
        let output = build
            .args([
                "build",
                "-p",
                "mv-herdr",
                "--bin",
                "fake-herdr",
                "--locked",
                "--message-format=json",
            ])
            .current_dir(manifest_dir().join("../.."))
            .output()
            .expect("build repository fake-herdr");
        assert_code(&output, 0);
        let path = stdout(&output)
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("Cargo's JSON"))
            .filter(|message| {
                message["reason"] == "compiler-artifact"
                    && message["target"]["name"] == "fake-herdr"
            })
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .expect("Cargo names the fake-herdr it built");
        assert!(
            path.is_file(),
            "fake-herdr must exist; never use real Herdr"
        );
        path
    })
}

/// Puts a program called `name` into `folder`, which answers each call by
/// `rules`: the `rules` key of `fake-herdr/rules.rs`, which says what a rule can
/// hold. It is the repository's fake under another name, so it runs on every
/// system, where a shell script would not. A second call with the same name
/// changes the answers only.
///
/// `name` is never `herdr`: with `MV_TEST_FORBID_REAL_HERDR` set, Windows
/// refuses that name in any folder.
pub fn stand_in(folder: &Path, name: &str, rules: serde_json::Value) -> PathBuf {
    logging_stand_in(folder, name, None, rules)
}

/// [`stand_in`] which also adds a line for each call to `log`: its arguments,
/// with a space between them.
pub fn logging_stand_in(
    folder: &Path,
    name: &str,
    log: Option<&Path>,
    rules: serde_json::Value,
) -> PathBuf {
    assert!(!name.contains('.'), "the answers are found by the name");
    let program = folder.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let mut answers = serde_json::json!({ "rules": rules });
    if let Some(log) = log {
        answers["log"] = serde_json::json!(log);
    }
    fs::write(
        program.with_extension("runner.json"),
        serde_json::to_vec(&answers).unwrap(),
    )
    .unwrap();
    // Never written over: it can be a second name of the repository's fake.
    if !program.exists() {
        // No file is written on Unix, so none is "busy" there when it starts.
        // Windows would not delete the second name of a program that runs.
        if cfg!(windows) || fs::hard_link(fake_binary(), &program).is_err() {
            fs::copy(fake_binary(), &program).unwrap();
        }
    }
    program
}

// Card 20261219-b-08bc38: `env!("CARGO")` is the toolchain's own cargo, not
// the rustup proxy, so the nested build does not get the `RUSTUP_TOOLCHAIN`
// that the proxy exports. When this test binary was not started by a
// proxied cargo (run directly, or by a launcher that bypasses the proxy),
// that variable is absent. Cargo then calls the `rustc` proxy once per unit,
// and rustup resolves the toolchain from that unit's cwd: workspace crates
// get the `rust-toolchain.toml` pin, but registry crates compile from their
// own package root and get the rustup default. Those foreign-rustc rlibs are
// fingerprinted as the pin, so this build and every later one in the same
// build-dir fail with E0514. Use the rustc that sits beside this cargo, which
// is the compiler that built this test. An explicitly set `RUSTC` is
// inherited unchanged, because the outer build used it too.
fn nested_build_rustc() -> Option<PathBuf> {
    if std::env::var_os("RUSTC").is_some() {
        return None;
    }
    let rustc =
        Path::new(env!("CARGO")).with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    rustc.is_file().then_some(rustc)
}

/// Kills and waits on the wrapped child when dropped without having been
/// consumed, so a failed `assert!` between spawning a background process and
/// its final `wait` never leaves it running. Call
/// [`KillOnDrop::wait_with_output`] on the normal, non-panicking path — it
/// takes the child out before `Drop` runs, so the kill-on-drop is purely a
/// panic-path safety net, not a double `wait`.
pub struct KillOnDrop(Option<Child>);

impl KillOnDrop {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0
            .take()
            .expect("child not already taken")
            .wait_with_output()
    }

    /// Whether the child has already exited, without waiting for it.
    pub fn has_exited(&mut self) -> bool {
        self.0
            .as_mut()
            .expect("child not already taken")
            .try_wait()
            .expect("poll background child")
            .is_some()
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A hang guard, not a property under test: how long a test waits for an
/// event (a marker file, a background exit) before failing with a message
/// naming what never happened. Generous on purpose — prepare alone has been
/// seen to take ~50s at host load ~60 (card `20261123-b-d8749d`) — so load
/// can never run it out on correct code; it exists only so a regression that
/// never produces the event fails instead of hanging the suite.
pub const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(600);

/// See [`Sandbox::dispatch_background_with_slow_pane_layout`].
pub struct SlowPaneLayoutDispatch {
    child: KillOnDrop,
    layout_started: PathBuf,
    layout_release: PathBuf,
}

impl SlowPaneLayoutDispatch {
    /// Blocks until the fake Herdr is provably parked inside the first
    /// `pane layout` call (its `layout_started` marker exists), so whatever
    /// the test does next happens while dispatch cannot get past that call.
    /// Fails at once with dispatch's own output if dispatch exits before
    /// ever reaching it, and only after [`HANG_GUARD`] if it neither parks
    /// nor exits.
    pub fn wait_until_pane_layout_parked(&mut self) {
        let guard = std::time::Instant::now() + HANG_GUARD;
        while !self.layout_started.exists() {
            if self.child.has_exited() {
                let output = KillOnDrop(self.child.0.take()).wait_with_output().unwrap();
                panic!(
                    "dispatch exited before reaching the parked pane layout call\n\
                     stdout:\n{}\nstderr:\n{}",
                    stdout(&output),
                    stderr(&output)
                );
            }
            assert!(
                std::time::Instant::now() < guard,
                "hang guard: dispatch neither reached the pane layout call nor exited \
                 within {HANG_GUARD:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Lets the parked `pane layout` call proceed. Call this only after
    /// observing whatever the test needed to observe while it was parked —
    /// releasing is the test's decision, never a timeout's.
    pub fn release_pane_layout(&self) {
        fs::write(&self.layout_release, b"").unwrap();
    }

    /// Waits for dispatch to exit — call [`Self::release_pane_layout`] first.
    pub fn wait_with_output(mut self) -> Output {
        KillOnDrop(self.child.0.take())
            .wait_with_output()
            .expect("dispatch must exit")
    }
}

impl Drop for SlowPaneLayoutDispatch {
    /// On a panic path the parked wrapper would otherwise wait for a release
    /// that never comes; release it before `child`'s own drop kills dispatch.
    fn drop(&mut self) {
        let _ = fs::write(&self.layout_release, b"");
    }
}

/// See [`Sandbox::start_background_with_slow_workspace_create`].
pub struct SlowWorkspaceCreateStart {
    child: KillOnDrop,
    create_started: PathBuf,
    create_release: PathBuf,
}

impl SlowWorkspaceCreateStart {
    /// Blocks until the fake Herdr is parked inside `workspace create`.
    pub fn wait_until_workspace_create_parked(&mut self) {
        let guard = std::time::Instant::now() + HANG_GUARD;
        while !self.create_started.exists() {
            if self.child.has_exited() {
                let output = KillOnDrop(self.child.0.take()).wait_with_output().unwrap();
                panic!(
                    "start exited before reaching the parked workspace create call\n\
                     stdout:\n{}\nstderr:\n{}",
                    stdout(&output),
                    stderr(&output)
                );
            }
            assert!(
                std::time::Instant::now() < guard,
                "hang guard: start neither reached workspace create nor exited \
                 within {HANG_GUARD:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Lets the parked `workspace create` call proceed.
    pub fn release_workspace_create(&self) {
        fs::write(&self.create_release, b"").unwrap();
    }

    /// Waits for start to exit — call [`Self::release_workspace_create`] first.
    pub fn wait_with_output(mut self) -> Output {
        KillOnDrop(self.child.0.take())
            .wait_with_output()
            .expect("start must exit")
    }
}

impl Drop for SlowWorkspaceCreateStart {
    fn drop(&mut self) {
        let _ = fs::write(&self.create_release, b"");
    }
}

#[cfg(unix)]
fn fresh_root() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "mv-cli-integration-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).expect("create a fresh sandbox, never reuse one");
    root.canonicalize().unwrap()
}

/// Private, and without the `\\?\` that `canonicalize` adds: `git` does not
/// take it everywhere. [`Sandbox`] deletes it.
#[cfg(windows)]
fn fresh_root() -> PathBuf {
    mv_core::test_support::private_tempdir().keep()
}

pub struct Sandbox {
    pub root: PathBuf,
    pub project: PathBuf,
    pub recipient: PathBuf,
}

impl Sandbox {
    pub fn new() -> Self {
        let root = fresh_root();
        let sandbox = Self {
            project: root.join("project with spaces"),
            recipient: root.join("recipient"),
            root,
        };
        for directory in [
            "home",
            "config",
            "runtime",
            "codex-home",
            "tmp",
            "project with spaces",
            "recipient",
        ] {
            fs::create_dir(sandbox.root.join(directory)).unwrap();
            // Each folder private by itself, like one that the program made.
            #[cfg(windows)]
            mv_core::private::restrict_dir(&sandbox.root.join(directory)).unwrap();
        }
        // Card 20261206-b-a039fb: disable Git auto-maintenance and auto-gc in
        // the sandbox global config so fixture commits (and later Git writes)
        // never spawn detached `git maintenance run --auto --quiet --detach`
        // children that race `Sandbox::snapshot()`.
        fs::write(
            sandbox.root.join("home/.gitconfig"),
            "[maintenance]\n\tauto = false\n[gc]\n\tauto = 0\n",
        )
        .unwrap();
        for project in [&sandbox.project, &sandbox.recipient] {
            let mut git = sandbox.command("git");
            git.current_dir(project).args(["init", "-q", "-b", "main"]);
            assert_code(&git.output().unwrap(), 0);
            fs::write(project.join("README.md"), "CLI integration fixture\n").unwrap();
            let mut git = sandbox.command("git");
            git.current_dir(project).args(["add", "README.md"]);
            assert_code(&git.output().unwrap(), 0);
            let mut git = sandbox.command("git");
            git.current_dir(project).args([
                "-c",
                "user.name=Integration Test",
                "-c",
                "user.email=integration@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit",
                "-qm",
                "fixture",
            ]);
            assert_code(&git.output().unwrap(), 0);
        }
        let config = format!(
            r#"[accounts.test-seat]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:integration"

[projects.sandbox]
path = '{project}'

[projects.sandbox.chains]
scout = ["test-seat"]
builder = ["test-seat"]

[projects.recipient]
path = '{recipient}'

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "queue"
skills = []

[roles.scout.models]
codex = "gpt-test"

[roles.builder]
write_scope = "declared"
effort = "low"
on_exhausted = "queue"
skills = []

[roles.builder.models]
codex = "gpt-test"

[activity.pairs]
sandbox = ["recipient"]
recipient = ["sandbox"]
"#,
            codex_home = sandbox.root.join("codex-home").display(),
            project = sandbox.project.display(),
            recipient = sandbox.recipient.display(),
        );
        fs::write(sandbox.root.join("config/config.toml"), config).unwrap();
        // Also isolate the legacy default for a future default-config caller.
        fs::create_dir_all(sandbox.root.join("home/.config/multiverse")).unwrap();
        fs::copy(
            sandbox.root.join("config/config.toml"),
            sandbox.root.join("home/.config/multiverse/config.toml"),
        )
        .unwrap();
        // Schema validation runs in the child with this sandbox's state folder.
        assert_code(&sandbox.cli(&["projects"]), 0);
        sandbox
    }

    pub fn command(&self, executable: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(executable);
        // Retain only executable lookup. Inherited pane/task, auth, config,
        // socket and Git variables must never connect this fixture to a fleet.
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .current_dir(&self.project)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_CONFIG_HOME", self.root.join("home/.config"))
            .env("XDG_STATE_HOME", self.root.join("runtime"))
            .env("HERDR_PLUGIN_CONFIG_DIR", self.root.join("config"))
            .env("HERDR_PLUGIN_STATE_DIR", self.root.join("runtime"))
            .env("MULTIVERSE_CONFIG", self.root.join("config/config.toml"))
            .env("MULTIVERSE_STATE_DIR", self.root.join("runtime"))
            .env("MULTIVERSE_ALLOW_TEMP_PROJECTS", "1")
            .env("HERDR_BIN_PATH", fake_binary())
            .env("MV_FAKE_HERDR_STATE", self.root.join("fake-herdr.json"))
            .env("HERDR_PANE_ID", "w52:p1")
            .env("CODEX_HOME", self.root.join("codex-home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.root.join("home/.gitconfig"))
            // Card 20261124-b-831813: never the host's own `lsof`/`ps` cwd
            // probe, which timed out under full-suite load and kept lanes
            // `prune` was expected to remove. No test here holds a lane.
            .env(mv_state::worktrees::CWD_PROBE_OVERRIDE_ENV, "none");
        // What a program needs to start at all, and the sandbox under the
        // names that Windows has for a home and a temporary folder.
        keep_system_environment(&mut command);
        if cfg!(windows) {
            command
                .env("USERPROFILE", self.root.join("home"))
                .env("TEMP", self.root.join("tmp"))
                .env("TMP", self.root.join("tmp"));
        }
        command
    }

    pub fn cli(&self, args: &[&str]) -> Output {
        self.cli_in(&self.project, args)
    }

    pub fn cli_in(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_multiverse"))
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("run built multiverse binary")
    }

    /// Like [`Sandbox::cli`], but with `PATH` replaced by an empty
    /// directory so a test can force "the notify hook (`curl`) is not on
    /// PATH" without touching the host's real `curl` (card
    /// `20261115-b-51cb75`). Windows looks in its system folder before
    /// `PATH`, so a curl is found there all the same. It gets the address of a
    /// port that nothing listens on, and ends with a connection failure like
    /// the stand-in, without leaving this host.
    pub fn cli_without_curl(&self, args: &[&str]) -> Output {
        let empty_path = self.root.join("no-curl-path");
        fs::create_dir_all(&empty_path).unwrap();
        #[cfg(windows)]
        stand_in(&empty_path, "curl", serde_json::json!([{ "code": 7 }]));
        self.command(env!("CARGO_BIN_EXE_multiverse"))
            .current_dir(&self.project)
            .env("PATH", &empty_path)
            .env("MULTIVERSE_NTFY_URL", "http://127.0.0.1:1")
            .args(args)
            .output()
            .expect("run built multiverse binary")
    }

    pub fn herdr(&self, args: &[&str]) -> Output {
        let output = self
            .command(fake_binary())
            .args(args)
            .output()
            .expect("run repository fake-herdr only");
        assert_code(&output, 0);
        output
    }

    pub fn dispatch(&self, task: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            "dispatch",
            self.project.to_str().unwrap(),
            task,
            "--role",
            "scout",
            "--timeout",
            "5",
        ];
        args.extend_from_slice(extra);
        self.cli(&args)
    }

    /// What `dispatch` of a scout leaves behind once its agent is done, for
    /// tests of the commands that look at it: Windows refuses `dispatch`
    /// itself. The agent is still in its pane, whose id is returned.
    #[cfg(windows)]
    pub fn seed_finished_scout(&self) -> String {
        const AGENT: &str = "sandbox-scou-te";
        let reply = self.herdr(&[
            "workspace",
            "create",
            "--label",
            "sandbox",
            "--cwd",
            self.project.to_str().unwrap(),
        ]);
        let reply: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
        let pane = reply["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.herdr(&["agent", "start", AGENT, "--pane", &pane, "--kind", "codex"]);
        let now = mv_core::time::now_stamp();
        let task = format!("{}-scout-abcdef", now[..10].replace('-', ""));
        let state = self.project.join(".multiverse");
        let directory = state.join("tasks").join(&task);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            state.join("routing.log"),
            format!(
                "{now}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=scout\taccount=test-seat\tpool=codex:integration\toutcome=chain-primary\tagent={AGENT}\n\
                 {now}\tevent=started\ttask={task}\tpane={pane}\n"
            ),
        )
        .unwrap();
        let brief = directory.join("brief.md");
        fs::write(&brief, "# Scout task\n").unwrap();
        // The fake writes the result and the status beside the brief.
        let prompt = format!("Read `{}`", brief.display());
        self.herdr(&["agent", "prompt", AGENT, &prompt]);
        pane
    }

    /// Spawns `dispatch` in the background against a `HERDR_BIN_PATH`
    /// wrapper that parks on the very first `pane layout` call — the
    /// earliest Herdr round trip dispatch makes once pane placement starts —
    /// then execs the repository's real `fake-herdr` for every call,
    /// including that one, so the dispatch itself still completes normally.
    /// The park is an event handshake, not a sleep and not a deadline: the
    /// wrapper drops a `layout_started` marker the instant it parks
    /// ([`SlowPaneLayoutDispatch::wait_until_pane_layout_parked`] waits for
    /// it), then stays parked for as long as it takes until the test writes
    /// the release marker ([`SlowPaneLayoutDispatch::release_pane_layout`]).
    /// Anything the test runs in between therefore runs while dispatch is
    /// provably inside that Herdr call, however slow the host is — e.g. a
    /// concurrent `activity send` into the same project, proving dispatch's
    /// own project lock (`routing.log.lock`) was not held across the call
    /// (cards `20261115-b-c8bcb5`, `20261123-b-d8749d`). The wrapper gives up
    /// (exit 1) only if the sandbox root disappears, so a panicked test
    /// cannot leave it polling forever.
    pub fn dispatch_background_with_slow_pane_layout(&self, task: &str) -> SlowPaneLayoutDispatch {
        let script_path = self.root.join("slow-herdr.sh");
        let layout_started = self.root.join("layout-started");
        let layout_release = self.root.join("layout-release");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nif [ \"$1\" = pane ] && [ \"$2\" = layout ]; then\n  : > \"{started}\"\n  while [ ! -f \"{release}\" ]; do\n    [ -d \"{root}\" ] || exit 1\n    sleep 0.1\n  done\nfi\nexec \"{real}\" \"$@\"\n",
                started = layout_started.display(),
                release = layout_release.display(),
                root = self.root.display(),
                real = fake_binary().display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let child = self
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("HERDR_BIN_PATH", &script_path)
            .args([
                "dispatch",
                self.project.to_str().unwrap(),
                task,
                "--role",
                "scout",
                "--timeout",
                "5",
                "--yes",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn background dispatch");
        SlowPaneLayoutDispatch {
            child: KillOnDrop::new(child),
            layout_started,
            layout_release,
        }
    }

    /// Spawns `start` in the background against a `HERDR_BIN_PATH` wrapper
    /// that parks on `workspace create` — the Herdr call that actually opens
    /// the project — then execs the repository's real `fake-herdr` so start
    /// still completes. Same event handshake as
    /// [`Self::dispatch_background_with_slow_pane_layout`]: the wrapper
    /// drops a marker when it parks and stays there until the test writes
    /// the release marker. Used to prove `start` holds `start.lock` across
    /// that call and does not hold `routing.log.lock` (card `20261212-b-8cb203`).
    pub fn start_background_with_slow_workspace_create(&self) -> SlowWorkspaceCreateStart {
        let script_path = self.root.join("slow-start-herdr.sh");
        let create_started = self.root.join("create-started");
        let create_release = self.root.join("create-release");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nif [ \"$1\" = workspace ] && [ \"$2\" = create ]; then\n  : > \"{started}\"\n  while [ ! -f \"{release}\" ]; do\n    [ -d \"{root}\" ] || exit 1\n    sleep 0.1\n  done\nfi\nexec \"{real}\" \"$@\"\n",
                started = create_started.display(),
                release = create_release.display(),
                root = self.root.display(),
                real = fake_binary().display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let child = self
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("HERDR_BIN_PATH", &script_path)
            .args(["start", "sandbox"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn background start");
        SlowWorkspaceCreateStart {
            child: KillOnDrop::new(child),
            create_started,
            create_release,
        }
    }

    pub fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn visit(root: &Path, path: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    files.insert(path.strip_prefix(root).unwrap().to_owned(), Vec::new());
                    visit(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_owned(),
                        fs::read(path).unwrap(),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        visit(&self.root, &self.root, &mut files);
        files
    }

    pub fn task_dirs(&self) -> Vec<PathBuf> {
        // Read-only roles dispatch directly in the project root.
        fs::read_dir(self.project.join(".multiverse/tasks"))
            .expect("dispatch must create a task directory")
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    pub fn seed_task(&self) -> &'static str {
        let task = "20250101-fixer-abcdef";
        let directory = self.project.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("brief.md"), "# Historical Fixer task\n").unwrap();
        fs::write(directory.join("status"), "done\n").unwrap();
        fs::write(
            directory.join("result.md"),
            "# Historical result\n\nVerified fixture.\n",
        )
        .unwrap();
        fs::write(
            self.project.join(".multiverse/routing.log"),
            format!(
                "2025-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=sandbox\trole=fixer\taccount=test-seat\tpool=codex:integration\toutcome=chain-primary\n\
                 2025-01-01T00:01:00+00:00\tevent=started\ttask={task}\tpane=w52:p100\n\
                 2025-01-01T00:02:00+00:00\tevent=result\ttask={task}\tstatus=done\tstate=done\trevisions=0\n"
            ),
        )
        .unwrap();
        task
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// For a command with a cleared environment: gives it back what every program
/// on Windows needs to start. Does nothing on Unix.
pub fn keep_system_environment(command: &mut Command) {
    if cfg!(windows) {
        for name in ["SYSTEMROOT", "COMSPEC", "PATHEXT"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    }
}

pub fn assert_code(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout")
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("UTF-8 stderr")
}

/// Proves `KillOnDrop` actually kills a still-running child when dropped
/// without `wait_with_output` ever being called — the panic path a failed
/// `assert!` would take. `drop` both kills and reaps the child before it
/// returns, so the pid is gone the moment `drop` does: one check, no
/// deadline. A drop that skipped the kill leaves `sleep 60` running, and one
/// that skipped the reap leaves a zombie `ps` still lists — both fail here.
// Unix only: `sleep` and `ps`.
#[cfg(unix)]
#[test]
fn kill_on_drop_kills_a_still_running_child() {
    let child = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn a long-running child to kill");
    let pid = child.id();
    drop(KillOnDrop::new(child));
    let alive = Command::new("ps")
        .args(["-p", &pid.to_string()])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    assert!(
        !alive,
        "child {pid} was still listed after KillOnDrop's drop returned"
    );
}
