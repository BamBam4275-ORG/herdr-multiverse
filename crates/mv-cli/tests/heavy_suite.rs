//! Broker fixtures use private target-directory trees and fake suites/Herdr.
//! No SSH, model session or operator config is exercised. The fake `codex`
//! worker and outside supervisor are siblings under a test operator process.
//! The operator runs `heavy suite-serve` outside the fake Codex ancestry.
//!
//! `MV_HEAVY_SUITE_FIXTURE_ROOT` relocates fixtures to a private 0700 root
//! when the Cargo target tree fails the production broker checks, and
//! `MV_REQUIRE_HEAVY_SUITE_INTEGRATION=1` fails instead of skipping. See
//! `docs/configuration.md`, "Running the heavy_suite integration tests".

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use mv_core::test_support::{private_dir_all, private_tempdir_in};
use mv_state::heavy_store::{self, TicketMeta};
use rustix::process::{kill_process, Pid, Signal};
use tempfile::TempDir;

#[allow(dead_code)]
mod support;

fn private_directory(path: &Path) {
    private_dir_all(path).unwrap();
}

/// Operator-supplied private directory for fixtures on hosts whose Cargo
/// target tree cannot pass the production broker location checks.
const FIXTURE_ROOT_ENV: &str = "MV_HEAVY_SUITE_FIXTURE_ROOT";
/// Turns every "integration unavailable" skip into a failing test.
const REQUIRE_ENV: &str = "MV_REQUIRE_HEAVY_SUITE_INTEGRATION";

/// Attempts (including the first) and the delay between them when a test
/// spawn fails with `ExecutableFileBusy`.
///
/// Parallel threads `fs::copy`/`fs::write` an executable and then `exec`
/// it. Another thread's `fork()` in that window inherits the still-open
/// write fd (CLOEXEC closes it only at that child's own exec), so Linux
/// `execve` of the just-written file returns ETXTBSY. macOS does not.
/// This is the same race `mv_herdr::run::spawn_with_retry` covers in
/// production; tests cannot use that helper because they spawn through
/// `std::process::Command` directly.
///
/// 50 × 10 ms = 500 ms. Linux clears the window as soon as the inheriting
/// child execs or exits — microseconds when idle, longer under load when
/// many children still hold inherited fds. Production uses 8 × 15 ms for a
/// live Herdr binary; this suite copies a large `multiverse` binary per
/// fixture and runs four threads, so the budget is larger, but still far
/// under `HANG_GUARD` and it does not widen any other timeout. Other I/O
/// errors return immediately.
const SPAWN_BUSY_ATTEMPTS: u32 = 50;
const SPAWN_BUSY_DELAY: Duration = Duration::from_millis(10);

/// Bounds one observation of a stuck fixture. No healthy outcome depends on
/// its length, only how long a broken run takes to report.
const HANG_GUARD: Duration = Duration::from_secs(60);
/// Bounds the re-executed parent processes. It covers several `HANG_GUARD`
/// observations, so the test reports a stuck step before its parent does.
const PARENT_GUARD: Duration = Duration::from_secs(300);

/// Retry `spawn` while it fails with `ExecutableFileBusy`, then return
/// the first success or the last error once the budget is spent.
fn spawn_with_busy_retry<T>(mut spawn: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for attempt in 1..=SPAWN_BUSY_ATTEMPTS {
        match spawn() {
            Ok(value) => return Ok(value),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt < SPAWN_BUSY_ATTEMPTS =>
            {
                std::thread::sleep(SPAWN_BUSY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("loop always returns on its last iteration")
}

fn command_output(command: &mut Command) -> Output {
    spawn_with_busy_retry(|| command.output()).unwrap()
}

fn command_spawn(command: &mut Command) -> Child {
    spawn_with_busy_retry(|| command.spawn()).unwrap()
}

/// An unsafe override fails loudly instead of skipping: the operator asked
/// for this location, so a silent fallback would hide the misconfiguration.
fn override_root() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os(FIXTURE_ROOT_ENV)?);
    assert!(
        root.is_absolute(),
        "{FIXTURE_ROOT_ENV}={} must be an absolute path",
        root.display()
    );
    let meta = fs::symlink_metadata(&root).unwrap_or_else(|error| {
        panic!(
            "{FIXTURE_ROOT_ENV}={} must be an existing directory: {error}",
            root.display()
        )
    });
    use std::os::unix::fs::MetadataExt;
    assert!(
        meta.is_dir(),
        "{FIXTURE_ROOT_ENV}={} must be a directory, not a symlink or file",
        root.display()
    );
    assert_eq!(
        meta.uid(),
        rustix::process::geteuid().as_raw(),
        "{FIXTURE_ROOT_ENV}={} must be owned by the user running the tests",
        root.display()
    );
    assert_eq!(
        meta.mode() & 0o777,
        0o700,
        "{FIXTURE_ROOT_ENV}={} must have mode 0700 (found {:o})",
        root.display(),
        meta.mode() & 0o777
    );
    Some(root)
}

fn target_temp() -> TempDir {
    let root = override_root().unwrap_or_else(|| {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        private_directory(&root);
        root
    });
    private_tempdir_in(root)
}

fn integration_required() -> bool {
    std::env::var_os(REQUIRE_ENV).is_some_and(|value| value == "1")
}

thread_local! {
    // libtest runs each test on its own named thread; report it once.
    static REPORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One visible outcome line per test. Written to the raw stderr handle so
/// libtest's output capture cannot hide a skip in an ordinary run.
fn report_integration(outcome: &str) {
    if REPORTED.with(|reported| reported.replace(true)) {
        return;
    }
    use std::io::Write;
    let thread = std::thread::current();
    let _ = writeln!(
        std::io::stderr(),
        "heavy-suite integration: {outcome} {}",
        thread.name().unwrap_or("<unnamed>")
    );
}

fn integration_unavailable(reason: String) -> bool {
    assert!(
        !integration_required(),
        "heavy-suite integration unavailable with {REQUIRE_ENV}=1: {reason}"
    );
    report_integration(&format!("skipped ({reason})"));
    false
}

fn binding_available(executable: &Path, config_path: &Path) -> bool {
    let config = mv_config::load::load_config(config_path).unwrap();
    if let Err(error) = mv_engine::codex_execpolicy::validate_broker_paths(executable, config_path)
    {
        return integration_unavailable(format!(
            "{error}; private fixture-root ancestors are required; set {FIXTURE_ROOT_ENV}"
        ));
    }
    match mv_engine::codex_execpolicy::validate_broker_locations(executable, config_path, &config) {
        Ok(()) => {
            report_integration("ran");
            true
        }
        Err(error) => {
            // Some shared build hosts cannot provide private target ancestors.
            // Do not bypass the production check or change those ancestors;
            // point FIXTURE_ROOT_ENV at a private directory instead.
            integration_unavailable(format!(
                "{error}; a private fixture root outside forbidden roots is required; set {FIXTURE_ROOT_ENV}"
            ))
        }
    }
}

/// Test-feature builds alone accept this fake service-manager query. It
/// models a correctly installed fixed host job: the invoking supervisor's PID,
/// its own program and argv, and the generated definition under `home`.
fn fake_service_query(path: &Path, home: &Path) {
    executable(path, &fake_service_job(home, "\"$1\"", "$*"));
}

/// Shell for a fake job whose program and argv are `program` and `argv`
/// (shell words, expanded after `set --` of the supervisor's own argv).
fn fake_service_job(home: &Path, program: &str, argv: &str) -> String {
    let own = "set -- $(/bin/ps -ww -o command= -p \"$PPID\")";
    if cfg!(target_os = "macos") {
        format!(
            "{own}\nprintf 'gui/1/com.multiverse.heavy-suite-serve = {{\\n\\tpath = %s\\n\\ttype = LaunchAgent\\n\\tstate = running\\n\\tprogram = %s\\n\\targuments = {{\\n' '{}/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist' {program}\nfor word in {argv}; do printf '\\t\\t%s\\n' \"$word\"; done\nprintf '\\t}}\\n\\tpid = %s\\n\\tresource coalition = {{\\n\\t\\tstate = active\\n\\t}}\\n}}\\n' \"$PPID\"\n",
            home.display()
        )
    } else {
        format!(
            "{own}\nprintf 'MainPID=%s\\nExecStart={{ path=%s ; argv[]=%s ; ignore_errors=no ; pid=%s }}\\nFragmentPath=%s\\n' \"$PPID\" {program} \"{argv}\" \"$PPID\" '{}/.config/systemd/user/multiverse-heavy-suite.service'\n",
            home.display()
        )
    }
}

#[test]
fn suite_operator_parent() {
    let Some(_) = std::env::var_os("MV_SUITE_BROKER") else {
        return;
    };
    let int = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let term = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, int.clone()).unwrap();
    signal_hook::flag::register(signal_hook::consts::SIGTERM, term.clone()).unwrap();
    let mut command = Command::new(std::env::var_os("MV_SUITE_CODEX").unwrap());
    command.args(["--exact", "suite_codex_parent", "--nocapture", "--quiet"]);
    // The harness has already printed its banner. Prefix a separator so the
    // outer fixture can discard harness output without altering broker bytes.
    use std::io::Write;
    std::io::stdout()
        .write_all(b"MV_BROKER_OUTPUT_BEGIN\n")
        .unwrap();
    std::io::stdout().flush().unwrap();
    let mut child = command_spawn(&mut command);
    let config = PathBuf::from(std::env::var_os("MV_SUITE_CONFIG").unwrap());
    let log = PathBuf::from(std::env::var_os("MV_SUITE_SERVE_LOG").unwrap());
    let serve = || {
        let stderr = fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let mut serve = Command::new(std::env::var_os("MV_SUITE_BROKER").unwrap());
        serve
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("MV_SUITE_SERVE_PATH").unwrap_or("/usr/bin:/bin".into()),
            )
            .env("HOME", std::env::var_os("MV_SUITE_SERVE_HOME").unwrap())
            .env("HERDR_BIN_PATH", "/dev/null")
            .env(
                "MV_TEST_SUITE_SERVICE_QUERY",
                std::env::var_os("MV_SUITE_SERVICE_QUERY").unwrap(),
            )
            .arg("--config")
            .arg(&config)
            .args(["heavy", "suite-serve"])
            // The fixture may itself live beneath a dispatched worktree.
            // Model the outside operator independently of that outer cwd.
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        command_spawn(&mut serve)
    };
    let mut server: Option<Child> = None;
    let serving = std::env::var_os("MV_SUITE_NO_SERVE").is_none();
    let mut next_serve = Instant::now();
    let deadline = Instant::now() + PARENT_GUARD;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            // The supervisor publishes only after releasing its slot.
            if let Some(mut server) = server.take() {
                while server.try_wait().unwrap().is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = server.kill();
                let _ = server.wait();
            }
            // Exit directly so the Rust harness emits no payload on the pipes.
            std::process::exit(status.code().unwrap_or(99));
        }
        let idle = match server.as_mut() {
            Some(server) => server.try_wait().unwrap().is_some(),
            None => true,
        };
        if serving && idle && Instant::now() >= next_serve {
            server = Some(serve());
            next_serve = Instant::now() + Duration::from_millis(50);
        }
        for (flag, signal) in [(&int, Signal::INT), (&term, Signal::TERM)] {
            if flag.swap(false, std::sync::atomic::Ordering::Relaxed) {
                kill_process(Pid::from_raw(child.id() as i32).unwrap(), signal).unwrap();
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(mut server) = server.take() {
                let _ = server.kill();
                let _ = server.wait();
            }
            panic!(
                "broker fixture exceeded hang guard; supervisor stderr={}",
                fs::read_to_string(&log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A worker ancestor stays at its own lane while its broker may change cwd.
#[test]
fn suite_codex_parent() {
    let Some(broker) = std::env::var_os("MV_SUITE_BROKER") else {
        return;
    };
    let int = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let term = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, int.clone()).unwrap();
    signal_hook::flag::register(signal_hook::consts::SIGTERM, term.clone()).unwrap();
    let mut command = Command::new(broker);
    command
        .arg("--config")
        .arg(std::env::var_os("MV_SUITE_CONFIG").unwrap());
    if std::env::var_os("MV_SUITE_REFUSE_SERVE").is_some() {
        command
            .args(["heavy", "suite-serve"])
            .env_remove("MULTIVERSE_TASK_ID")
            .env_remove("MV_SUITE_REFUSE_SERVE")
            .current_dir("/");
    } else {
        command.args(["heavy", "suite"]);
        if let Some(cwd) = std::env::var_os("MV_SUITE_BROKER_CWD") {
            command.current_dir(cwd);
        }
    }
    use std::io::Write;
    std::io::stdout()
        .write_all(b"MV_BROKER_OUTPUT_BEGIN\n")
        .unwrap();
    std::io::stdout().flush().unwrap();
    let mut child = command_spawn(&mut command);
    let deadline = Instant::now() + PARENT_GUARD;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            std::process::exit(status.code().unwrap_or(99));
        }
        for (flag, signal) in [(&int, Signal::INT), (&term, Signal::TERM)] {
            if flag.swap(false, std::sync::atomic::Ordering::Relaxed) {
                kill_process(Pid::from_raw(child.id() as i32).unwrap(), signal).unwrap();
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("worker fixture exceeded hang guard");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Keep this file's fixtures under Cargo's target tree without changing the
// shared Sandbox constructor used by unrelated integration tests.
fn target_sandbox() -> Option<support::Sandbox> {
    let root = target_temp().keep();
    let sandbox = support::Sandbox {
        project: root.join("project with spaces"),
        recipient: root.join("recipient"),
        root,
    };
    for dir in [
        "home",
        "config",
        "runtime",
        "codex-home",
        "tmp",
        "project with spaces",
        "recipient",
    ] {
        private_directory(&sandbox.root.join(dir));
    }
    fs::write(
        sandbox.root.join("home/.gitconfig"),
        "[maintenance]\n auto = false\n[gc]\n auto = 0\n",
    )
    .unwrap();
    fs::write(
        sandbox.root.join("config/config.toml"),
        format!(
            r#"
[accounts.test-seat]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = {codex:?}
pool = "codex:integration"
[projects.sandbox]
path = {project:?}
[projects.sandbox.chains]
scout = ["test-seat"]
builder = ["test-seat"]
[projects.recipient]
path = {recipient:?}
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
            codex = sandbox.root.join("codex-home"),
            project = sandbox.project,
            recipient = sandbox.recipient
        ),
    )
    .unwrap();
    fs::set_permissions(
        sandbox.root.join("config/config.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let exe = copy_dispatch_binary(&sandbox);
    if !binding_available(&exe, &sandbox.root.join("config/config.toml")) {
        return None;
    }
    for project in [&sandbox.project, &sandbox.recipient] {
        support::assert_code(
            &sandbox
                .command("git")
                .current_dir(project)
                .args(["init", "-q", "-b", "main"])
                .output()
                .unwrap(),
            0,
        );
        fs::write(project.join("README.md"), "CLI integration fixture\n").unwrap();
        support::assert_code(
            &sandbox
                .command("git")
                .current_dir(project)
                .args(["add", "README.md"])
                .output()
                .unwrap(),
            0,
        );
        support::assert_code(
            &sandbox
                .command("git")
                .current_dir(project)
                .args([
                    "-c",
                    "user.name=Integration Test",
                    "-c",
                    "user.email=integration@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ])
                .output()
                .unwrap(),
            0,
        );
    }
    private_directory(&sandbox.root.join("home/.config/multiverse"));
    fs::copy(
        sandbox.root.join("config/config.toml"),
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    Some(sandbox)
}

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Option<Self> {
        if !cfg!(feature = "test-heavy-suite") {
            integration_unavailable(
                "positive supervisor fixtures require --features test-heavy-suite".into(),
            );
            return None;
        }
        let fixture = Self(target_temp());
        for dir in ["home", "config", "state", "codex", "main", "hostile-path"] {
            private_directory(&fixture.path(dir));
        }
        fake_service_query(&fixture.path("service-query"), &fixture.path("home"));
        executable(&fixture.path("fake-herdr"), "exit 99");
        executable(
            &fixture.path("fake-codex"),
            "printf '%s\\n' '{\"decision\":\"allow\"}'",
        );
        fs::copy(env!("CARGO_BIN_EXE_multiverse"), fixture.path("multiverse")).unwrap();
        fs::set_permissions(
            fixture.path("multiverse"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::copy(
            std::env::current_exe().unwrap(),
            fixture.path("codex-parent"),
        )
        .unwrap();
        private_directory(&fixture.path("parent"));
        fs::rename(fixture.path("codex-parent"), fixture.path("parent/codex")).unwrap();
        fs::set_permissions(
            fixture.path("parent/codex"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fixture.config("", "suite.sh");
        fs::set_permissions(
            fixture.path("config/config.toml"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        fixture.script("printf 'main\\n' > \"$MULTIVERSE_HEAVY_MAIN_ROOT/ran\"");
        fixture.git(&["init", "-q", "-b", "main"]);
        fixture.git(&["commit", "-q", "--allow-empty", "-m", "fixture"]);
        if !binding_available(
            &fixture.path("multiverse"),
            &fixture.path("config/config.toml"),
        ) {
            return None;
        }
        Some(fixture)
    }
    fn path(&self, relative: &str) -> PathBuf {
        self.0.path().join(relative)
    }
    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.path("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Heavy Suite",
                "-c",
                "user.email=heavy-suite@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-C",
            ])
            .arg(self.path("main"))
            .args(args)
            .output()
            .unwrap();
        code(&output, 0);
    }
    fn config(&self, extra: &str, script: &str) {
        fs::write(self.path("config/config.toml"), format!(
            "[projects.fixture]\npath = {:?}\n[heavy]\nbuild_host = 'fixture-host'\nremote_slots = 1\nsuite_state_dir = {state:?}\n{wait}{extra}\n[heavy.suites.fixture]\nscript = {script:?}\n", self.path("main"), state = self.path("state"), wait = if extra.contains("default_wait") { "" } else { QUEUED_WAIT })).unwrap();
    }
    fn script(&self, body: &str) {
        executable(&self.path("main/suite.sh"), body);
    }
    fn command(&self, words: &[&str]) -> Command {
        self.command_with_binding(
            words,
            &self.path("multiverse"),
            &self.path("config/config.toml"),
        )
    }
    fn command_with_binding(&self, words: &[&str], executable: &Path, config: &Path) -> Command {
        let suite = words == ["heavy", "suite"];
        let mut command = if suite {
            let mut parent = Command::new(std::env::current_exe().unwrap());
            parent.args(["--exact", "suite_operator_parent", "--nocapture", "--quiet"]);
            parent
        } else {
            Command::new(executable)
        };
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.path("home"))
            .env("CODEX_HOME", self.path("codex"))
            .env("HERDR_BIN_PATH", self.path("fake-herdr"))
            .env("HERDR_PLUGIN_CONFIG_DIR", self.path("config"))
            .env("HERDR_PLUGIN_STATE_DIR", self.path("state"))
            .env("MULTIVERSE_STATE_DIR", self.path("state"))
            .env("MULTIVERSE_CONFIG", config)
            .env("MV_TEST_SUITE_SERVICE_QUERY", self.path("service-query"));
        if suite {
            command
                .env("MV_SUITE_BROKER", executable)
                .env("MV_SUITE_CODEX", self.path("parent/codex"))
                .env("MV_SUITE_CONFIG", config)
                .env("MV_SUITE_SERVE_HOME", self.path("home"))
                .env("MV_SUITE_SERVE_LOG", self.path("supervisor.log"))
                .env("MV_SUITE_SERVICE_QUERY", self.path("service-query"))
                .current_dir(self.lane("aaaaaa"));
        } else {
            command.arg("--config").arg(config).args(words).current_dir(
                if matches!(
                    words.get(1).copied(),
                    Some("suite-rule" | "suite-serve" | "suite-service")
                ) {
                    PathBuf::from("/")
                } else {
                    self.path("main")
                },
            );
        }
        command
    }
    fn suite(&self) -> Output {
        broker_output(command_output(&mut self.command(&["heavy", "suite"])))
    }
    fn spawn(&self) -> Running {
        Running::spawn(&mut self.command(&["heavy", "suite"]))
    }
    fn snapshot(&self) -> heavy_store::HeavySnapshot {
        heavy_store::snapshot(&self.path("state")).unwrap()
    }
    /// A registered worktree on `multiverse/<task>`, as dispatch creates.
    fn lane(&self, suffix: &str) -> PathBuf {
        let task = format!("20260101-builder-{suffix}");
        let path = self.path(&format!("main/.multiverse/worktrees/{task}"));
        if !path.exists() {
            self.git(&[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("multiverse/{task}"),
                path.to_str().unwrap(),
            ]);
        }
        path
    }
}

struct Running {
    child: Option<Child>,
    /// Stdout that `wait_for_line` has already read.
    seen: Vec<u8>,
}
impl Running {
    fn spawn(command: &mut Command) -> Self {
        Self {
            child: Some(command_spawn(
                command.stdout(Stdio::piped()).stderr(Stdio::piped()),
            )),
            seen: Vec::new(),
        }
    }
    fn pid(&self) -> Pid {
        Pid::from_raw(self.child.as_ref().unwrap().id() as i32).unwrap()
    }
    fn exited(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_some()
    }
    /// Block until the command prints `line`. A command that ends first
    /// closes the pipe, and `PARENT_GUARD` ends one that is stuck.
    #[track_caller]
    fn wait_for_line(&mut self, line: &str) {
        use std::io::Read;
        let line = format!("{line}\n");
        let stdout = self.child.as_mut().unwrap().stdout.as_mut().unwrap();
        let mut buffer = [0; 4096];
        while !self
            .seen
            .windows(line.len())
            .any(|bytes| bytes == line.as_bytes())
        {
            let count = stdout.read(&mut buffer).unwrap();
            assert!(count > 0, "stdout closed before {line:?}");
            self.seen.extend_from_slice(&buffer[..count]);
        }
    }
    #[track_caller]
    fn wait(&mut self) -> Output {
        until(|| self.exited());
        let mut output = self.child.take().unwrap().wait_with_output().unwrap();
        let mut stdout = std::mem::take(&mut self.seen);
        stdout.append(&mut output.stdout);
        output.stdout = stdout;
        broker_output(output)
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = kill_process(Pid::from_raw(child.id() as i32).unwrap(), Signal::TERM);
            let guard = Instant::now() + Duration::from_secs(10);
            while child.try_wait().ok().flatten().is_none() && Instant::now() < guard {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            // A failed step never reached `wait`, so report what it printed.
            if std::thread::panicking() {
                eprintln!(
                    "unfinished fixture command: stdout={}{} stderr={}",
                    String::from_utf8_lossy(&self.seen),
                    available(child.stdout.take()),
                    available(child.stderr.take())
                );
            }
        }
    }
}
/// What a pipe holds now. A surviving descendant can keep it open, so this
/// never waits for its end.
fn available(pipe: Option<impl std::io::Read + std::os::fd::AsFd>) -> String {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        if let Ok(flags) = fcntl_getfl(&pipe) {
            if fcntl_setfl(&pipe, flags | OFlags::NONBLOCK).is_ok() {
                let mut buffer = [0; 4096];
                while let Ok(count @ 1..) = pipe.read(&mut buffer) {
                    bytes.extend_from_slice(&buffer[..count]);
                }
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
/// A suite script that stopped its supervisor and recorded that pid here.
/// Dropping this resumes it, also when an assertion fails first.
struct Frozen(PathBuf);
impl Drop for Frozen {
    fn drop(&mut self) {
        let pid = fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .and_then(Pid::from_raw);
        if let Some(pid) = pid {
            let _ = kill_process(pid, Signal::CONT);
        }
    }
}
/// The fixture's `default_wait`. It bounds both the supervisor's pickup of a
/// request and the wait for a remote slot, so a short one lets a slow spawn
/// turn any expected exit code into an expiry. 30m is the production default
/// and exceeds `PARENT_GUARD`, so the guards bound a stuck waiter, not this.
const QUEUED_WAIT: &str = "default_wait = '30m'\n";
/// Only for a wait whose expiry is itself the measurement.
const EXPIRING_WAIT: &str = "default_wait = '1s'\n";

#[track_caller]
fn until(mut condition: impl FnMut() -> bool) {
    let guard = Instant::now() + HANG_GUARD;
    while !condition() {
        assert!(Instant::now() < guard, "fixture hang guard");
        std::thread::sleep(Duration::from_millis(20));
    }
}
/// Write an executable script. Production children exec these stubs without a
/// busy retry, so a child does the writing: this process never holds a write
/// fd that a parallel test's fork could inherit and turn into ETXTBSY.
fn executable(path: &Path, body: &str) {
    use std::io::Write;
    let mut writer = Command::new("/bin/sh")
        .env_clear()
        .args(["-c", "exec /bin/cat > \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success(), "{}", path.display());
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}
fn broker_output(mut output: Output) -> Output {
    let separator = b"MV_BROKER_OUTPUT_BEGIN\n";
    if let Some(index) = output
        .stdout
        .windows(separator.len())
        .rposition(|bytes| bytes == separator)
    {
        output.stdout.drain(..index + separator.len());
    }
    output
}
#[track_caller]
fn code(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
fn ticket() -> TicketMeta {
    TicketMeta {
        project: Some("fixture".into()),
        task_id: None,
        role: None,
        label: "fixture gate".into(),
        deadline: None,
    }
}

fn stub_ssh_g(fixture: &Fixture, host: &str, port: u16) -> PathBuf {
    let stub_bin = fixture.path("stub-bin");
    private_directory(&stub_bin);
    let ssh = stub_bin.join("ssh");
    executable(
        &ssh,
        &format!(
            "if [ \"$1\" = \"-G\" ]; then\n  printf '%s\\n' \"hostname {host}\" \"port {port}\"\n  exit 0\nfi\necho 'ssh session attempted' >&2\nexit 97"
        ),
    );
    stub_bin
}

/// A fake `ssh` that logs its arguments and answers with `load`'s content, or
/// fails like a dropped connection while that file does not exist.
fn stub_ssh_load(fixture: &Fixture) -> PathBuf {
    let stub_bin = fixture.path("stub-bin");
    private_directory(&stub_bin);
    let ssh = stub_bin.join("ssh");
    executable(
        &ssh,
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\ncat '{}' 2>/dev/null || exit 255",
            fixture.path("ssh-calls").display(),
            fixture.path("load").display()
        ),
    );
    stub_bin
}

fn set_load(fixture: &Fixture, load: &str) {
    fs::write(fixture.path("load.new"), load).unwrap();
    fs::rename(fixture.path("load.new"), fixture.path("load")).unwrap();
}

fn path_with_stub(stub_bin: &Path) -> String {
    format!("{stub}:/usr/bin:/bin", stub = stub_bin.display())
}

fn remote_pool_held(fixture: &Fixture) -> usize {
    fixture
        .snapshot()
        .pools
        .iter()
        .find(|pool| pool.pool == "remote")
        .map(|pool| pool.holders.len())
        .unwrap_or(0)
}

fn remote_pool_waiting(fixture: &Fixture) -> usize {
    fixture
        .snapshot()
        .pools
        .iter()
        .find(|pool| pool.pool == "remote")
        .map(|pool| pool.waiting.len())
        .unwrap_or(0)
}

#[test]
fn raw_argv_refuses_suffixes_reordering_repeated_config_and_alias_paths() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for suffix in [
        vec!["extra"],
        vec!["--"],
        vec!["--", "/bin/sh"],
        vec!["extra", "--help"],
        vec!["--", "--help"],
        vec!["--project", "fixture"],
        vec!["--config", "/missing/config.toml"],
    ] {
        let mut words = vec!["heavy", "suite"];
        words.extend(suffix);
        code(&command_output(&mut fixture.command(&words)), 2);
        assert!(!fixture.path("main/ran").exists());
        assert!(!fixture.path("config/heavy").exists());
    }
    // Help is the one accepted suffix: it prints usage and starts nothing.
    for flag in ["--help", "-h"] {
        let output = command_output(&mut fixture.command(&["heavy", "suite", flag]));
        code(&output, 0);
        let usage = String::from_utf8_lossy(&output.stdout);
        assert!(usage.contains("accepts no arguments"), "{usage}");
        // The feature is opt-in: help must say it is off until configured.
        assert!(
            usage.contains("off by default, opt-in only through a heavy.suites entry"),
            "{usage}"
        );
        assert!(!fixture.path("main/ran").exists());
        assert!(!fixture.path("config/heavy").exists());
    }
    // Config after the subcommand is valid for ordinary commands, never broker argv.
    let output = Command::new(
        Path::new(env!("CARGO_BIN_EXE_multiverse"))
            .canonicalize()
            .unwrap(),
    )
    .env_clear()
    .args(["heavy", "suite", "--config"])
    .arg(fixture.path("config/config.toml"))
    .current_dir(fixture.path("main"))
    .output()
    .unwrap();
    code(&output, 2);
    symlink(
        fixture.path("config/config.toml"),
        fixture.path("config/alias.toml"),
    )
    .unwrap();
    let output = Command::new(
        Path::new(env!("CARGO_BIN_EXE_multiverse"))
            .canonicalize()
            .unwrap(),
    )
    .env_clear()
    .arg("--config")
    .arg(fixture.path("config/alias.toml"))
    .args(["heavy", "suite"])
    .output()
    .unwrap();
    code(&output, 2);
    assert!(!fixture.path("config/heavy").exists());
}

#[test]
fn selects_main_script_and_ignores_hostile_environment() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let lane = fixture.lane("aaaaaa");
    executable(&lane.join("suite.sh"), "exit 97");
    fixture.script(r#"
[ "$PATH" = /usr/bin:/bin ] || exit 81
[ "$GIT_CONFIG_NOSYSTEM" = 1 ] && [ "$GIT_CONFIG_GLOBAL" = /dev/null ] || exit 88
[ "$HOME" != "$MULTIVERSE_HEAVY_LANE_ROOT/hostile-home" ] || exit 82
[ -z "${BASH_ENV-}${LD_PRELOAD-}${GIT_SSH_COMMAND-}${MULTIVERSE_CONFIG-}${MULTIVERSE_STATE_DIR-}${HERDR_BIN_PATH-}${CODEX_HOME-}" ] || exit 83
[ "$MULTIVERSE_HEAVY_HOST" = fixture-host ] || exit 84
[ "$MULTIVERSE_TASK_ID" = 20260101-builder-aaaaaa ] || exit 85
[ "$MULTIVERSE_HEAVY_LANE_ROOT" != "$MULTIVERSE_HEAVY_MAIN_ROOT" ] || exit 86
[ -n "$MULTIVERSE_HEAVY_JOB_ID" ] || exit 87
printf 'main\n' > "$MULTIVERSE_HEAVY_MAIN_ROOT/ran"
"#);
    let output = command_output(
        fixture
            .command(&["heavy", "suite"])
            .current_dir(&lane)
            .env("PATH", fixture.path("hostile-path"))
            .env("HOME", lane.join("hostile-home"))
            .env("MULTIVERSE_CONFIG", "/missing/hostile-config")
            .env("MULTIVERSE_STATE_DIR", fixture.path("hostile-state"))
            .env(
                "HERDR_PLUGIN_STATE_DIR",
                fixture.path("hostile-plugin-state"),
            )
            .env("BASH_ENV", "/missing/hostile-bash-env")
            .env("GIT_SSH_COMMAND", "exit 98"),
    );
    code(&output, 0);
    assert_eq!(
        fs::read_to_string(fixture.path("main/ran")).unwrap(),
        "main\n"
    );
    assert!(!fixture.path("hostile-state").exists());
    assert!(!fixture.path("hostile-plugin-state").exists());
    assert!(fixture.path("state/heavy").exists());
    assert!(!fixture.path("config/heavy").exists());
}

#[test]
fn unsafe_registrations_refuse_before_enqueue() {
    for kind in [
        "symlink",
        "directory-link",
        "directory",
        "fifo",
        "group-write",
        "world-write",
        "parent-write",
        "outside",
        "absolute",
    ] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let script = fixture.path("main/suite.sh");
        match kind {
            "symlink" => {
                fs::rename(&script, fixture.path("outside.sh")).unwrap();
                symlink(fixture.path("outside.sh"), &script).unwrap();
            }
            "directory-link" => {
                fs::create_dir(fixture.path("outside-dir")).unwrap();
                symlink(fixture.path("outside-dir"), fixture.path("main/link")).unwrap();
                fixture.config("", "link/suite.sh");
            }
            "directory" => {
                fs::remove_file(&script).unwrap();
                fs::create_dir(&script).unwrap();
            }
            "fifo" => {
                fs::remove_file(&script).unwrap();
                assert!(Command::new("/usr/bin/mkfifo")
                    .env_clear()
                    .arg("-m")
                    .arg("600")
                    .arg(&script)
                    .status()
                    .unwrap()
                    .success());
            }
            "group-write" => {
                fs::set_permissions(&script, fs::Permissions::from_mode(0o720)).unwrap()
            }
            "world-write" => {
                fs::set_permissions(&script, fs::Permissions::from_mode(0o702)).unwrap()
            }
            "parent-write" => {
                fs::set_permissions(fixture.path("main"), fs::Permissions::from_mode(0o770))
                    .unwrap()
            }
            "outside" => fixture.config("", "../outside.sh"),
            "absolute" => fixture.config("", "/outside.sh"),
            _ => unreachable!(),
        }
        code(&fixture.suite(), 3);
        assert!(
            !fixture.path("config/heavy").exists(),
            "{kind} enqueued in config"
        );
        assert!(
            !fixture.path("state/heavy").exists(),
            "{kind} enqueued in state"
        );
        assert!(!fixture.path("main/ran").exists());
    }
}

#[test]
fn swapping_script_path_while_queued_does_not_change_open_file() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.config(
        &format!("per_project_waiting = 2\n{QUEUED_WAIT}"),
        "suite.sh",
    );
    let mut gate =
        heavy_store::enqueue_capped(&fixture.path("state"), "remote", ticket(), 1, 2).unwrap();
    let slot = gate.try_admit(1).unwrap().unwrap();
    let mut running = fixture.spawn();
    until(|| {
        fixture
            .snapshot()
            .pools
            .iter()
            .any(|p| p.waiting.len() == 1)
    });
    fs::rename(
        fixture.path("main/suite.sh"),
        fixture.path("main/original.sh"),
    )
    .unwrap();
    fixture.script("exit 96");
    drop(slot);
    drop(gate);
    code(&running.wait(), 0);
    assert_eq!(
        fs::read_to_string(fixture.path("main/ran")).unwrap(),
        "main\n"
    );
}

#[test]
fn remote_queue_has_fifo_caps_default_wait_and_exit_passthrough() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    // default_wait expiry behind a held remote slot, with no --wait surface.
    // The same setting bounds the pickup. Shorten it only once the broker has
    // read its config and filed, so the slot wait is the one that expires.
    fixture.config("per_project_waiting = 2", "suite.sh");
    let mut gate =
        heavy_store::enqueue_capped(&fixture.path("state"), "remote", ticket(), 1, 2).unwrap();
    let slot = gate.try_admit(1).unwrap().unwrap();
    let mut expiring = Running::spawn(
        fixture
            .command(&["heavy", "suite"])
            .env("MV_SUITE_NO_SERVE", "1"),
    );
    let request = fixture
        .lane("aaaaaa")
        .join(".multiverse/heavy-suite/request");
    until(|| request.exists());
    fixture.config(
        &format!("per_project_waiting = 2\n{EXPIRING_WAIT}"),
        "suite.sh",
    );
    let started = Instant::now();
    code(&serve(&fixture), 0);
    let expired = expiring.wait();
    code(&expired, 1);
    let stderr = String::from_utf8_lossy(&expired.stderr);
    assert!(
        stderr.contains("holder fixture gate")
            && stderr.contains("timed out after 1s waiting for remote slot"),
        "{stderr}"
    );
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(remote_pool_waiting(&fixture), 0);
    drop(slot);
    drop(gate);
    assert!(!fixture.path("main/ran").exists());
    fixture.config("per_project_waiting = 2", "suite.sh");
    for exit in [0, 7, 42] {
        fixture.script(&format!("exit {exit}"));
        code(&fixture.suite(), exit);
    }
    // FIFO and the held/waiting cap with two separately attributed lanes and
    // a held remote slot. The waiters' expiry is not under test here.
    fixture.config(
        &format!("per_project_waiting = 2\n{QUEUED_WAIT}"),
        "suite.sh",
    );
    fixture
        .script("printf '%s\\n' \"$MULTIVERSE_TASK_ID\" >> \"$MULTIVERSE_HEAVY_MAIN_ROOT/order\"");
    let mut gate =
        heavy_store::enqueue_capped(&fixture.path("state"), "remote", ticket(), 1, 2).unwrap();
    let slot = gate.try_admit(1).unwrap().unwrap();
    let mut first = Running::spawn(
        fixture
            .command(&["heavy", "suite"])
            .current_dir(fixture.lane("aaaaaa")),
    );
    until(|| {
        fixture
            .snapshot()
            .pools
            .iter()
            .any(|p| p.waiting.len() == 1)
    });
    let mut second = Running::spawn(
        fixture
            .command(&["heavy", "suite"])
            .current_dir(fixture.lane("bbbbbb")),
    );
    until(|| {
        fixture
            .snapshot()
            .pools
            .iter()
            .any(|p| p.waiting.len() == 2)
    });
    let capped = broker_output(command_output(
        fixture
            .command(&["heavy", "suite"])
            .current_dir(fixture.lane("cccccc")),
    ));
    code(&capped, 1); // held/waiting cap
    assert!(
        String::from_utf8_lossy(&capped.stderr)
            .contains("busy: held 1/1, waiting 2/2 (per-project cap)"),
        "{}",
        String::from_utf8_lossy(&capped.stderr)
    );
    assert_eq!(remote_pool_waiting(&fixture), 2);
    drop(slot);
    drop(gate);
    code(&first.wait(), 0);
    code(&second.wait(), 0);
    assert_eq!(
        fs::read_to_string(fixture.path("main/order")).unwrap(),
        "20260101-builder-aaaaaa\n20260101-builder-bbbbbb\n"
    );
}

#[test]
fn forwards_both_signals_and_releases_remote_slot() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for (signal, exit) in [(Signal::INT, 130), (Signal::TERM, 143)] {
        fixture.script(
            "printf 'ready\\n' > \"$MULTIVERSE_HEAVY_MAIN_ROOT/ready\"; exec /bin/sleep 600",
        );
        let mut running = fixture.spawn();
        until(|| fixture.path("main/ready").exists());
        kill_process(running.pid(), signal).unwrap();
        code(&running.wait(), exit);
        assert!(fixture
            .snapshot()
            .pools
            .iter()
            .all(|p| p.holders.is_empty() && p.waiting.is_empty()));
        fs::remove_file(fixture.path("main/ready")).unwrap();
    }
}

// Moving the lane remote-run guard into the shared suite path must fail:
// registered suites remain available when ad-hoc remote lane runs are refused.
#[test]
fn lane_remote_refuse_leaves_the_registered_suite_available() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.config("lane_remote = 'refuse'\n", "suite.sh");
    fixture.script("printf suite-output; exit 7");
    let output = fixture.suite();
    code(&output, 7);
    assert_eq!(output.stdout, b"suite-output");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("lane_remote"));
}

#[test]
fn remote_max_runtime_kills_the_suite_releases_the_slot_and_names_the_bound() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let bounded = format!("remote_max_runtime = '1s'\n{QUEUED_WAIT}per_project_waiting = 2\n");
    fixture.config(&bounded, "suite.sh");
    // The holder stops its supervisor before anything else, so the bound
    // cannot be enforced until every observation of the held slot is made.
    fixture.script(
        r#"
if [ -f "$MULTIVERSE_HEAVY_MAIN_ROOT/admit-next" ]; then
  printf 'admitted\n' > "$MULTIVERSE_HEAVY_MAIN_ROOT/admitted"
  exit 0
fi
trap '' TERM
printf '%s\n' "$PPID" > "$MULTIVERSE_HEAVY_MAIN_ROOT/supervisor"
kill -STOP "$PPID"
printf 'ready\n' > "$MULTIVERSE_HEAVY_MAIN_ROOT/ready"
exec /bin/sleep 600
"#,
    );
    let mut holder = fixture.spawn();
    let frozen = Frozen(fixture.path("main/supervisor"));
    until(|| fixture.path("main/ready").exists());
    assert_eq!(remote_pool_held(&fixture), 1);
    let status = command_output(&mut fixture.command(&["heavy", "status", "--json"]));
    code(&status, 0);
    let snapshot: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let remote = snapshot["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["pool"] == "remote")
        .expect("remote pool");
    let holder_json = &remote["holders"][0];
    assert_eq!(holder_json["remote_max_runtime_s"], 1);
    assert!(holder_json["over_bound"].as_bool().is_some());
    let text = command_output(&mut fixture.command(&["heavy", "status"]));
    code(&text, 0);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("/ 1s"), "{text}");
    fs::write(fixture.path("main/admit-next"), "").unwrap();
    // The waiter's own runtime is not under test, so its supervisor reads a
    // config without the bound. A queued waiter has finished reading it.
    fixture.config(
        &format!("{QUEUED_WAIT}per_project_waiting = 2\n"),
        "suite.sh",
    );
    let mut waiter = Running::spawn(
        fixture
            .command(&["heavy", "suite"])
            .current_dir(fixture.lane("bbbbbb")),
    );
    until(|| remote_pool_waiting(&fixture) == 1);
    fixture.config(&bounded, "suite.sh");
    until(|| {
        spawn_with_busy_retry(|| fixture.command(&["heavy", "status", "--json"]).output())
            .ok()
            .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
            .and_then(|snapshot| {
                snapshot["pools"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|pool| pool["pool"] == "remote")
            })
            .and_then(|pool| pool["holders"][0]["over_bound"].as_bool())
            == Some(true)
    });
    let over_text = command_output(&mut fixture.command(&["heavy", "status"]));
    code(&over_text, 0);
    let over_text = String::from_utf8(over_text.stdout).unwrap();
    assert!(over_text.contains("over bound"), "{over_text}");
    drop(frozen);
    let holder_output = holder.wait();
    code(&holder_output, 1);
    let stderr = String::from_utf8_lossy(&holder_output.stderr);
    assert!(
        stderr.contains("remote run exceeded remote_max_runtime 1s after") && stderr.contains("s"),
        "{stderr}"
    );
    code(&waiter.wait(), 0);
    assert_eq!(
        fs::read_to_string(fixture.path("main/admitted")).unwrap(),
        "admitted\n"
    );
    assert_eq!(remote_pool_held(&fixture), 0);
    assert_eq!(remote_pool_waiting(&fixture), 0);
}

#[test]
fn remote_probe_refuses_a_closed_port_without_taking_a_slot() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    // The local port of a live connection has no listener, so it refuses, and
    // no parallel test can be given it while the connection stays open.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connection = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let port = connection.local_addr().unwrap().port();
    fixture.config("remote_probe = true\n", "suite.sh");
    let stub = stub_ssh_g(&fixture, "127.0.0.1", port);
    let started = Instant::now();
    let output = command_output(
        fixture
            .command(&["heavy", "suite"])
            .env("MV_SUITE_SERVE_PATH", path_with_stub(&stub)),
    );
    let output = broker_output(output);
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("registered build host unreachable; no command was run")
            && !stderr.contains("fixture-host")
            && !stderr.contains("127.0.0.1")
            && !stderr.contains(&format!(":{port}")),
        "{stderr}"
    );
    assert!(!fixture.path("main/ran").exists());
    assert!(!fixture.path("state/heavy").exists());
    // Far below the 30m default_wait that a queued request would sit out.
    assert!(
        started.elapsed() < HANG_GUARD,
        "probe did not refuse fast: {:?}",
        started.elapsed()
    );
    drop(connection);
}

#[test]
fn a_loaded_build_host_holds_a_registered_suite_without_taking_a_slot() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.config(
        &format!("remote_max_load = 48\n{EXPIRING_WAIT}"),
        "suite.sh",
    );
    let stub = stub_ssh_load(&fixture);
    set_load(&fixture, "60.12 53.90 40.01 3/912 4242\n");
    let started = Instant::now();
    let output = command_output(
        fixture
            .command(&["heavy", "suite"])
            .env("MV_SUITE_SERVE_PATH", path_with_stub(&stub)),
    );
    let output = broker_output(output);
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timed out after 1s waiting for build host load")
            && stderr.contains("5-minute load 53.90, limit 48"),
        "{stderr}"
    );
    assert!(!fixture.path("main/ran").exists());
    assert_eq!(remote_pool_held(&fixture), 0);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "suite did not wait out default_wait: {:?}",
        started.elapsed()
    );
    let calls = fs::read_to_string(fixture.path("ssh-calls")).unwrap();
    assert!(
        calls
            .lines()
            .all(|call| call.contains("BatchMode=yes") && call.contains(" fixture-host ")),
        "{calls}"
    );

    set_load(&fixture, "9.00 12.00 30.00 1/900 4300\n");
    fixture.config("remote_max_load = 48\n", "suite.sh");
    let output = command_output(
        fixture
            .command(&["heavy", "suite"])
            .env("MV_SUITE_SERVE_PATH", path_with_stub(&stub)),
    );
    code(&broker_output(output), 0);
    assert_eq!(
        fs::read_to_string(fixture.path("main/ran")).unwrap(),
        "main\n"
    );
}

/// A suite that queued under `remote_slots = 1` must take a slot added by
/// raising the setting while the first slot stays held, with and without a
/// build host load limit.
#[test]
fn a_queued_suite_uses_slots_added_by_raising_capacity() {
    for load_limit in ["", "remote_max_load = 48\n"] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.config(&format!("per_project_held = 2\n{load_limit}"), "suite.sh");
        let stub = stub_ssh_load(&fixture);
        set_load(&fixture, "9.00 12.00 30.00 1/900 4300\n");
        let mut gate =
            heavy_store::enqueue_capped(&fixture.path("state"), "remote", ticket(), 2, 1).unwrap();
        let slot = gate.try_admit(1).unwrap().unwrap();
        let mut running = Running::spawn(
            fixture
                .command(&["heavy", "suite"])
                .env("MV_SUITE_SERVE_PATH", path_with_stub(&stub)),
        );
        // The supervisor writes this notice only after a refused poll, so the
        // suite has waited at capacity 1 before the setting changes.
        let dir = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
        until(|| {
            fs::read_to_string(dir.join("request")).is_ok_and(|id| {
                fs::read_to_string(dir.join(format!("{}.err", id.trim())))
                    .is_ok_and(|text| text.contains("waiting for remote slot"))
            })
        });
        assert_eq!(remote_pool_waiting(&fixture), 1);
        assert!(
            !fixture.path("main/ran").exists(),
            "suite started before capacity rose"
        );

        let config_path = fixture.path("config/config.toml");
        let text = fs::read_to_string(&config_path).unwrap();
        let raised = text.replace("remote_slots = 1", "remote_slots = 2");
        assert_ne!(text, raised, "fixture must contain remote_slots = 1");
        let staged = fixture.path("config/config.toml.new");
        fs::write(&staged, raised).unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&staged, &config_path).unwrap();

        code(&running.wait(), 0);
        assert!(fixture.path("main/ran").exists());
        // Only the load-limited path asks the build host for its load.
        assert_eq!(
            fixture.path("ssh-calls").exists(),
            !load_limit.is_empty(),
            "{load_limit:?}"
        );
        assert_eq!(remote_pool_held(&fixture), 1, "the first slot stays held");
        assert_eq!(remote_pool_waiting(&fixture), 0);
        drop(slot);
        drop(gate);
    }
}

#[test]
fn remote_probe_admits_a_listening_local_port() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fixture.config("remote_probe = true\n", "suite.sh");
    let stub = stub_ssh_g(&fixture, "127.0.0.1", port);
    let output = command_output(
        fixture
            .command(&["heavy", "suite"])
            .env("MV_SUITE_SERVE_PATH", path_with_stub(&stub)),
    );
    code(&broker_output(output), 0);
    assert_eq!(
        fs::read_to_string(fixture.path("main/ran")).unwrap(),
        "main\n"
    );
    drop(listener);
}

#[test]
fn rule_requires_both_switches_validates_and_refuses_conflicts_and_lanes() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let target = fixture.path("codex/rules/multiverse-heavy-suite.rules");
    for switches in [vec![], vec!["--install"], vec!["--yes"]] {
        let mut args = vec!["heavy", "suite-rule"];
        args.extend(switches);
        code(&command_output(&mut fixture.command(&args)), 0);
        assert!(!fixture.path("codex/rules").exists());
    }
    let install = || {
        command_output(
            fixture
                .command(&["heavy", "suite-rule", "--install", "--yes", "--codex-bin"])
                .arg(fixture.path("fake-codex")),
        )
    };
    executable(&fixture.path("fake-codex"), "exit 1");
    code(&install(), 1);
    assert!(!target.exists());
    executable(
        &fixture.path("fake-codex"),
        "printf '%s\\n' '{\"decision\":\"allow\"}'",
    );
    code(&install(), 0);
    let bytes = fs::read(&target).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    code(&install(), 0);
    assert_eq!(fs::read(&target).unwrap(), bytes);
    fs::write(&target, "# operator edited\n").unwrap();
    code(&install(), 1);
    assert_eq!(fs::read_to_string(&target).unwrap(), "# operator edited\n");
    fs::remove_file(&target).unwrap();
    code(
        &command_output(
            fixture
                .command(&["heavy", "suite-rule", "--install", "--yes"])
                .current_dir(fixture.lane("aaaaaa")),
        ),
        1,
    );
    code(
        &command_output(
            fixture
                .command(&["heavy", "suite-rule", "--install", "--yes"])
                .env("MULTIVERSE_TASK_ID", "fixture"),
        ),
        1,
    );
    assert!(!target.exists());
}

#[test]
fn dispatch_never_writes_rules_and_brief_only_offers_installed_broker() {
    for registered in [false, true] {
        for existing in [false, true] {
            let Some(sandbox) = target_sandbox() else {
                return;
            };
            let config = sandbox.root.join("config/config.toml");
            if registered {
                let mut text = fs::read_to_string(&config).unwrap();
                text.push_str("\n[heavy.suites.sandbox]\nscript = 'suite.sh'\n");
                fs::write(&config, text).unwrap();
            }
            let rules = sandbox.root.join("codex-home/rules");
            if existing {
                private_directory(&rules);
                fs::write(rules.join("operator.rules"), "# do not change\n").unwrap();
            }
            let before = sandbox.snapshot();
            let output = dispatch(&sandbox, "Inspect fixture");
            support::assert_code(&output, 0);
            let before_rules: Vec<_> = before
                .iter()
                .filter(|(p, _)| p.starts_with("codex-home/rules"))
                .collect();
            let after = sandbox.snapshot();
            let after_rules: Vec<_> = after
                .iter()
                .filter(|(p, _)| p.starts_with("codex-home/rules"))
                .collect();
            assert_eq!(before_rules, after_rules);
            assert_eq!(rules.exists(), existing);
            let briefs = sandbox
                .task_dirs()
                .into_iter()
                .map(|p| fs::read_to_string(p.join("brief.md")).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                briefs.contains("registered remote heavy suite as owed"),
                registered
            );
            assert_eq!(
                support::stderr(&output).contains("heavy suite-rule"),
                registered
            );
        }
    }
    let Some(sandbox) = target_sandbox() else {
        return;
    };
    let config = sandbox.root.join("config/config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("\n[heavy.suites.sandbox]\nscript = 'suite.sh'\n");
    fs::write(&config, text).unwrap();
    let installed = copy_dispatch_binary(&sandbox);
    let rule = mv_engine::codex_execpolicy::SuiteRule::new(
        &installed,
        &config,
        &sandbox.root.join("codex-home"),
    )
    .unwrap();
    private_directory(rule.target.parent().unwrap());
    fs::write(&rule.target, &rule.text).unwrap();
    fs::set_permissions(&rule.target, fs::Permissions::from_mode(0o600)).unwrap();
    let output = dispatch(&sandbox, "Inspect installed broker");
    support::assert_code(&output, 0);
    let briefs = sandbox
        .task_dirs()
        .into_iter()
        .map(|p| fs::read_to_string(p.join("brief.md")).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(briefs.contains(&rule.command()));
    assert!(!support::stderr(&output).contains("heavy suite-rule"));
    assert_eq!(fs::read_to_string(&rule.target).unwrap(), rule.text);
}

fn copy_dispatch_binary(sandbox: &support::Sandbox) -> PathBuf {
    let exe = sandbox.root.join("multiverse");
    if !exe.exists() {
        fs::copy(env!("CARGO_BIN_EXE_multiverse"), &exe).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    exe
}

fn dispatch(sandbox: &support::Sandbox, task: &str) -> Output {
    command_output(sandbox.command(copy_dispatch_binary(sandbox)).args([
        "dispatch",
        sandbox.project.to_str().unwrap(),
        task,
        "--role",
        "scout",
        "--timeout",
        "5",
        "--yes",
        "--wait",
    ]))
}

#[test]
fn missing_state_binding_refuses_without_creating_either_queue() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let path = fixture.path("config/config.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        text.lines()
            .filter(|line| !line.starts_with("suite_state_dir"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let output = fixture.suite();
    code(&output, 3);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "config error: heavy: suite requires [heavy] suite_state_dir; no command was run"
    );
    assert!(!fixture.path("state/heavy").exists());
    assert!(!fixture.path("config/heavy").exists());
    assert!(!fixture.path("main/ran").exists());
}

#[test]
fn rule_refuses_state_binding_that_differs_from_ordinary_commands() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let output = command_output(
        fixture
            .command(&["heavy", "suite-rule", "--install", "--yes"])
            .env("MULTIVERSE_STATE_DIR", fixture.path("other-state")),
    );
    code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("state directory ordinary commands currently resolve"));
    assert!(!fixture.path("codex/rules").exists());
}

#[test]
fn interpreter_allowlist_uses_open_descriptor_and_keeps_offset_zero() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for header in [
        "#!/bin/sh",
        "#!/bin/sh -eu",
        "#!/bin/bash",
        "#!/bin/bash -eu",
        "#!/usr/bin/env bash",
        "#!/usr/bin/env bash -eu",
    ] {
        fs::write(
            fixture.path("main/suite.sh"),
            format!(
                "{header}\ncase \"$0\" in /dev/fd/*) ;; *) exit 91;; esac\nprintf 'header-ok'\n"
            ),
        )
        .unwrap();
        let output = fixture.suite();
        code(&output, 0);
        assert_eq!(output.stdout, b"header-ok", "{header}");
    }
    for header in [
        "#!/usr/bin/python3",
        "#!/usr/bin/env sh",
        "#!/bin/sh -e -u",
        "#!/bin/sh --help",
        "#!/bin/sh -c",
        "#!/bin/sh -n",
        "#!/bin/sh -s",
        "#!/bin/sh\t-e",
        "#!/bin/sh -e;exit",
        "#!/bin/sh ",
        "no shebang",
    ] {
        fs::write(fixture.path("main/suite.sh"), format!("{header}\nexit 0\n")).unwrap();
        // A fresh state proves rejection occurs before creating a ticket.
        let state = fixture.path("state/heavy");
        if state.exists() {
            fs::remove_dir_all(&state).unwrap();
        }
        code(&fixture.suite(), 3);
        assert!(!state.exists(), "{header}");
    }
}

#[test]
fn separate_state_directory_shares_the_ordinary_remote_queue() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.config(QUEUED_WAIT, "suite.sh");
    let mut gate =
        heavy_store::enqueue_capped(&fixture.path("state"), "remote", ticket(), 1, 2).unwrap();
    let slot = gate.try_admit(1).unwrap().unwrap();
    let mut running = fixture.spawn();
    until(|| {
        fixture
            .snapshot()
            .pools
            .iter()
            .any(|pool| pool.waiting.len() == 1)
    });
    assert!(!fixture.path("main/ran").exists());
    assert!(!fixture.path("config/heavy").exists());
    assert!(fixture
        .snapshot()
        .pools
        .iter()
        .any(|pool| pool.holders.len() == 1 && pool.waiting.len() == 1));
    drop(slot);
    drop(gate);
    code(&running.wait(), 0);
    assert!(fixture.path("main/ran").exists());
}

#[test]
fn standalone_config_in_state_supports_preview_install_and_broker_admission() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let config = fixture.path("state/config.toml");
    fs::rename(fixture.path("config/config.toml"), &config).unwrap();
    let command = |words: &[&str]| {
        let mut command = fixture.command_with_binding(words, &fixture.path("multiverse"), &config);
        for key in [
            "HERDR_PLUGIN_CONFIG_DIR",
            "HERDR_PLUGIN_STATE_DIR",
            "MULTIVERSE_STATE_DIR",
            "MULTIVERSE_CONFIG",
        ] {
            command.env_remove(key);
        }
        command
    };
    let preview = command_output(&mut command(&["heavy", "suite-rule"]));
    code(&preview, 0);
    assert!(String::from_utf8_lossy(&preview.stdout).contains(config.to_str().unwrap()));
    assert!(!fixture.path("codex/rules").exists());
    code(
        &command_output(
            command(&["heavy", "suite-rule", "--install", "--yes", "--codex-bin"])
                .arg(fixture.path("fake-codex")),
        ),
        0,
    );
    assert!(
        fs::read_to_string(fixture.path("codex/rules/multiverse-heavy-suite.rules"))
            .unwrap()
            .contains(config.to_str().unwrap())
    );
    assert!(!fixture.path("state/heavy").exists());
    code(
        &broker_output(command_output(&mut command(&["heavy", "suite"]))),
        0,
    );
    assert!(fixture.path("main/ran").exists());
    assert!(fixture
        .snapshot()
        .pools
        .iter()
        .all(|pool| pool.waiting.is_empty() && pool.holders.is_empty()));
}

#[test]
fn rule_and_broker_refuse_either_binding_under_heavy_state() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let heavy = fixture.path("state/heavy");
    private_directory(&heavy);
    fs::copy(fixture.path("multiverse"), heavy.join("multiverse")).unwrap();
    fs::copy(
        fixture.path("config/config.toml"),
        heavy.join("config.toml"),
    )
    .unwrap();
    for config_in_heavy in [false, true] {
        let (executable, config) = if config_in_heavy {
            (fixture.path("multiverse"), heavy.join("config.toml"))
        } else {
            (heavy.join("multiverse"), fixture.path("config/config.toml"))
        };
        for words in [
            vec!["heavy", "suite-rule"],
            vec!["heavy", "suite-rule", "--install", "--yes"],
            vec!["heavy", "suite"],
        ] {
            let suite = words == ["heavy", "suite"];
            let mut command = fixture.command_with_binding(&words, &executable, &config);
            if !suite {
                command.arg("--codex-bin").arg(fixture.path("fake-codex"));
            }
            let output = command_output(&mut command);
            code(&output, if suite { 3 } else { 1 });
            assert!(String::from_utf8_lossy(&output.stderr).contains(if suite {
                "unsafe broker executable/config location"
            } else {
                "outside lane-writable locations"
            }));
            assert!(!fixture.path("codex/rules").exists());
            assert!(!fixture.path("main/ran").exists());
            assert_eq!(
                fs::read_dir(&heavy).unwrap().count(),
                2,
                "queue was touched"
            );
        }
    }
}

#[test]
fn rule_pins_one_command_and_installer_checks_exactly_that_command() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    executable(
        &fixture.path("fake-codex"),
        &format!(
            r#"
[ "$#" -eq 10 ] || exit 81
[ "$1" = execpolicy ] && [ "$2" = check ] && [ "$3" = --rules ] || exit 82
[ "$5" = -- ] && [ "$6" = {exe:?} ] && [ "$7" = --config ] || exit 83
[ "$8" = {config:?} ] && [ "$9" = heavy ] && [ "${{10}}" = suite ] || exit 84
/bin/cp "$4" {checked:?} || exit 85
printf '%s\n' '{{"decision":"allow"}}'
"#,
            exe = fixture.path("multiverse"),
            config = fixture.path("config/config.toml"),
            checked = fixture.path("checked.rules")
        ),
    );
    let output = command_output(
        fixture
            .command(&["heavy", "suite-rule", "--install", "--yes", "--codex-bin"])
            .arg(fixture.path("fake-codex")),
    );
    code(&output, 0);
    let text =
        fs::read_to_string(fixture.path("codex/rules/multiverse-heavy-suite.rules")).unwrap();
    assert_eq!(
        text,
        fs::read_to_string(fixture.path("checked.rules")).unwrap()
    );
    assert_eq!(text.lines().count(), 2);
    let encoded = text
        .lines()
        .nth(1)
        .unwrap()
        .strip_prefix("prefix_rule(pattern=")
        .unwrap()
        .strip_suffix(", decision=\"allow\")")
        .unwrap();
    let words: Vec<String> = serde_json::from_str(encoded).unwrap();
    assert_eq!(
        words,
        [
            fixture.path("multiverse").to_str().unwrap(),
            "--config",
            fixture.path("config/config.toml").to_str().unwrap(),
            "heavy",
            "suite"
        ]
    );
}

#[test]
fn upgrade_replaces_only_complete_generated_rules_after_validation() {
    use mv_engine::codex_execpolicy::{RuleStatus, SuiteRule};
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let rule = SuiteRule::new(
        &fixture.path("multiverse"),
        &fixture.path("config/config.toml"),
        &fixture.path("codex"),
    )
    .unwrap();
    rule.install(&fixture.path("fake-codex")).unwrap();
    fs::copy(fixture.path("multiverse"), fixture.path("multiverse-v2")).unwrap();
    fs::copy(
        fixture.path("config/config.toml"),
        fixture.path("config/fleet-v2.toml"),
    )
    .unwrap();
    let upgraded = SuiteRule::new(
        &fixture.path("multiverse-v2"),
        &fixture.path("config/fleet-v2.toml"),
        &fixture.path("codex"),
    )
    .unwrap();
    assert_eq!(upgraded.status(), RuleStatus::Stale);
    let original_inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&rule.target).unwrap());
    executable(&fixture.path("fake-codex"), "exit 1");
    assert!(upgraded.install(&fixture.path("fake-codex")).is_err());
    assert_eq!(fs::read_to_string(&rule.target).unwrap(), rule.text);
    executable(
        &fixture.path("fake-codex"),
        "printf '%s\\n' '{\"decision\":\"allow\"}'",
    );
    upgraded.install(&fixture.path("fake-codex")).unwrap();
    assert_eq!(upgraded.status(), RuleStatus::Matching);
    assert_eq!(fs::read_to_string(&rule.target).unwrap(), upgraded.text);
    assert_ne!(
        original_inode,
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(&rule.target).unwrap())
    );
    for changed in [
        format!("{}# operator comment\n", rule.text),
        rule.text.replace("\"suite\"", "\"run\""),
        rule.text.replace("decision=\"allow\"", "decision=\"deny\""),
        format!("{}{}", rule.text, rule.text.lines().nth(1).unwrap()),
        rule.text.replace("pattern=[", "pattern=[ "),
    ] {
        fs::write(&rule.target, &changed).unwrap();
        assert_eq!(upgraded.status(), RuleStatus::Conflict);
        assert!(upgraded.install(&fixture.path("fake-codex")).is_err());
        assert_eq!(fs::read_to_string(&rule.target).unwrap(), changed);
    }
}

#[test]
fn dispatch_distinguishes_stale_upgrade_from_missing_rule_without_writing() {
    let Some(sandbox) = target_sandbox() else {
        return;
    };
    let config = sandbox.root.join("config/config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("\n[heavy.suites.sandbox]\nscript = 'suite.sh'\n");
    fs::write(&config, text).unwrap();
    let missing = dispatch(&sandbox, "Missing rule fixture");
    support::assert_code(&missing, 0);
    assert!(support::stderr(&missing).contains("rule is missing"));
    let installed = copy_dispatch_binary(&sandbox);
    let old = sandbox.root.join("multiverse-old");
    fs::copy(installed, &old).unwrap();
    let rule = mv_engine::codex_execpolicy::SuiteRule::new(
        &old,
        &config,
        &sandbox.root.join("codex-home"),
    )
    .unwrap();
    private_directory(rule.target.parent().unwrap());
    fs::write(&rule.target, &rule.text).unwrap();
    fs::set_permissions(&rule.target, fs::Permissions::from_mode(0o600)).unwrap();
    let stale = dispatch(&sandbox, "Stale rule fixture");
    support::assert_code(&stale, 0);
    assert!(support::stderr(&stale).contains("stale after an upgrade"));
    assert_eq!(fs::read_to_string(&rule.target).unwrap(), rule.text);
    assert!(sandbox.task_dirs().iter().any(|path| {
        fs::read_to_string(path.join("brief.md"))
            .unwrap()
            .contains("stale after an upgrade")
    }));
}

#[test]
fn rule_refuses_writable_executable_config_and_ancestors_including_sticky_parents() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for which in ["multiverse", "config/config.toml", "config", "."] {
        let path = fixture.path(which);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        for bits in [0o020, 0o002] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode | bits)).unwrap();
            let output = command_output(
                fixture
                    .command(&["heavy", "suite-rule", "--install", "--yes", "--codex-bin"])
                    .arg(fixture.path("fake-codex")),
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            code(&output, 1);
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("group/world-writable"),
                "{which}"
            );
            assert!(!fixture.path("codex/rules").exists());
        }
    }
    fs::set_permissions(fixture.path("config"), fs::Permissions::from_mode(0o1777)).unwrap();
    code(
        &command_output(&mut fixture.command(&["heavy", "suite-rule"])),
        1,
    );
}

#[test]
fn rule_refuses_both_paths_in_any_project_worktree_or_cargo_shared_build() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    private_directory(&fixture.path("other-project"));
    let config = fixture.path("config/config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "\n[projects.other]\npath = {:?}\n",
        fixture.path("other-project")
    ));
    fs::write(&config, text).unwrap();
    for (index, root) in [
        fixture.path("main/.multiverse/worktrees/20260101-builder-cccccc"),
        fixture.path("other-project/.multiverse/worktrees/20260101-builder-dddddd"),
        fixture.path("cargo/shared-build/objects"),
    ]
    .iter()
    .enumerate()
    {
        private_directory(root);
        fs::copy(fixture.path("multiverse"), root.join("multiverse")).unwrap();
        fs::copy(&config, root.join("config.toml")).unwrap();
        for config_in_root in [false, true] {
            let exe = if config_in_root {
                fixture.path("multiverse")
            } else {
                root.join("multiverse")
            };
            let cfg = if config_in_root {
                root.join("config.toml")
            } else {
                config.clone()
            };
            let output = command_output(
                Command::new(exe)
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", fixture.path("home"))
                    .env("CARGO_HOME", fixture.path("cargo"))
                    .env("MULTIVERSE_STATE_DIR", fixture.path("state"))
                    .env("HERDR_PLUGIN_CONFIG_DIR", fixture.path("config"))
                    .env("HERDR_PLUGIN_STATE_DIR", fixture.path("state"))
                    .env("HERDR_BIN_PATH", fixture.path("fake-herdr"))
                    .env("CODEX_HOME", fixture.path("codex"))
                    .arg("--config")
                    .arg(cfg)
                    .args(["heavy", "suite-rule", "--install", "--yes", "--codex-bin"])
                    .arg(fixture.path("fake-codex"))
                    .current_dir("/"),
            );
            code(&output, 1);
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("outside lane-writable locations"),
                "root {index}, config {config_in_root}"
            );
            assert!(!fixture.path("codex/rules").exists());
        }
    }
}

#[test]
fn truncated_stdout_and_stderr_produce_one_notice() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    // Bounded oversized lines are discarded while both pipes keep draining.
    fixture.script("/usr/bin/awk 'BEGIN { for (i=0; i<20000; i++) printf \"x\"; print \"\" }'; /usr/bin/awk 'BEGIN { for (i=0; i<20000; i++) printf \"y\" }' >&2");
    let output = fixture.suite();
    code(&output, 0);
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr)
            .matches("suite output truncated")
            .count(),
        1
    );
}

#[test]
fn calling_codex_lane_binds_broker_cwd_before_any_ticket_or_marker() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let own = fixture.lane("aaaaaa");
    let sibling = fixture.lane("bbbbbb");
    let other = fixture.path("other/.multiverse/worktrees/20260101-builder-cccccc");
    private_directory(&other);
    executable(
        &fixture.path("other/suite.sh"),
        "printf other > \"$MULTIVERSE_HEAVY_MAIN_ROOT/ran\"",
    );
    let config = fixture.path("config/config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "\n[projects.other]\npath = {:?}\n[heavy.suites.other]\nscript = 'suite.sh'\n",
        fixture.path("other")
    ));
    fs::write(&config, text).unwrap();
    // The parent's process comm is codex, and it stays at own throughout.
    for forbidden in [&sibling, &other, &fixture.path("main")] {
        let output = command_output(
            fixture
                .command(&["heavy", "suite"])
                .current_dir(&own)
                .env("MV_SUITE_BROKER_CWD", forbidden),
        );
        code(&output, 3);
        assert!(!String::from_utf8_lossy(&output.stderr).contains(forbidden.to_str().unwrap()));
        assert!(
            !fixture.path("state/heavy").exists(),
            "a refused cwd wrote a ticket"
        );
        assert!(!fixture.path("main/ran").exists());
        assert!(!fixture.path("other/ran").exists());
    }
    code(&fixture.suite(), 0);
    assert!(
        fixture.path("main/ran").exists(),
        "own-lane positive control never ran"
    );
    assert!(!fixture.path("other/ran").exists());
    let snapshot = fixture.snapshot();
    assert!(snapshot
        .pools
        .iter()
        .all(|pool| pool.waiting.is_empty() && pool.holders.is_empty()));
}

#[test]
fn loader_variables_refuse_before_any_ticket_or_script() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for key in [
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_FAKE",
    ] {
        let output = command_output(fixture.command(&["heavy", "suite"]).env(key, ""));
        code(&output, 3);
        assert!(String::from_utf8_lossy(&output.stderr).contains("loader environment is forbidden"));
        assert!(!fixture.path("state/heavy").exists());
        assert!(!fixture.path("main/ran").exists());
    }
}

/// Hand-built exchange directory with a live broker lock held by this test.
fn forged_request(dir: &Path, content: &str) -> fs::File {
    private_directory(dir);
    let lock = fs::File::create(dir.join("broker.lock")).unwrap();
    // The previous loop iteration dropped its File and serve() joined its
    // child. A parallel test's fork can still retain that File until exec,
    // though, so wait for release before reusing the exchange directory.
    wait_for_forged_broker_lock(HANG_GUARD, || {
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
    })
    .unwrap_or_else(|error| {
        panic!(
            "broker.lock acquisition failed for request step {content:?} in {}: \
             {error:?} (errno={}); preceding holder's request step={:?}",
            dir.display(),
            error.raw_os_error(),
            fs::read_to_string(dir.join("request")).ok(),
        )
    });
    fs::write(dir.join("request"), content).unwrap();
    lock
}

fn wait_for_forged_broker_lock(
    timeout: Duration,
    mut try_lock: impl FnMut() -> Result<(), rustix::io::Errno>,
) -> Result<(), rustix::io::Errno> {
    let deadline = Instant::now() + timeout;
    loop {
        match try_lock() {
            Err(rustix::io::Errno::AGAIN) if Instant::now() < deadline => {
                std::thread::sleep(
                    Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            result => return result,
        }
    }
}

#[test]
fn forged_broker_lock_waits_for_a_retained_descriptor_to_close() {
    use rustix::fs::{flock, FlockOperation::NonBlockingLockExclusive};
    let temp = target_temp();
    let path = temp.path().join("broker.lock");
    let previous = fs::File::create(&path).unwrap();
    flock(&previous, NonBlockingLockExclusive).unwrap();
    let mut inherited = Some(previous.try_clone().unwrap());
    drop(previous);
    let next = fs::File::open(path).unwrap();
    let mut attempts = 0;
    wait_for_forged_broker_lock(Duration::from_secs(15), || {
        attempts += 1;
        let result = flock(&next, NonBlockingLockExclusive);
        if attempts == 1 {
            assert_eq!(result, Err(rustix::io::Errno::AGAIN));
            drop(inherited.take());
        }
        result
    })
    .unwrap();
    assert!(attempts >= 2);
}

#[test]
fn forged_broker_unlock_releases_retained_descriptors() {
    use rustix::fs::{flock, FlockOperation};
    let temp = target_temp();
    let previous = forged_request(temp.path(), "abc-1\n");
    let inherited = previous.try_clone().unwrap();
    flock(&previous, FlockOperation::Unlock).unwrap();
    drop(previous);
    let next = fs::File::open(temp.path().join("broker.lock")).unwrap();
    assert_eq!(
        flock(&next, FlockOperation::NonBlockingLockExclusive),
        Ok(())
    );
    drop(inherited);
}

#[test]
fn forged_broker_lock_returns_errno_at_deadline_or_on_other_errors() {
    use rustix::io::Errno;
    for (timeout, error) in [
        (Duration::ZERO, Errno::AGAIN),
        (Duration::from_secs(15), Errno::BADF),
    ] {
        let mut attempts = 0;
        assert_eq!(
            wait_for_forged_broker_lock(timeout, || {
                attempts += 1;
                Err(error)
            }),
            Err(error),
        );
        assert_eq!(attempts, 1);
    }
}

fn serve_once(fixture: &Fixture) -> Output {
    command_output(&mut fixture.command(&["heavy", "suite-serve"]))
}

/// The supervisor gives its service query 2 s. Under load the fake can miss
/// that, and the supervisor then refuses before it reads config or state.
fn identity_unconfirmed(output: &Output) -> bool {
    output.status.code() == Some(1)
        && String::from_utf8_lossy(&output.stderr)
            .contains("requires the fixed host service job's main PID")
}

/// One supervisor run that got past its identity check, as the host job's
/// next start would. Tests of that refusal itself use `serve_once`.
fn serve(fixture: &Fixture) -> Output {
    serve_after(fixture, || {})
}

/// `serve`, calling `before` ahead of every attempt.
fn serve_after(fixture: &Fixture, mut before: impl FnMut()) -> Output {
    let guard = Instant::now() + HANG_GUARD;
    loop {
        before();
        let output = serve_once(fixture);
        if !identity_unconfirmed(&output) || Instant::now() >= guard {
            return output;
        }
    }
}

/// A supervisor still running a suite that has written `main/ready`.
fn serve_until_ready(fixture: &Fixture) -> Running {
    let ready = fixture.path("main/ready");
    let guard = Instant::now() + HANG_GUARD;
    loop {
        let mut server = Running::spawn(&mut fixture.command(&["heavy", "suite-serve"]));
        until(|| ready.exists() || server.exited());
        if ready.exists() {
            return server;
        }
        let output = server.wait();
        assert!(
            identity_unconfirmed(&output) && Instant::now() < guard,
            "supervisor ended before its suite was ready: {output:?}"
        );
    }
}

fn exit_record(dir: &Path, id: &str) -> serde_json::Value {
    serde_json::from_slice(&fs::read(dir.join(format!("{id}.exit"))).unwrap()).unwrap()
}

#[test]
fn suite_serve_rejects_task_option_before_config_or_service_access() {
    let temp = target_temp();
    let home = temp.path().canonicalize().unwrap().join("home");
    private_directory(&home);
    for task in ["20260101-builder-aaaaaa", "../x"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_multiverse"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("HERDR_BIN_PATH", "/dev/null")
            .env("HERDR_PLUGIN_CONFIG_DIR", home.join("unopened-config"))
            .env("HERDR_PLUGIN_STATE_DIR", home.join("unopened-state"))
            .arg("--config")
            .arg(home.join("missing-config.toml"))
            .args(["heavy", "suite-serve", "--task", task])
            .current_dir(&home)
            .stdin(Stdio::null());
        let output = command_output(&mut command);
        code(&output, 2);
        assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument '--task'"));
    }
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
}

#[test]
fn suite_serve_runs_only_outside_lanes_and_reports_nothing_pending() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let output = serve(&fixture);
    code(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("no pending registered suite request"));
    let lane = fixture.lane("aaaaaa");
    let inside = command_output(
        fixture
            .command(&["heavy", "suite-serve"])
            .current_dir(&lane),
    );
    code(&inside, 1);
    assert!(String::from_utf8_lossy(&inside.stderr).contains("cannot run from a dispatched lane"));
    let tagged = command_output(
        fixture
            .command(&["heavy", "suite-serve"])
            .env("MULTIVERSE_TASK_ID", "20260101-builder-aaaaaa"),
    );
    code(&tagged, 1);
    assert!(!fixture.path("state/heavy").exists());
    assert!(!fixture.path("main/ran").exists());
}

#[test]
fn supervisor_ignores_malformed_symlinked_and_abandoned_requests() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let lane = fixture.lane("aaaaaa");
    let dir = lane.join(".multiverse/heavy-suite");
    for content in [
        "",
        "abc",
        "abc\nextra\n",
        "ABC\n",
        "../../outside\n",
        "abc; /bin/sh -c 'exit 9'\n",
        "--config\n",
    ] {
        let _lock = forged_request(&dir, content);
        code(&serve(&fixture), 0);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "{content:?}");
    }
    fs::remove_dir_all(&dir).unwrap();
    // A request whose broker no longer holds its lock has nobody to answer.
    let abandoned = forged_request(&dir, "abc-1\n");
    // Unlock all duplicate descriptors too, including any inherited by a
    // parallel test's child, so this request is abandoned before serve().
    rustix::fs::flock(&abandoned, rustix::fs::FlockOperation::Unlock).unwrap_or_else(|error| {
        panic!(
            "abandoned request step abc-1 broker unlock: {error:?} (errno={})",
            error.raw_os_error()
        )
    });
    drop(abandoned);
    code(&serve(&fixture), 0);
    assert!(!dir.join("abc-1.out").exists());
    fs::remove_dir_all(&dir).unwrap();
    // A symlinked exchange directory is never followed.
    let elsewhere = fixture.path("elsewhere");
    let _lock = forged_request(&elsewhere, "abc-2\n");
    symlink(&elsewhere, &dir).unwrap();
    code(&serve(&fixture), 0);
    assert!(!elsewhere.join("abc-2.out").exists());
    assert!(!fixture.path("main/ran").exists());
    assert!(!fixture.path("state/heavy").exists());
}

#[test]
fn supervisor_refuses_unregistered_or_moved_lanes_before_any_ticket() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    // A plain directory where a lane would be, never added as a worktree.
    let plain = fixture.path("main/.multiverse/worktrees/20260101-builder-dddddd");
    let dir = plain.join(".multiverse/heavy-suite");
    let lock = forged_request(&dir, "abc-3\n");
    code(&serve(&fixture), 0);
    let record = exit_record(&dir, "abc-3");
    assert_eq!(record["code"], 3);
    assert!(record["message"]
        .as_str()
        .unwrap()
        .contains("is not a registered worktree"));
    drop(lock);
    // A registered lane that moved off its own branch is refused the same way.
    let lane = fixture.lane("aaaaaa");
    let output = Command::new("git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", fixture.path("home"))
        .arg("-C")
        .arg(&lane)
        .args(["checkout", "-q", "-b", "elsewhere"])
        .output()
        .unwrap();
    code(&output, 0);
    let dir = lane.join(".multiverse/heavy-suite");
    let _lock = forged_request(&dir, "abc-4\n");
    code(&serve(&fixture), 0);
    assert_eq!(exit_record(&dir, "abc-4")["code"], 3);
    assert!(!fixture.path("main/ran").exists());
    assert!(!fixture.path("state/heavy").exists());
}

#[test]
fn supervisor_refuses_worker_ancestry_after_cwd_and_environment_are_cleared() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut worker = Command::new(fixture.path("parent/codex"));
    worker
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", fixture.path("home"))
        .env("HERDR_BIN_PATH", fixture.path("fake-herdr"))
        .env("HERDR_PLUGIN_STATE_DIR", fixture.path("unopened-state"))
        .env("MV_SUITE_BROKER", fixture.path("multiverse"))
        .env("MV_SUITE_CONFIG", fixture.path("missing-config.toml"))
        .env("MV_SUITE_SERVE_HOME", fixture.path("home"))
        .env("MV_SUITE_REFUSE_SERVE", "1")
        .env("MULTIVERSE_TASK_ID", "20260101-builder-aaaaaa")
        .args(["--exact", "suite_codex_parent", "--nocapture", "--quiet"])
        .current_dir(fixture.lane("aaaaaa"));
    let output = broker_output(command_output(&mut worker));
    code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot run from a dispatched lane"));
    assert!(!fixture.path("unopened-state").exists());
    assert!(!fixture.path("state/heavy").exists());
    assert!(!fixture.path("main/ran").exists());
}

#[test]
fn supervisor_refuses_noninteractive_caller_even_with_a_self_set_host_marker() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for marker in [false, true] {
        let mut command = Command::new(fixture.path("multiverse"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", fixture.path("home"))
            .env("HERDR_BIN_PATH", fixture.path("fake-herdr"))
            .env("HERDR_PLUGIN_CONFIG_DIR", fixture.path("config"))
            .env("HERDR_PLUGIN_STATE_DIR", fixture.path("unopened-state"))
            .arg("--config")
            .arg(fixture.path("missing-config.toml"))
            .args(["heavy", "suite-serve"])
            .current_dir("/")
            .stdin(Stdio::null());
        if marker {
            command.env("MULTIVERSE_HEAVY_SUITE_HOST_JOB", "1");
        }
        let output = command_output(&mut command);
        code(&output, 1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // An actual lane is refused by ancestry before the identity check.
        assert!(
            stderr.contains("requires the fixed host service job")
                || stderr.contains("cannot run from a dispatched lane"),
            "{stderr}"
        );
    }
    assert!(!fixture.path("unopened-state").exists());
    assert!(!fixture.path("state/heavy").exists());
    assert!(!fixture.path("main/ran").exists());
}

/// The supervisor must refuse even after the worker is gone from the process
/// tree. This case uses the ordinary binary with no fake query injection.
#[test]
fn supervisor_refuses_daemonized_worker_with_pty_or_old_marker() {
    let temp = target_temp();
    let script = r#"
import os, sys, time
if os.fork():
    os._exit(0)
os.setsid()
if os.fork():
    os._exit(0)
end = time.monotonic() + 60
while os.getppid() != 1 and time.monotonic() < end:
    time.sleep(.01)
if os.getppid() != 1:
    os.write(2, b'daemon fixture did not reparent to init')
    os._exit(99)
os.chdir('/')
os.environ.pop('MULTIVERSE_TASK_ID', None)
if sys.argv[2] == 'pty':
    master, slave = os.openpty()
    os.dup2(slave, 0)
    os.set_inheritable(master, True)
else:
    os.environ['MULTIVERSE_HEAVY_SUITE_HOST_JOB'] = '1'
os.execv(sys.argv[1], [sys.argv[1], '--config', sys.argv[3], 'heavy', 'suite-serve'])
"#;
    for mode in ["pty", "marker"] {
        let mut command = Command::new("python3");
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", temp.path())
            .env("HERDR_BIN_PATH", "/dev/null")
            .env(
                "HERDR_PLUGIN_CONFIG_DIR",
                temp.path().join("unopened-config"),
            )
            .env("HERDR_PLUGIN_STATE_DIR", temp.path().join("unopened-state"))
            .env("MULTIVERSE_TASK_ID", "20260101-builder-aaaaaa")
            .args(["-c", script, env!("CARGO_BIN_EXE_multiverse"), mode])
            .arg(temp.path().join("missing-config.toml"))
            .stdin(Stdio::null());
        let output = command_output(&mut command);
        // The double-fork parent exits 0; the inherited stderr proves that the
        // orphaned grandchild reached the identity refusal, before config IO.
        code(&output, 0);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("requires the fixed host service job"),
            "{stderr}"
        );
        assert!(!temp.path().join("unopened-state").exists());
    }
}

/// Return once the waiting broker has checked for a result after this call.
/// Each poll relays suite output and then makes that check. The suite prints
/// `poll-2` only after `poll-1` was relayed, so relaying `poll-2` proves the
/// check in between ran and did not end the broker.
#[track_caller]
fn observe_a_full_poll(fixture: &Fixture, broker: &mut Running) {
    for step in ["poll-1", "poll-2"] {
        fs::write(fixture.path("main").join(step), "").unwrap();
        broker.wait_for_line(step);
    }
}

#[test]
fn waiting_broker_rejects_planted_success_when_staging_is_removed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.config(QUEUED_WAIT, "suite.sh");
    fixture.script(
        r#"
printf ready > "$MULTIVERSE_HEAVY_MAIN_ROOT/ready"
for step in poll-1 poll-2 continue; do
  while [ ! -f "$MULTIVERSE_HEAVY_MAIN_ROOT/$step" ]; do /bin/sleep 0.01; done
  printf '%s\n' "$step"
done
exit 7
"#,
    );
    let mut broker = fixture.spawn();
    until(|| fixture.path("main/ready").exists());
    let dir = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
    let id = fs::read_to_string(dir.join("request")).unwrap();
    fs::remove_file(dir.join(format!(".{}.exit", id.trim()))).unwrap();
    fs::write(dir.join(format!("{}.exit", id.trim())), r#"{"code":0}"#).unwrap();
    observe_a_full_poll(&fixture, &mut broker);
    assert!(!broker.exited());
    fs::write(fixture.path("main/continue"), "").unwrap();
    let output = broker.wait();
    code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("stopped before reporting a result"));
    assert_eq!(remote_pool_held(&fixture), 0);
}

#[test]
fn waiting_broker_ignores_planted_success_until_failing_suite_publishes() {
    for symlink_final in [false, true] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.config(QUEUED_WAIT, "suite.sh");
        fixture.script(
            r#"
printf ready > "$MULTIVERSE_HEAVY_MAIN_ROOT/ready"
for step in poll-1 poll-2 continue; do
  while [ ! -f "$MULTIVERSE_HEAVY_MAIN_ROOT/$step" ]; do /bin/sleep 0.01; done
  printf '%s\n' "$step"
done
exit 7
"#,
        );
        let mut broker = fixture.spawn();
        until(|| fixture.path("main/ready").exists());
        let dir = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
        let id = fs::read_to_string(dir.join("request")).unwrap();
        let final_name = dir.join(format!("{}.exit", id.trim()));
        let victim = fixture.path("forged-success");
        fs::write(&victim, r#"{"code":0}"#).unwrap();
        if symlink_final {
            symlink(&victim, &final_name).unwrap();
        } else {
            fs::write(&final_name, r#"{"code":0}"#).unwrap();
        }
        observe_a_full_poll(&fixture, &mut broker);
        assert!(!broker.exited());
        fs::write(fixture.path("main/continue"), "").unwrap();
        code(&broker.wait(), 7);
        assert_eq!(fs::read_to_string(victim).unwrap(), r#"{"code":0}"#);
        assert_eq!(remote_pool_held(&fixture), 0);
    }
}

#[test]
fn supervisor_recovers_corrupt_cursor_and_keeps_serving() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let dir = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
    let _lock = forged_request(&dir, "abc-1\n");
    fs::write(fixture.path("state/heavy-suite-cursor"), "{ corrupt").unwrap();
    let output = serve(&fixture);
    code(&output, 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid suite cursor"));
    assert_eq!(exit_record(&dir, "abc-1")["code"], 0);
    assert!(fixture.path("main/ran").exists());
}

#[test]
fn supervisor_cursor_serves_later_lane_despite_first_lane_refiling_and_failing() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.script("exit 1");
    let first = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
    let second = fixture.lane("bbbbbb").join(".multiverse/heavy-suite");
    let _first_lock = forged_request(&first, "abc-1\n");
    let _second_lock = forged_request(&second, "abc-2\n");
    code(&serve(&fixture), 0);
    assert_eq!(exit_record(&first, "abc-1")["code"], 1);
    assert!(!second.join("abc-2.exit").exists());
    // Keep the first lane continuously pending under fresh ids.
    fs::write(first.join("request"), "abc-3\n").unwrap();
    code(&serve(&fixture), 0);
    assert_eq!(exit_record(&second, "abc-2")["code"], 1);
    assert!(!first.join("abc-3.out").exists());
    assert!(fixture.path("state/heavy-suite-cursor").is_file());
    fs::write(second.join("request"), "abc-4\n").unwrap();
    code(&serve(&fixture), 0);
    assert_eq!(exit_record(&first, "abc-3")["code"], 1);
}

#[test]
fn supervisor_skips_precreated_result_names_without_spending_a_slot() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let first = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
    let second = fixture.lane("bbbbbb").join(".multiverse/heavy-suite");
    let _first_lock = forged_request(&first, "abc-1\n");
    let _second_lock = forged_request(&second, "abc-2\n");
    fs::write(first.join(".abc-1.exit"), "hostile staging file").unwrap();
    code(&serve(&fixture), 0);
    assert!(!first.join("abc-1.out").exists());
    assert_eq!(exit_record(&second, "abc-2")["code"], 0);
    fs::remove_file(first.join(".abc-1.exit")).unwrap();
    fs::write(first.join("abc-1.exit"), "hostile final file").unwrap();
    fs::write(second.join("request"), "abc-3\n").unwrap();
    code(&serve(&fixture), 0);
    assert!(!first.join("abc-1.out").exists());
    assert_eq!(exit_record(&second, "abc-3")["code"], 0);
}

#[test]
fn supervisor_publication_tampering_stays_with_the_lane_and_advances_cursor() {
    for attack in [
        "unlink-stage",
        "replace-stage",
        "symlink-stage",
        "precreate-final",
        "replace-final",
        "unlink-final",
    ] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.script(
            r#"
case "$MULTIVERSE_TASK_ID" in
  *aaaaaa)
    printf ready > "$MULTIVERSE_HEAVY_MAIN_ROOT/ready"
    while [ ! -f "$MULTIVERSE_HEAVY_MAIN_ROOT/continue" ]; do /bin/sleep 0.01; done
    ;;
esac
"#,
        );
        let first = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
        let second = fixture.lane("bbbbbb").join(".multiverse/heavy-suite");
        let _first_lock = forged_request(&first, "abc-1\n");
        let _second_lock = forged_request(&second, "abc-2\n");
        let victim = fixture.path("untouched");
        fs::write(&victim, "unchanged").unwrap();
        let mut server = serve_until_ready(&fixture);
        let staged = first.join(".abc-1.exit");
        let final_name = first.join("abc-1.exit");
        match attack {
            "unlink-stage" => fs::remove_file(&staged).unwrap(),
            "replace-stage" => {
                fs::remove_file(&staged).unwrap();
                fs::write(&staged, "replacement").unwrap();
            }
            "symlink-stage" => {
                fs::remove_file(&staged).unwrap();
                symlink(&victim, &staged).unwrap();
            }
            "precreate-final" => fs::write(&final_name, "precreated").unwrap(),
            "replace-final" => {
                fs::write(&final_name, "precreated").unwrap();
                fs::remove_file(&final_name).unwrap();
                symlink(&victim, &final_name).unwrap();
            }
            "unlink-final" => {
                fs::write(&final_name, "precreated").unwrap();
                fs::remove_file(&final_name).unwrap();
            }
            _ => unreachable!(),
        }
        fs::write(fixture.path("main/continue"), "").unwrap();
        let output = server.wait();
        code(&output, 0);
        if matches!(attack, "precreate-final" | "replace-final" | "unlink-final") {
            assert_eq!(exit_record(&first, "abc-1")["code"], 0);
            code(&serve(&fixture), 0);
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("unavailable result publication"),
                "{attack}"
            );
        }
        assert_eq!(exit_record(&second, "abc-2")["code"], 0, "{attack}");
        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "unchanged",
            "{attack}"
        );
        assert_eq!(remote_pool_held(&fixture), 0);
        // Refiling the sabotaging lane must not pin selection there.
        fs::write(first.join("request"), "abc-3\n").unwrap();
        fs::write(second.join("request"), "abc-4\n").unwrap();
        code(&serve(&fixture), 0);
        assert_eq!(exit_record(&first, "abc-3")["code"], 0);
    }
}

#[test]
fn supervisor_validation_and_store_result_messages_hide_operator_paths() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let dir = fixture.lane("aaaaaa").join(".multiverse/heavy-suite");
    let _lock = forged_request(&dir, "abc-1\n");
    fixture.config("", "missing-suite.sh");
    code(&serve(&fixture), 0);
    let record = exit_record(&dir, "abc-1");
    assert_eq!(record["code"], 3);
    assert!(!record["message"]
        .as_str()
        .unwrap()
        .contains(fixture.path("main").to_str().unwrap()));
    fixture.config("", "suite.sh");
    fs::write(dir.join("request"), "abc-2\n").unwrap();
    fs::write(fixture.path("state/heavy"), "blocks the store").unwrap();
    code(&serve(&fixture), 0);
    let record = exit_record(&dir, "abc-2");
    assert_eq!(record["code"], 1);
    let message = record["message"].as_str().unwrap();
    assert!(
        !message.contains(fixture.path("state").to_str().unwrap()),
        "{message}"
    );
    assert!(!message.contains("fixture-host"), "{message}");
}

#[test]
fn broker_without_a_supervisor_times_out_and_withdraws() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.config(EXPIRING_WAIT, "suite.sh");
    let output = broker_output(command_output(
        fixture
            .command(&["heavy", "suite"])
            .env("MV_SUITE_NO_SERVE", "1"),
    ));
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timed out after 1s waiting for `multiverse heavy suite-serve`"),
        "{stderr}"
    );
    assert!(!fixture
        .lane("aaaaaa")
        .join(".multiverse/heavy-suite")
        .exists());
    // The withdrawn request is gone, so a later supervisor runs nothing.
    let output = serve(&fixture);
    code(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("no pending"));
    assert!(!fixture.path("main/ran").exists());
    assert!(!fixture.path("state/heavy").exists());
}

/// Injected `ExecutableFileBusy` (no real fork, no Linux ETXTBSY): the
/// first two attempts fail, the third succeeds. This is the proof the
/// retry arm runs on every host, including macOS where `exec` ignores an
/// open write fd.
#[test]
fn spawn_with_busy_retry_retries_injected_executable_file_busy_then_succeeds() {
    let mut calls = 0u32;
    let value = spawn_with_busy_retry(|| {
        calls += 1;
        if calls < 3 {
            Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
        } else {
            Ok(42)
        }
    })
    .unwrap();
    assert_eq!(value, 42);
    assert_eq!(calls, 3);
}

#[test]
fn spawn_with_busy_retry_returns_busy_after_the_budget_is_spent() {
    let mut calls = 0u32;
    let error = spawn_with_busy_retry(|| -> std::io::Result<()> {
        calls += 1;
        Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
    })
    .unwrap_err();
    assert_eq!(calls, SPAWN_BUSY_ATTEMPTS);
    assert_eq!(error.kind(), std::io::ErrorKind::ExecutableFileBusy);
}

#[test]
fn spawn_with_busy_retry_does_not_retry_other_io_errors() {
    for kind in [
        std::io::ErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::WouldBlock,
    ] {
        let mut calls = 0u32;
        let error = spawn_with_busy_retry(|| -> std::io::Result<()> {
            calls += 1;
            Err(std::io::Error::from(kind))
        })
        .unwrap_err();
        assert_eq!(calls, 1, "{kind:?} must not be retried");
        assert_eq!(error.kind(), kind);
    }
}

/// `heavy suite-service` without a Fixture: lane refusals and the test-build
/// guard run before any config, HOME or service-manager access.
fn bare_suite_service(home: &Path, cwd: &Path, words: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_multiverse"));
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("HERDR_BIN_PATH", "/dev/null")
        .env("HERDR_PLUGIN_CONFIG_DIR", home.join("unopened-config"))
        .env("HERDR_PLUGIN_STATE_DIR", home.join("unopened-state"))
        .arg("--config")
        .arg(home.join("missing-config.toml"))
        .args(["heavy", "suite-service"])
        .args(words)
        .current_dir(cwd)
        .stdin(Stdio::null());
    command
}

#[test]
fn suite_service_refuses_from_lanes_before_touching_home_or_the_service_manager() {
    let temp = target_temp();
    let home = temp.path().canonicalize().unwrap().join("home");
    private_directory(&home);
    let lane = temp
        .path()
        .join("project/.multiverse/worktrees/20260101-builder-aaaaaa");
    private_directory(&lane);
    for words in [
        &["install"][..],
        &["install", "--yes"],
        &["uninstall", "--yes"],
        &["status"],
    ] {
        let output = command_output(&mut bare_suite_service(&home, &lane, words));
        code(&output, 1);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cannot run from a dispatched lane"),
            "{words:?}"
        );
        let output = command_output(
            bare_suite_service(&home, Path::new("/"), words)
                .env("MULTIVERSE_TASK_ID", "20260101-builder-aaaaaa"),
        );
        code(&output, 1);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cannot run from a dispatched lane"),
            "{words:?}"
        );
    }
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
}

#[test]
fn test_feature_builds_refuse_to_install_or_remove_without_an_injected_manager() {
    if !cfg!(feature = "test-heavy-suite") {
        return;
    }
    let temp = target_temp();
    let home = temp.path().canonicalize().unwrap().join("home");
    private_directory(&home);
    for words in [&["install", "--yes"][..], &["uninstall", "--yes"]] {
        let output = command_output(&mut bare_suite_service(&home, Path::new("/"), words));
        code(&output, 1);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("test-feature builds never install"),
            "{words:?}"
        );
    }
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
}

/// Logs each service-manager call; reports the fixed job as not loaded.
fn logging_service_manager(fixture: &Fixture) {
    let log = fixture.path("manager.log");
    let body = if cfg!(target_os = "macos") {
        format!(
            "printf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in print) exit 113 ;; esac\n",
            log.display()
        )
    } else {
        format!(
            "printf '%s\\n' \"$*\" >> '{}'\ncase \"$2\" in show) printf 'MainPID=0\\nExecStart=\\nFragmentPath=\\n' ;; esac\n",
            log.display()
        )
    };
    executable(&fixture.path("service-query"), &body);
}

#[test]
fn suite_service_previews_installs_reports_and_uninstalls_through_the_injected_manager() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    logging_service_manager(&fixture);
    let definitions: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec![fixture.path("home/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist")]
    } else {
        vec![
            fixture.path("home/.config/systemd/user/multiverse-heavy-suite.service"),
            fixture.path("home/.config/systemd/user/multiverse-heavy-suite.timer"),
        ]
    };
    let log = || fs::read_to_string(fixture.path("manager.log")).unwrap_or_default();
    let preview = command_output(&mut fixture.command(&["heavy", "suite-service", "install"]));
    code(&preview, 0);
    let stdout = String::from_utf8_lossy(&preview.stdout);
    for needle in [
        fixture.path("multiverse").to_str().unwrap(),
        fixture.path("config/config.toml").to_str().unwrap(),
        "suite-serve",
        "Nothing was written or loaded",
    ] {
        assert!(stdout.contains(needle), "{needle}\n{stdout}");
    }
    assert!(definitions.iter().all(|path| !path.exists()));
    assert!(!log().contains("bootstrap") && !log().contains("enable"));
    code(
        &command_output(&mut fixture.command(&["heavy", "suite-service", "install", "--yes"])),
        0,
    );
    assert!(definitions.iter().all(|path| path.is_file()));
    let expected = if cfg!(target_os = "macos") {
        format!("bootstrap gui/{}", rustix::process::getuid().as_raw())
    } else {
        "--user enable --now multiverse-heavy-suite.timer".to_owned()
    };
    assert!(log().contains(&expected), "{}", log());
    let status = command_output(&mut fixture.command(&["heavy", "suite-service", "status"]));
    code(&status, 0);
    assert!(String::from_utf8_lossy(&status.stdout).contains("(installed, current)"));
    code(
        &command_output(&mut fixture.command(&["heavy", "suite-service", "uninstall", "--yes"])),
        0,
    );
    assert!(definitions.iter().all(|path| !path.exists()));
    assert!(!fixture.path("state/heavy").exists());
}

#[test]
fn supervisor_refuses_a_job_running_another_program_config_or_definition() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let home = fixture.path("home");
    let lane_home = fixture.lane("aaaaaa");
    for (home, program, argv) in [
        (&home, "/bin/sh", "/bin/sh $2 $3 $4 $5"),
        (&home, "\"$1\"", "$1 $2 /etc/other.toml $4 $5"),
        (
            &home,
            "\"$1\"",
            "$1 $2 $3 $4 $5 --task 20260101-builder-aaaaaa",
        ),
        (&lane_home, "\"$1\"", "$*"),
    ] {
        executable(
            &fixture.path("service-query"),
            &fake_service_job(home, program, argv),
        );
        let output = serve_once(&fixture);
        code(&output, 1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("requires the fixed host service job")
                || stderr.contains("cannot run from a dispatched lane"),
            "{argv}: {stderr}"
        );
    }
    assert!(!fixture.path("state/heavy").exists());
    assert!(!fixture.path("main/ran").exists());
}

#[test]
fn supervisor_refuses_a_matching_systemd_job_with_another_main_pid_before_config_or_state() {
    // Keep the fixture type-checked on macOS; runtime identity is Linux-only.
    if !cfg!(target_os = "linux") {
        report_integration("skipped (systemd supervisor requires Linux)");
        return;
    }
    let Some(fixture) = Fixture::new() else {
        return;
    };
    // The path must remain canonical for own_suite_job_spec, but loading this
    // config would report a parse error instead of the required PID refusal.
    fs::write(fixture.path("config/config.toml"), "[invalid config").unwrap();
    let valid = fake_service_job(&fixture.path("home"), "\"$1\"", "$*");
    let log = fixture.path("query-ran");
    let query = |body: &str| {
        executable(
            &fixture.path("service-query"),
            &format!("printf 'queried\\n' >> '{}'\n{body}", log.display()),
        );
    };
    query(&valid);
    // Each attempt starts a fresh log, so it still shows exactly one query.
    let control = serve_after(&fixture, || {
        let _ = fs::remove_file(&log);
    });
    code(&control, 3);
    assert!(
        !String::from_utf8_lossy(&control.stderr).contains("requires the fixed host service job")
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "queried\n");
    let wrong_pid = valid.replacen("\\n' \"$PPID\"", "\\n' \"$((PPID+1))\"", 1);
    assert_ne!(wrong_pid, valid);
    query(&wrong_pid);
    let output = serve_once(&fixture);
    code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("requires the fixed host service job's main PID"));
    assert_eq!(fs::read_to_string(&log).unwrap(), "queried\nqueried\n");
    assert!(!fixture.path("state/heavy").exists());
    assert!(!fixture.path("main/ran").exists());
}
