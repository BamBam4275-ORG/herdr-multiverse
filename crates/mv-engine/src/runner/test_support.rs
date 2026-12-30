//! Fixtures that the tests of more than one part of the runner use.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use mv_herdr::argv::{self, HerdrCommand};
use mv_herdr::envelope::CommandResult;
use mv_herdr::shapes::{pre_rename_agent, Shape};
use serde_json::{json, Map, Value};
use time::OffsetDateTime;

use super::access::TentativeTrust;
use super::guards::{lane_guard_dir, lane_guard_setup_line, SshGuard};
use super::platform::{native_args_can_be_typed, quote, task_dir};
use super::screens::{composer_marker, start_screen, StartScreen};
use super::waits::Timing;
use super::{
    manifest_dir, nested_build_rustc, DispatchStore, Herdr, Interrupt, PreparedLaunch, RunnerError,
};
use crate::limits;

static NEXT: AtomicU64 = AtomicU64::new(0);

pub(super) struct Sandbox(pub(super) PathBuf);
impl Sandbox {
    pub(super) fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "mv-runner-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn transport_fixture() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join("target/fake-herdr/runner");
    fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}

pub(super) fn transport_command(path: &Path, body: &str) -> HerdrCommand {
    crate::usage::test_scripts::write_script(path, format!("#!/bin/sh\n{body}\n"), 0o700);
    let mut command = argv::agent_list();
    command.argv[0] = path.to_string_lossy().into_owned();
    command
}

pub(super) struct Guard {
    locks: Arc<AtomicU8>,
    bit: u8,
}
impl Drop for Guard {
    fn drop(&mut self) {
        assert_ne!(
            self.locks.fetch_and(!self.bit, Ordering::SeqCst) & self.bit,
            0
        );
    }
}
pub(super) struct Store {
    pub(super) launch: PreparedLaunch,
    pub(super) lane_env_file: Option<PathBuf>,
    /// [`DispatchStore::reader_sandbox`]; `None` is the switch off.
    pub(super) reader_sandbox: Option<PathBuf>,
    /// [`DispatchStore::ssh_guard`]'s answer.
    pub(super) ssh_guard: Option<SshGuard>,
    /// [`DispatchStore::release_lane_env`] calls this store received.
    pub(super) lane_env_released: usize,
    /// The answer to [`DispatchStore::begin_tentative_lane`].
    pub(super) tentative: bool,
    /// The answer to [`DispatchStore::tentative_lane_stands`].
    pub(super) lane_stands: bool,
    pub(super) prepare_failed: bool,
    /// Whether the fleet lock was held at each [`DispatchStore::prepare`].
    pub(super) prepared_under_fleet: Vec<bool>,
    /// Whether `prepare` created the lane, for the discard to remove.
    created_lane: bool,
    /// [`DispatchStore::tentative_lane_trusted`]'s entry.
    trust: Option<TentativeTrust>,
    pub(super) hub_root: Result<Option<PathBuf>, String>,
    pub(super) locks: Arc<AtomicU8>,
    pub(super) released: usize,
    pub(super) setup_failed: bool,
    pub(super) release_failed: bool,
    pub(super) routing_failed: bool,
    pub(super) taken: HashSet<String>,
    pub(super) warnings: Vec<String>,
    pub(super) admission_failed: bool,
    pub(super) halt_failed: bool,
    pub(super) keep_on_failure: bool,
    pub(super) shell_retry: Duration,
    /// [`DispatchStore::start_screen_wait`]'s answer.
    pub(super) screen_wait: Duration,
    /// Keep the `agent start` route whatever the native args look like.
    /// `fixture()` sets it, since its codex permission table would
    /// otherwise always select `launch.sh`; the route's own tests clear
    /// it to use the production rule.
    pub(super) always_agent_start: bool,
    pub(super) dispatched: Vec<String>,
    /// The launch id on disk at each [`DispatchStore::record_dispatch`].
    pub(super) launch_ids: Vec<String>,
    pub(super) started: Vec<String>,
    /// `(agent_name, pane)` for every [`DispatchStore::record_pane`]
    /// call this store received.
    pub(super) panes: Vec<(String, String)>,
    pub(super) panes_fails: bool,
    /// `(agent_name, pane, reason)` for every
    /// [`DispatchStore::record_failed_to_start_reason`] call this store
    /// received.
    pub(super) failed_to_start: Vec<(String, String, String)>,
    pub(super) failed_to_start_fails: bool,
    /// `(agent_name, verdict.rule, verdict.interactive)` for every
    /// [`DispatchStore::trip_breaker`] call this store received.
    pub(super) trips: Vec<(String, String, bool)>,
    pub(super) trip_fails: bool,
    /// Every [`DispatchStore::note`] this store received.
    pub(super) notes: Vec<String>,
    /// Nonzero once this dispatch is interrupted.
    pub(super) signal: Arc<AtomicUsize>,
    /// [`DispatchStore::release_interrupts`] calls after a hold.
    pub(super) holds_released: usize,
    holding: bool,
    /// Interrupt the dispatch during [`DispatchStore::setup_lane`].
    pub(super) interrupt_setup: bool,
    /// Interrupt the dispatch as [`DispatchStore::record_started`]
    /// writes its record.
    pub(super) interrupt_started: bool,
}
impl DispatchStore for Store {
    type Guard = Guard;
    fn hold_interrupts(&mut self) -> Interrupt {
        assert!(self.dispatched.is_empty(), "held before the reservation");
        self.holding = true;
        Interrupt::new(self.signal.clone())
    }
    fn release_interrupts(&mut self) {
        if std::mem::take(&mut self.holding) {
            self.holds_released += 1;
        }
    }
    fn lane_env_file(&self) -> Option<&Path> {
        self.lane_env_file.as_deref()
    }
    fn reader_sandbox(&self) -> Option<&Path> {
        self.reader_sandbox.as_deref()
    }
    fn ssh_guard(&mut self, _dir: &Path) -> Option<SshGuard> {
        self.ssh_guard.clone()
    }
    fn release_lane_env(&mut self) {
        self.lane_env_released += 1;
        self.lane_env_file = None;
    }
    fn lock_fleet(&mut self) -> Result<Guard, RunnerError> {
        assert_eq!(self.locks.swap(1, Ordering::SeqCst), 0);
        Ok(Guard {
            locks: self.locks.clone(),
            bit: 1,
        })
    }
    fn lock_project(&mut self) -> Result<Guard, RunnerError> {
        assert_eq!(self.locks.fetch_or(2, Ordering::SeqCst) & 2, 0);
        Ok(Guard {
            locks: self.locks.clone(),
            bit: 2,
        })
    }
    fn converge_before_admission(&mut self) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 0);
        Ok(())
    }
    fn recheck_admission(&mut self) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 1);
        if self.admission_failed {
            return Err(RunnerError::Refused("fleet admission exceeded".into()));
        }
        Ok(())
    }
    fn prepare(&mut self) -> Result<PreparedLaunch, RunnerError> {
        let locks = self.locks.load(Ordering::SeqCst);
        assert_eq!(locks & 2, 2);
        self.prepared_under_fleet.push(locks & 1 == 1);
        // Simulate the missing state adapter's worktree creation step.
        // This prepare only: a re-dispatch on the same store must not
        // inherit a previous prepare's claim, or a failed write_brief
        // discards a lane that dispatch already recorded.
        self.created_lane = !self.launch.cwd.exists();
        fs::create_dir_all(&self.launch.cwd)?;
        if self.prepare_failed {
            return Err(RunnerError::Refused("worktree create failed".into()));
        }
        Ok(self.launch.clone())
    }
    fn begin_tentative_lane(&mut self) -> bool {
        assert_eq!(self.locks.load(Ordering::SeqCst), 0);
        self.tentative
    }
    fn tentative_lane_trusted(&mut self, trust: TentativeTrust) {
        self.trust = Some(trust);
    }
    fn tentative_lane_stands(&mut self) -> bool {
        assert_eq!(self.locks.load(Ordering::SeqCst), 1);
        if !self.lane_stands {
            fs::remove_dir_all(&self.launch.cwd).unwrap();
            self.created_lane = false;
        }
        self.lane_stands
    }
    fn discard_tentative_lane(&mut self) {
        assert_eq!(self.locks.load(Ordering::SeqCst), 0);
        if let Some(trust) = self.trust.take() {
            trust.withdraw(self);
        }
        if std::mem::take(&mut self.created_lane) {
            fs::remove_dir_all(&self.launch.cwd).unwrap();
        }
    }
    fn hub_root(&self) -> Result<Option<PathBuf>, String> {
        self.hub_root.clone()
    }
    fn unfinished_agent_names(&mut self) -> Result<HashSet<String>, RunnerError> {
        Ok(self.taken.clone())
    }
    fn record_dispatch(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 1);
        self.dispatched.push(launch.agent_name.clone());
        self.launch_ids
            .extend(mv_state::tasks::read_launch_id(&task_dir(launch)));
        Ok(())
    }
    fn check_halt_before_pane_creation(&mut self) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 1);
        if self.halt_failed {
            return Err(RunnerError::Refused("fleet halt active".into()));
        }
        Ok(())
    }
    fn check_halt_before_launch(&mut self) -> Result<(), RunnerError> {
        if self.halt_failed {
            return Err(RunnerError::Refused("project halt active".into()));
        }
        Ok(())
    }
    fn record_pane(&mut self, launch: &PreparedLaunch, pane: &str) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 1);
        self.panes
            .push((launch.agent_name.clone(), pane.to_owned()));
        if self.panes_fails {
            return Err(RunnerError::Refused("routing unavailable".into()));
        }
        Ok(())
    }
    fn record_started(
        &mut self,
        launch: &PreparedLaunch,
        _: &str,
        _: SystemTime,
    ) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 0);
        assert!(task_dir(launch).join("brief.md").is_file());
        self.started.push(launch.agent_name.clone());
        if self.interrupt_started {
            self.signal.store(15, Ordering::SeqCst);
        }
        if self.routing_failed {
            return Err(RunnerError::Refused("routing unavailable".into()));
        }
        Ok(())
    }
    fn record_failed_to_start_reason(
        &mut self,
        launch: &PreparedLaunch,
        pane: &str,
        reason: &str,
    ) -> Result<(), RunnerError> {
        self.failed_to_start.push((
            launch.agent_name.clone(),
            pane.to_owned(),
            reason.to_owned(),
        ));
        if self.failed_to_start_fails {
            return Err(RunnerError::Refused("routing unavailable".into()));
        }
        Ok(())
    }
    fn trip_breaker(
        &mut self,
        launch: &PreparedLaunch,
        verdict: &limits::Verdict,
        _pane_text: &str,
        _now: OffsetDateTime,
    ) -> Result<bool, RunnerError> {
        self.trips.push((
            launch.agent_name.clone(),
            verdict.rule.clone(),
            verdict.interactive,
        ));
        if self.trip_fails {
            return Err(RunnerError::Refused("breaker store unavailable".into()));
        }
        Ok(true)
    }
    fn setup_lane(&mut self, _: &PreparedLaunch) -> Result<(), RunnerError> {
        assert_eq!(self.locks.load(Ordering::SeqCst), 0);
        if self.setup_failed {
            return Err(RunnerError::Refused("lane-setup-failed".into()));
        }
        if self.interrupt_setup {
            self.signal.store(15, Ordering::SeqCst);
        }
        Ok(())
    }
    fn release_trial(&mut self) -> Result<(), RunnerError> {
        self.released += 1;
        if self.release_failed {
            return Err(RunnerError::Refused("trial storage unavailable".into()));
        }
        Ok(())
    }
    fn warn(&mut self, message: &str) {
        self.warnings.push(message.into());
    }
    fn note(&mut self, message: &str) {
        self.notes.push(message.into());
    }
    fn keep_pane_on_failure(&self) -> bool {
        self.keep_on_failure
    }
    fn shell_ready_retry(&self) -> Duration {
        self.shell_retry
    }
    fn start_screen_wait(&self) -> Duration {
        self.screen_wait
    }
    fn can_type_native_args(&self, launch: &PreparedLaunch) -> bool {
        self.always_agent_start || native_args_can_be_typed(&launch.kind, &launch.native_args)
    }
}

fn fake_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        // Another package's binary is not refreshed by `cargo test`.
        // Let Cargo check freshness, then use its artifact path so custom
        // target directories and profiles do not require path guesses.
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
            .current_dir(manifest_dir::resolve(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .output()
            .expect("build fake-herdr with Cargo");
        assert!(
            output.status.success(),
            "fake-herdr build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let binary = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|artifact| {
                (artifact["reason"] == "compiler-artifact"
                    && artifact["target"]["name"] == "fake-herdr")
                    .then(|| artifact["executable"].as_str().map(PathBuf::from))
                    .flatten()
            })
            .expect("Cargo must report the fake-herdr executable");
        assert!(
            binary.is_file(),
            "fake-herdr must exist; never fall back to Herdr"
        );
        binary
    })
}

/// One-shot override for the *second* `agent get` read following a
/// non-empty `agent prompt` send — the fresh idle check `deliver_prompt`
/// takes immediately before its own bare-Enter nudge (Second Critic HOLD
/// `20261106-reviewer-f7aaf4`). The first such read is confirm_submitted's
/// own initial poll; the second is this fresh check, the one this fixture
/// targets.
#[derive(Clone, Copy)]
pub(super) enum GetOverride {
    Fail,
    Working,
    Blocked,
}

pub(super) struct Fake {
    pub(super) script: PathBuf,
    state: PathBuf,
    locks: Arc<AtomicU8>,
    /// Whether a call this fixture does not itself intercept falls
    /// through to the real `fake-herdr` subprocess (`script`) or to
    /// [`fake_in_process_call`]'s in-memory equivalent. `fixture()`
    /// defaults this to `false`: real-subprocess coverage (argv/env/
    /// timeout fidelity) is opted into per test by setting this `true`,
    /// per card `20261117-b-29aedd`.
    pub(super) subprocess: bool,
    pub(super) calls: Vec<HerdrCommand>,
    /// Whether the fleet lock was held at each of `calls`.
    pub(super) fleet_held: Vec<bool>,
    pub(super) fail: Option<&'static str>,
    pub(super) trust: bool,
    pub(super) unreadable: bool,
    pub(super) fail_reads_after_prompt: bool,
    prompted: bool,
    pub(super) stalled_prompts: usize,
    pub(super) start_not_ready: bool,
    /// The error code `start_not_ready` fails `agent start` with.
    pub(super) start_error_code: &'static str,
    /// Freeze the newly-started agent at `agent_status: "working"`
    /// instead of the backend's default `"idle"`, so it is detected and
    /// readable but never reports ready — exercising [`wait_ready`]'s
    /// own timeout rather than [`wait_detected`]'s or a startup error.
    pub(super) never_ready: bool,
    /// Card `20261225-b-d9cf34`: with `never_ready`, how many `agent
    /// list` reads after `agent start` still miss before the next one
    /// finds the agent idle.
    pub(super) ready_after_lists: Option<usize>,
    /// How many leading `agent start` calls fail with a generic,
    /// uncoded "shell not ready" error before succeeding (finding 9).
    pub(super) start_failures: usize,
    /// How many leading successful `agent start` calls leave their pane
    /// blank for good — an agent Herdr lists but whose screen never
    /// shows a byte (card `20261122-b-b8c4b7`).
    pub(super) blank_starts: usize,
    /// How many leading successful `agent start` calls leave no `agent
    /// list` entry behind — Herdr accepted the start but never shows
    /// the agent (card `20261122-b-b8c4b7`).
    pub(super) entryless_starts: usize,
    /// Command-route (Claude) fixtures only: once a pane has been
    /// split and before it has been detected once, synthesize `agent
    /// list` responses instead of asking the real fake-herdr backend,
    /// which (unlike real Herdr) never classifies a pane on its own —
    /// only `agent start`/`rename` ever add an entry for it.
    /// `claude_detect_delay` polls show the pane as not yet detected
    /// before the next one shows it (finding 2). Interception stops
    /// for good once detection succeeds once, so the later readiness
    /// wait sees the real (by-then-renamed) agent instead of the
    /// synthetic, permanently-`unknown` stand-in.
    pub(super) command_route: bool,
    pub(super) claude_detect_delay: usize,
    pub(super) split_done: bool,
    detected_once: bool,
    /// Pane text to show once the agent starts/renames, overriding the
    /// default "Ready >", for a vendor-exhaustion/dialog fixture test —
    /// same injection point `trust`/`unreadable` already use below.
    pub(super) banner: Option<&'static str>,
    /// How many leading non-empty `agent prompt` sends land as a
    /// composer that accepted the keystrokes (`state_change_seq`
    /// advances) without ever submitting (`agent_status` stays `idle`,
    /// the pane still shows the brief verbatim) — card
    /// `20261106-b-19efc6`'s "pasted but never submitted" codex pane.
    pub(super) stuck_pastes: usize,
    /// Optional screen replacing the literal text of a stuck paste.
    pub(super) stuck_composer_text: Option<&'static str>,
    /// Command-routed Codex fixtures are detected as Claude by the
    /// backend; their successful screen must still use Codex's marker.
    pub(super) composer_kind: Option<&'static str>,
    /// Whether a follow-up `agent send-keys Enter` (the bare-Enter
    /// nudge `deliver_prompt` sends when a stuck paste never clears)
    /// actually submits it. `false` simulates an agent whose composer
    /// does not respond to Enter either, so the dispatch must fail
    /// loudly instead of declaring victory.
    pub(super) enter_submits: bool,
    /// A process failure or server error envelope from the Enter retry.
    pub(super) enter_error: Option<CommandResult>,
    /// One-shot: the next non-empty `agent prompt` lands for real, but
    /// the brief stays visible in scrollback while a *fresh* composer
    /// (unrelated ghost text) opens underneath it — reviewer HOLD
    /// `20261106-reviewer-731eab` regression (a). A whole-pane
    /// `contains` would misread the scrolled-up brief as still
    /// unsubmitted and press Enter into the ghost text; composer-scoped
    /// evidence must not.
    pub(super) leave_scrollback_ghost: bool,
    /// One-shot: the next non-empty `agent prompt` lands for real (same
    /// as `leave_scrollback_ghost`), but the fresh composer underneath
    /// the scrolled-up brief echoes the *same* text back as a ghost
    /// suggestion, instead of unrelated tail text — card
    /// `20261106-b-e08cef`: a Claude Code ghost suggestion that repeats
    /// a just-run short nudge verbatim reads, in the composer's own
    /// region, exactly like that nudge still sitting there unsubmitted.
    /// `prompt_still_in_composer` is (correctly) fooled by this one;
    /// `nudge_stuck_composer`'s own length gate (`GHOST_ECHO_RISK_CHARS`)
    /// is what must refuse the bare Enter here, not composer-text
    /// matching.
    pub(super) leave_scrollback_ghost_echo: bool,
    /// One-shot: the next non-empty `agent prompt` is accepted, then a
    /// dialog opens before any Enter nudge would be considered —
    /// reviewer HOLD `20261106-reviewer-731eab` regression (b). Holds
    /// the dialog's own pane text.
    pub(super) dialog_after_paste: Option<&'static str>,
    /// How many more times `dialog_after_paste` re-arms after firing —
    /// card `20261122-b-1961a6`'s "the trust dialog came back after
    /// the one re-send" bound.
    pub(super) dialog_after_paste_repeats: usize,
    /// Card `20261122-b-1961a6`: once a pane shows a trust dialog (or a
    /// vendor's permission prompt, [`start_screen`]), how many `pane read`s still see it before the next one finds it
    /// cleared — a human pressed `y` — with the agent back at an idle
    /// composer (`Ready >`, `agent_status: "idle"`, sequence advanced).
    /// One-shot; `None` leaves the dialog up for good.
    pub(super) trust_clears_after_reads: Option<usize>,
    /// How many more times `trust_clears_after_reads` re-arms (at
    /// `Some(1)`) after a clear, so a dialog that comes back can be
    /// cleared again.
    pub(super) trust_clear_repeats: usize,
    /// Second Critic HOLD `20261106-reviewer-f7aaf4` regressions: applied
    /// to the second `agent get` read after the next non-empty `agent
    /// prompt` send — the fresh idle check immediately before
    /// `deliver_prompt`'s own bare-Enter nudge — then cleared.
    pub(super) second_get_override: Option<GetOverride>,
    /// `agent get` reads observed since the most recent `agent prompt`
    /// send of either kind, used to find the "second" read
    /// `second_get_override` targets.
    gets_since_prompt: usize,
    /// Card `20261204-b-5c4414`: how many `pane read`s still show a
    /// starting-up Antigravity screen (no idle `>` prompt) before the
    /// next one finds the idle composer. `None` leaves the start-time
    /// banner as-is.
    pub(super) agy_ready_after_reads: Option<usize>,
    /// How many leading `agent prompt` sends return success without
    /// changing pane text or agent state — the brief never reached
    /// Antigravity's TUI (card `20261204-b-5c4414`).
    pub(super) drop_prompts: usize,
    /// Card `20261206-b-f80020`: the next `agent prompt` leaves the
    /// agent `idle` at its old sequence with a real Antigravity menu
    /// ([`AGY_MENU`]) on screen, and Herdr reports `working` only after
    /// this many more `pane read`s. `usize::MAX` keeps the menu up for
    /// good.
    pub(super) agy_menu_after_prompt: Option<usize>,
    /// With `agy_menu_after_prompt`, also echo the brief above that
    /// footer, wrapped as the observed pane wrapped it.
    pub(super) agy_menu_echoes_brief: bool,
    /// `pane read`s left before an armed `agy_menu_after_prompt`
    /// reports `working`.
    agy_menu_reads: Option<usize>,
    /// Optional path to read at the exact moment `pane close` is called
    /// (card `20261204-b-693616`), proving a capture exists on disk
    /// before the pane is closed.
    pub(super) observe_on_pane_close: Option<PathBuf>,
    /// Contents of `observe_on_pane_close` observed on each `pane close`.
    pub(super) seen_at_pane_close: Vec<Option<String>>,
}
impl Fake {
    pub(super) fn edit(&self, change: impl FnOnce(&mut Value)) {
        let mut state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
        change(&mut state);
        fs::write(&self.state, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    pub(super) fn panes(&self) -> usize {
        serde_json::from_slice::<Value>(&fs::read(&self.state).unwrap()).unwrap()["panes"]
            .as_array()
            .unwrap()
            .len()
    }
    pub(super) fn called(&self, group: &str, action: &str) -> Vec<&HerdrCommand> {
        self.calls
            .iter()
            .filter(|c| c.argv[1] == group && c.argv[2] == action)
            .collect()
    }
    pub(super) fn agent_pane(&self, name: &str) -> String {
        let state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
        state["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"].as_str() == Some(name))
            .expect("agent must exist")["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    /// Advance `state_change_seq` from the keystrokes alone, leaving
    /// `agent_status` at `idle` and the pane showing `text` still
    /// sitting behind the agent's own composer marker — a stuck paste
    /// that never reached its own turn, in a shape
    /// `prompt_still_in_composer` can actually read as
    /// a composer.
    fn leave_pasted_and_unsubmitted(&self, name: &str, text: &str) {
        let pane = self.agent_pane(name);
        self.edit(|state| {
            let agent = state["agents"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|a| a["pane_id"] == pane)
                .expect("agent must exist");
            let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
            agent["state_change_seq"] = json!(seq);
            agent["agent_status"] = json!("idle");
            let kind = agent["agent"].as_str().unwrap_or("codex");
            let composer = if kind == "codex" {
                format!("› {text}")
            } else {
                boxed_composer(text, kind, 60)
            };
            state["text"][&pane] = json!(self.stuck_composer_text.unwrap_or(&composer));
            if state.get("pending_prompts").is_none() {
                state["pending_prompts"] = json!({});
            }
            state["pending_prompts"][&pane] = json!(text);
        });
    }
    /// Leave `name`'s pane showing `brief` only in scrollback — above a
    /// *fresh*, empty composer prompt showing `tail` (a ghost-text
    /// suggestion, say) — simulating a turn that already submitted and
    /// moved on. `agent_status` is left `idle`/seq-advanced exactly
    /// like a landed turn, because that is what this models: regression
    /// (a) for reviewer HOLD `20261106-reviewer-731eab`, where a
    /// whole-pane `contains` would wrongly read the scrolled-up brief
    /// as still unsubmitted and press Enter into `tail`.
    fn leave_submitted_with_scrollback_and_fresh_composer(
        &self,
        name: &str,
        brief: &str,
        tail: &str,
    ) {
        let pane = self.agent_pane(name);
        self.edit(|state| {
            let agent = state["agents"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|a| a["pane_id"] == pane)
                .expect("agent must exist");
            let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
            agent["state_change_seq"] = json!(seq);
            agent["agent_status"] = json!("idle");
            state["text"][&pane] = json!(format!("{brief}\n\nTask completed.\n\n› {tail}"));
        });
    }
    /// Leave `name`'s pane `blocked` on `dialog` right after an
    /// accepted paste — a trust/approval dialog opening before any
    /// Enter nudge would be considered. Regression (b) for reviewer
    /// HOLD `20261106-reviewer-731eab`: `deliver_prompt` must recognise
    /// it and never answer it with a bare Enter.
    fn leave_dialog_after_paste(&self, name: &str, dialog: &str) {
        let pane = self.agent_pane(name);
        self.edit(|state| {
            let agent = state["agents"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|a| a["pane_id"] == pane)
                .expect("agent must exist");
            let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
            agent["state_change_seq"] = json!(seq);
            agent["agent_status"] = json!("blocked");
            state["text"][&pane] = json!(dialog);
        });
    }
}
impl Herdr for Fake {
    fn call(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
    ) -> Result<CommandResult, RunnerError> {
        let action = command.argv[2].as_str();
        if matches!((command.argv[1].as_str(), action), ("pane", "split")) {
            assert_eq!(
                self.locks.load(Ordering::SeqCst),
                1,
                "fleet lock must cover pane creation"
            );
        }
        if matches!(
            (command.argv[1].as_str(), action),
            ("pane", "run")
                | ("pane", "read")
                | ("agent", "start" | "rename" | "get" | "prompt" | "send-keys")
        ) {
            assert_eq!(
                self.locks.load(Ordering::SeqCst),
                0,
                "no fleet lock during agent start, readiness, or prompt"
            );
        }
        self.calls.push(command.clone());
        self.fleet_held.push(self.locks.load(Ordering::SeqCst) != 0);
        if command.argv[1] == "pane" && action == "close" {
            if let Some(path) = &self.observe_on_pane_close {
                self.seen_at_pane_close.push(fs::read_to_string(path).ok());
            }
        }
        if command.argv[1] == "agent"
            && action == "list"
            && self.command_route
            && self.split_done
            && !self.detected_once
        {
            let state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
            let pane = state["panes"].as_array().unwrap().last().unwrap()["pane_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let agents = if self.claude_detect_delay > 0 {
                self.claude_detect_delay -= 1;
                Vec::new()
            } else {
                self.detected_once = true;
                vec![json!({"pane_id": pane, "agent_status": "unknown"})]
            };
            return Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(json!({"result": {"agents": agents}})),
                protocol_error: None,
            });
        }
        if action == "prompt" && self.stalled_prompts > 0 {
            self.stalled_prompts -= 1;
            return Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 1,
                stdout: String::new(),
                stderr: "injected stalled prompt".into(),
                payload: None,
                protocol_error: None,
            });
        }
        if command.argv[1] == "agent"
            && action == "list"
            && !self.called("agent", "start").is_empty()
        {
            match self.ready_after_lists {
                Some(0) => {
                    self.ready_after_lists = None;
                    self.edit(|state| {
                        state["agents"].as_array_mut().unwrap().last_mut().unwrap()
                            ["agent_status"] = json!("idle");
                    });
                }
                Some(left) => self.ready_after_lists = Some(left - 1),
                None => {}
            }
        }
        if action == "get" {
            self.gets_since_prompt += 1;
            if self.gets_since_prompt == 2 {
                if let Some(override_) = self.second_get_override.take() {
                    let name = command.argv[3].clone();
                    return Ok(match override_ {
                        GetOverride::Fail => CommandResult {
                            argv: command.argv.clone(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "injected get failure".into(),
                            payload: None,
                            protocol_error: None,
                        },
                        GetOverride::Working | GetOverride::Blocked => {
                            let pane = self.agent_pane(&name);
                            let status = if matches!(override_, GetOverride::Working) {
                                "working"
                            } else {
                                "blocked"
                            };
                            CommandResult {
                                argv: command.argv.clone(),
                                returncode: 0,
                                stdout: String::new(),
                                stderr: String::new(),
                                payload: Some(json!({"result": {"agent": {
                                    "name": name,
                                    "pane_id": pane,
                                    "agent_status": status,
                                    "state_change_seq": 0,
                                }}})),
                                protocol_error: None,
                            }
                        }
                    });
                }
            }
        }
        if action == "send-keys" {
            if let Some(mut error) = self.enter_error.take() {
                error.argv = command.argv.clone();
                return Ok(error);
            }
        }
        if action == "send-keys" && !self.enter_submits {
            return Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: None,
                protocol_error: None,
            });
        }
        // Submission-verification fixtures (card `20261106-b-19efc6`):
        // Intercept the original paste so the pane can sit stuck;
        // fake-herdr's send-keys then submits the pending composer.
        if action == "prompt" {
            self.prompted = true;
            // Second Critic HOLD `20261106-reviewer-f7aaf4` fixtures key
            // `second_get_override` off "the second `get` read after a
            // prompt send"; start counting fresh from every send.
            self.gets_since_prompt = 0;
            if self.drop_prompts > 0 {
                self.drop_prompts -= 1;
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if let Some(reads) = self.agy_menu_after_prompt.take() {
                self.agy_menu_reads = Some(reads);
                let pane = self.agent_pane(&command.argv[3]);
                let screen = if self.agy_menu_echoes_brief {
                    let chars: Vec<char> = command.argv[4].chars().collect();
                    let wrapped: Vec<String> = chars
                        .chunks(60)
                        .map(|row| format!("  {}", row.iter().collect::<String>()))
                        .collect();
                    format!("> {}\n\n{AGY_MENU}", wrapped.join("\n").trim_start())
                } else {
                    AGY_MENU.to_owned()
                };
                self.edit(|state| state["text"][&pane] = json!(screen));
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
            let name = &command.argv[3];
            let text = &command.argv[4];
            if !text.is_empty() && self.stuck_pastes > 0 {
                self.stuck_pastes -= 1;
                self.leave_pasted_and_unsubmitted(name, text);
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if self.leave_scrollback_ghost {
                self.leave_scrollback_ghost = false;
                self.leave_submitted_with_scrollback_and_fresh_composer(
                    name,
                    text,
                    "finish the remaining regression tests",
                );
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if self.leave_scrollback_ghost_echo {
                self.leave_scrollback_ghost_echo = false;
                self.leave_submitted_with_scrollback_and_fresh_composer(name, text, text);
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if let Some(dialog) = self.dialog_after_paste.take() {
                if self.dialog_after_paste_repeats > 0 {
                    self.dialog_after_paste_repeats -= 1;
                    self.dialog_after_paste = Some(dialog);
                }
                self.leave_dialog_after_paste(name, dialog);
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
        }
        if command.argv[1] == "pane" && action == "read" {
            match self.agy_menu_reads {
                Some(0) => {
                    self.agy_menu_reads = None;
                    let pane = command.argv[3].clone();
                    self.edit(|state| {
                        if let Some(agent) = state["agents"]
                            .as_array_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|a| a["pane_id"] == pane)
                        {
                            agent["agent_status"] = json!("working");
                        }
                    });
                }
                Some(left) => self.agy_menu_reads = Some(left - 1),
                None => {}
            }
            if let Some(left) = self.agy_ready_after_reads {
                let pane = command.argv[3].clone();
                if left > 0 {
                    self.agy_ready_after_reads = Some(left - 1);
                } else {
                    self.agy_ready_after_reads = None;
                    self.edit(|state| {
                        state["text"][&pane] = json!(AGY_IDLE);
                    });
                }
            }
            if let Some(left) = self.trust_clears_after_reads {
                let pane = command.argv[3].clone();
                let state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
                let showing = state["text"][&pane].as_str().is_some_and(|text| {
                    ["claude", "codex", "grok"]
                        .iter()
                        .any(|kind| start_screen(text, kind).is_some())
                });
                if showing && left > 0 {
                    self.trust_clears_after_reads = Some(left - 1);
                } else if showing {
                    self.trust_clears_after_reads = None;
                    if self.trust_clear_repeats > 0 {
                        self.trust_clear_repeats -= 1;
                        self.trust_clears_after_reads = Some(1);
                    }
                    self.edit(|state| {
                        if let Some(agent) = state["agents"]
                            .as_array_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|a| a["pane_id"] == pane)
                        {
                            let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
                            agent["state_change_seq"] = json!(seq);
                            agent["agent_status"] = json!("idle");
                            let ready = format!(
                                "Ready >\n{} \n",
                                composer_marker(agent["agent"].as_str().unwrap())
                            );
                            state["text"][&pane] = json!(ready);
                        }
                    });
                }
            }
        }
        if action == "start" && self.start_failures > 0 {
            self.start_failures -= 1;
            return Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 1,
                stdout: String::new(),
                stderr: "pane is not an available shell".into(),
                payload: None,
                protocol_error: None,
            });
        }
        if self.fail == Some(action)
            || (action == "read" && self.prompted && self.fail_reads_after_prompt)
        {
            return Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 1,
                stdout: String::new(),
                stderr: "injected failure".into(),
                payload: None,
                protocol_error: None,
            });
        }
        if action == "prompt" {
            // `self.prompted` is already set by the interception above;
            // only the real-delegate assertions remain here. A
            // `deliver_prompt_to` nudge/reprompt caller sends arbitrary
            // text with no brief path to check; only `dispatch`'s own
            // formatted brief-reading prompt names one in backticks.
            let prompt = &command.argv[4];
            if let Some(brief) = prompt.split('`').nth(1) {
                assert_eq!(fs::read_to_string(brief).unwrap(), "scoped task\n");
            }
            assert!(!command.argv.iter().any(|a| a == "--wait"));
        }
        let result = if self.subprocess {
            let mut redirected = command.clone();
            redirected.argv[0] = self.script.to_string_lossy().into_owned();
            mv_herdr::run::run(&redirected, Some(timeout))?
        } else {
            fake_in_process_call(&self.state, command)
        };
        // Command-routed Codex fixtures are detected as Claude by
        // the backend; use the launched kind's composer for them.
        if let Some(kind) = self
            .composer_kind
            .filter(|_| matches!(action, "prompt" | "send-keys") && result.ok())
        {
            let pane = self.agent_pane(&command.argv[3]);
            self.edit(|state| {
                if state["text"][&pane]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Task completed.\n"))
                {
                    let marker = composer_marker(kind);
                    state["text"][&pane] = json!(format!("Task completed.\n{marker} \n"));
                }
            });
        }
        if action == "split" {
            self.split_done = true;
        }
        if action == "start" || (command.argv[1] == "agent" && action == "rename") {
            let trust = self.trust;
            let blank = action == "start" && self.blank_starts > 0;
            self.blank_starts -= usize::from(blank);
            let entryless = action == "start" && self.entryless_starts > 0;
            self.entryless_starts -= usize::from(entryless);
            let unreadable = self.unreadable || blank;
            let banner = self.banner;
            let never_ready = self.never_ready;
            let agy_starting = self.agy_ready_after_reads.is_some();
            let composer_kind = self.composer_kind;
            self.edit(|state| {
                let agent = state["agents"].as_array_mut().unwrap().last_mut().unwrap();
                let pane = agent["pane_id"].as_str().unwrap().to_owned();
                if never_ready {
                    agent["agent_status"] = json!("working");
                }
                let ready = format!(
                    "Ready >\n{} \n",
                    composer_marker(
                        composer_kind.unwrap_or_else(|| agent["agent"].as_str().unwrap())
                    )
                );
                state["text"][pane] = json!(if trust {
                    "Do you trust the files in this folder?"
                } else if unreadable {
                    ""
                } else if agy_starting {
                    "Starting Antigravity..."
                } else {
                    banner.unwrap_or(&ready)
                });
                if entryless {
                    state["agents"].as_array_mut().unwrap().pop();
                }
            });
        }
        if action == "start" && self.start_not_ready {
            return Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 1,
                stdout: String::new(),
                stderr:
                    json!({"error": {"code": self.start_error_code, "message": "startup dialog"}})
                        .to_string(),
                payload: None,
                protocol_error: None,
            });
        }
        Ok(result)
    }
}

// --- Fake's in-process backend (card `20261117-b-29aedd`) --------------
//
// The command/response shapes `fake-herdr`'s own `State::execute`
// produces (crates/mv-herdr/src/bin/fake-herdr.rs), computed directly
// against the shared on-disk JSON state instead of spawning that
// binary as a subprocess for every call — the dominant cost of this
// module's test suite. `pane layout` is never implemented by
// `fake-herdr` either (confirmed by reading it: no such arm exists),
// so every dispatch through `fixture()`'s `Fake` already takes
// `Placement::Split(None, "right")` and never reaches `pane resize`
// (dispatch never calls `tab create` at all); only the actions below
// are ever exercised here.
// `Shape::record`/`Shape::envelope`/`pre_rename_agent` are reused
// directly from `mv_herdr::shapes` so record defaults, template
// fields, and shape validation stay identical to the real fake.

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("literal object").clone()
}

/// Field-for-field what `fake-herdr`'s own `State::default()` writes
/// on its first mutating call.
fn default_fake_state() -> Value {
    json!({
        "workspaces": Shape::Workspace.records(),
        "panes": Shape::Pane.records(),
        "agents": Shape::Agent.records(),
        "tabs": Shape::Tab.records(),
        "next_pane": 100,
        "next_workspace": 100,
        "sequence": 5000,
        "text": {},
        "pending_text": [],
        "pending_prompts": {},
    })
}

fn load_fake_state(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(default_fake_state)
}

fn save_fake_state(path: &Path, state: &Value) {
    fs::write(path, serde_json::to_vec(state).unwrap()).unwrap();
}

pub(super) fn fake_pane_index(state: &Value, id: &str) -> Option<usize> {
    state["panes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|p| p["pane_id"] == id)
}

pub(super) fn fake_agent_index(state: &Value, name: &str) -> Option<usize> {
    state["agents"]
        .as_array()
        .unwrap()
        .iter()
        .position(|a| a["name"] == name || a["pane_id"] == name)
}

fn fake_err(argv: &[String], message: impl Into<String>) -> CommandResult {
    CommandResult {
        argv: argv.to_vec(),
        returncode: 1,
        stdout: String::new(),
        stderr: json!({"error": {"code": "fake_herdr_error", "message": message.into()}})
            .to_string(),
        payload: None,
        protocol_error: None,
    }
}

fn fake_ok_json(argv: &[String], group: &str, action: &str, fields: Value) -> CommandResult {
    let mut result = object(fields);
    result.insert("type".into(), json!(format!("{group}_{action}")));
    CommandResult {
        argv: argv.to_vec(),
        returncode: 0,
        stdout: String::new(),
        stderr: String::new(),
        payload: Some(json!({"id": format!("cli:{group}:{action}"), "result": result})),
        protocol_error: None,
    }
}

fn fake_ok_text(argv: &[String], text: impl Into<String>) -> CommandResult {
    CommandResult {
        argv: argv.to_vec(),
        returncode: 0,
        stdout: text.into(),
        stderr: String::new(),
        payload: None,
        protocol_error: None,
    }
}

/// Mirrors `fake-herdr`'s `classify_command_route`: a command-routed
/// (vendor-CLI wrapper) script gets a nameless, `agent_status:
/// "unknown"` stub agent that a later `agent rename` claims; the
/// non-command dispatch's own `cd ...`/`cd ... && unset ...` script
/// never does.
fn fake_classify_command_route(state: &mut Value, pane_index: usize, script: &str) {
    let status = match script.split_once("&& ") {
        Some((_, rest)) if !rest.starts_with("unset ") => "unknown",
        Some(_) => return,
        None if !script.starts_with("cd ") => "idle",
        None => return,
    };
    let pane = state["panes"][pane_index].clone();
    let pane_id = pane["pane_id"].as_str().unwrap().to_owned();
    if fake_agent_index(state, &pane_id).is_some() {
        return;
    }
    let sequence = state["sequence"].as_u64().unwrap() + 1;
    state["sequence"] = json!(sequence);
    let agent = pre_rename_agent(object(json!({
        "pane_id": pane_id, "agent_status": status,
        "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
        "cwd": pane["cwd"], "foreground_cwd": pane["foreground_cwd"],
        "focused": pane["focused"], "terminal_id": pane["terminal_id"],
        "state_change_seq": sequence,
    })))
    .expect("fixture agent override must match the Herdr agent shape");
    state["agents"].as_array_mut().unwrap().push(agent);
}

/// Mirrors `fake-herdr`'s `brief_path`: the first backtick- or
/// whitespace-delimited token naming an existing `brief.md`.
fn fake_brief_path(prompt: &str) -> Option<PathBuf> {
    prompt
        .split('`')
        .chain(prompt.split_whitespace())
        .find_map(|token| {
            let path = Path::new(token.trim_end_matches(['.', ',']).trim_matches(['"', '\'']));
            (path.file_name().is_some_and(|name| name == "brief.md") && path.is_file())
                .then(|| path.to_owned())
        })
}

/// Mirrors `fake-herdr`'s `complete_prompt`: settles the agent at
/// `done`, advances its sequence, and — only when `prompt` names an
/// existing `brief.md` — writes the sibling `result.md`/`status` a
/// real dispatch's own prompt text would have the agent write.
fn fake_complete_prompt(state: &mut Value, index: usize, prompt: &str) -> Value {
    if let Some(brief) = fake_brief_path(prompt) {
        if let Some(parent) = brief.parent() {
            let _ = fs::write(
                parent.join("result.md"),
                "# Fake Herdr result\n\nTask completed.\n",
            );
            let _ = fs::write(parent.join("status"), "done\n");
        }
    }
    let sequence = state["sequence"].as_u64().unwrap() + 1;
    state["sequence"] = json!(sequence);
    state["agents"][index]["agent_status"] = json!("done");
    state["agents"][index]["state_change_seq"] = json!(sequence);
    state["agents"][index]["completion_seq"] = json!(sequence);
    let pane_id = state["agents"][index]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let kind = state["agents"][index]["agent"].as_str().unwrap();
    state["text"][&pane_id] = json!(format!("Task completed.\n{} \n", composer_marker(kind)));
    if let Some(pane_index) = fake_pane_index(state, &pane_id) {
        state["panes"][pane_index]["agent_status"] = json!("done");
    }
    state["agents"][index].clone()
}

/// `Fake`'s default [`Herdr::call`] backend: every action it does not
/// itself intercept, computed in-process against `state` instead of
/// through the real `fake-herdr` subprocess. Assumes (as every
/// fixture name, pane id, and prompt text in this module's tests
/// does) that no positional value looks like a flag, so each
/// command's own argv positions (established by `mv_herdr::argv`'s
/// non-flag-name branch) can be read directly rather than reparsed.
fn fake_in_process_call(state_path: &Path, command: &HerdrCommand) -> CommandResult {
    let argv = &command.argv;
    let group = argv[1].as_str();
    let action = argv[2].as_str();
    let mut state = load_fake_state(state_path);
    let result = match (group, action) {
        ("pane", "split") => {
            let mut pane_opt = None;
            let mut focus = false;
            let mut cwd = String::new();
            let mut i = 3;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--pane" => {
                        pane_opt = Some(argv[i + 1].clone());
                        i += 2;
                    }
                    "--current" => i += 1,
                    "--direction" => i += 2,
                    "--cwd" => {
                        cwd = argv[i + 1].clone();
                        i += 2;
                    }
                    "--env" => i += 2,
                    "--focus" => {
                        focus = true;
                        i += 1;
                    }
                    "--no-focus" => i += 1,
                    _ => i += 1,
                }
            }
            let parent_index = match &pane_opt {
                Some(id) => fake_pane_index(&state, id),
                None => {
                    let panes = state["panes"].as_array().unwrap();
                    panes
                        .iter()
                        .position(|p| p["focused"] == true)
                        .or(if panes.is_empty() { None } else { Some(0) })
                }
            };
            let Some(parent_index) = parent_index else {
                return fake_err(argv, "no current pane");
            };
            let parent = state["panes"][parent_index].clone();
            let workspace = parent["workspace_id"].as_str().unwrap().to_owned();
            let mut next_pane = state["next_pane"].as_u64().unwrap();
            let mut id;
            loop {
                id = format!("{workspace}:p{next_pane}");
                next_pane += 1;
                if fake_pane_index(&state, &id).is_none() {
                    break;
                }
            }
            state["next_pane"] = json!(next_pane);
            let pane = Shape::Pane
                .record(object(json!({
                    "pane_id": id, "workspace_id": workspace, "tab_id": parent["tab_id"],
                    "cwd": cwd, "focused": focus,
                    "agent_status": "unknown", "revision": 0, "terminal_id": format!("fake-{id}"),
                })))
                .expect("fixture pane override must match the Herdr pane shape");
            if focus {
                for existing in state["panes"].as_array_mut().unwrap() {
                    existing["focused"] = json!(false);
                }
            }
            state["panes"].as_array_mut().unwrap().push(pane.clone());
            fake_ok_json(argv, "pane", "split", json!({"pane": pane}))
        }
        ("pane", "list") => {
            let panes = state["panes"].clone();
            fake_ok_json(argv, "pane", "list", json!({"panes": panes}))
        }
        ("pane", "get") => {
            let id = &argv[3];
            match fake_pane_index(&state, id) {
                Some(i) => fake_ok_json(argv, "pane", "get", json!({"pane": state["panes"][i]})),
                None => fake_err(argv, format!("pane not found: {id}")),
            }
        }
        ("pane", "rename") => {
            let (id, label) = (&argv[3], &argv[4]);
            match fake_pane_index(&state, id) {
                Some(i) => {
                    state["panes"][i]["label"] = json!(label);
                    fake_ok_text(argv, "")
                }
                None => fake_err(argv, format!("pane not found: {id}")),
            }
        }
        ("pane", "close") => {
            let id = &argv[3];
            match fake_pane_index(&state, id) {
                Some(i) => {
                    state["panes"].as_array_mut().unwrap().remove(i);
                    state["agents"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|a| a["pane_id"] != *id);
                    state["text"].as_object_mut().unwrap().remove(id);
                    fake_ok_text(argv, "")
                }
                None => fake_err(argv, format!("pane not found: {id}")),
            }
        }
        ("pane", "run") => {
            let (id, script) = (&argv[3], &argv[4]);
            match fake_pane_index(&state, id) {
                Some(i) => {
                    fake_classify_command_route(&mut state, i, script);
                    fake_ok_text(argv, "")
                }
                None => fake_err(argv, format!("pane not found: {id}")),
            }
        }
        ("pane", "read") => {
            let id = &argv[3];
            match fake_pane_index(&state, id) {
                Some(_) => {
                    let text = state["text"]
                        .get(id)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    fake_ok_text(argv, text)
                }
                None => fake_err(argv, format!("pane not found: {id}")),
            }
        }
        ("agent", "start") => {
            let name = argv[3].clone();
            let mut kind = String::new();
            let mut pane_id = String::new();
            let mut i = 4;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--kind" => {
                        kind = argv[i + 1].clone();
                        i += 2;
                    }
                    "--pane" => {
                        pane_id = argv[i + 1].clone();
                        i += 2;
                    }
                    "--timeout" => i += 2,
                    _ => break,
                }
            }
            if state["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["name"] == name || a["pane_id"] == pane_id)
            {
                fake_err(argv, format!("agent name or pane already occupied: {name}"))
            } else if let Some(pane_index) = fake_pane_index(&state, &pane_id) {
                let sequence = state["sequence"].as_u64().unwrap() + 1;
                state["sequence"] = json!(sequence);
                state["panes"][pane_index]["agent"] = json!(kind);
                state["panes"][pane_index]["agent_status"] = json!("idle");
                state["text"][&pane_id] = json!(format!("Ready >\n{} \n", composer_marker(&kind)));
                let pane = state["panes"][pane_index].clone();
                let agent = Shape::Agent
                    .record(object(json!({
                        "name": name, "agent": kind, "agent_status": "idle", "pane_id": pane_id,
                        "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
                        "cwd": pane["cwd"], "foreground_cwd": pane["foreground_cwd"],
                        "focused": pane["focused"], "terminal_id": pane["terminal_id"],
                        "state_change_seq": sequence,
                    })))
                    .expect("fixture agent override must match the Herdr agent shape");
                state["agents"].as_array_mut().unwrap().push(agent.clone());
                fake_ok_json(argv, "agent", "start", json!({"agent": agent}))
            } else {
                fake_err(argv, format!("pane not found: {pane_id}"))
            }
        }
        ("agent", "rename") => {
            let (target, name) = (argv[3].clone(), argv[4].clone());
            if state["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["name"] == name)
            {
                fake_err(argv, format!("agent already exists: {name}"))
            } else if let Some(index) = fake_agent_index(&state, &target) {
                state["agents"][index]["name"] = json!(name);
                state["agents"][index]["agent_status"] = json!("idle");
                let pane_id = state["agents"][index]["pane_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                if let Some(pane_index) = fake_pane_index(&state, &pane_id) {
                    state["panes"][pane_index]["agent_status"] = json!("idle");
                }
                let kind = state["agents"][index]["agent"].as_str().unwrap();
                state["text"][&pane_id] = json!(format!("Ready >\n{} \n", composer_marker(kind)));
                fake_ok_text(argv, "")
            } else {
                // Command-routed accounts run a wrapper in a pane, then
                // rename it: `target` is the pane id `fake-herdr` never
                // classified.
                let start_argv = vec![
                    argv[0].clone(),
                    "agent".into(),
                    "start".into(),
                    name,
                    "--kind".into(),
                    "claude".into(),
                    "--pane".into(),
                    target,
                ];
                save_fake_state(state_path, &state);
                let start = fake_in_process_call(
                    state_path,
                    &HerdrCommand {
                        argv: start_argv,
                        ..command.clone()
                    },
                );
                return if start.ok() {
                    fake_ok_text(argv, "")
                } else {
                    start
                };
            }
        }
        ("agent", "get") => {
            let name = &argv[3];
            match fake_agent_index(&state, name) {
                Some(i) => fake_ok_json(argv, "agent", "get", json!({"agent": state["agents"][i]})),
                None => fake_err(argv, format!("agent not found: {name}")),
            }
        }
        ("agent", "list") => {
            let agents = state["agents"].clone();
            fake_ok_json(argv, "agent", "list", json!({"agents": agents}))
        }
        ("agent", "prompt") => {
            let (name, text) = (argv[3].clone(), argv[4].clone());
            match fake_agent_index(&state, &name) {
                Some(_) if text.is_empty() => fake_err(argv, "agent prompt must not be empty"),
                Some(index) => {
                    let agent = fake_complete_prompt(&mut state, index, &text);
                    fake_ok_json(argv, "agent", "prompt", json!({"agent": agent}))
                }
                None => fake_err(argv, format!("agent not found: {name}")),
            }
        }
        ("agent", "send-keys") => {
            let name = &argv[3];
            match fake_agent_index(&state, name) {
                Some(index) => {
                    let pane_id = state["agents"][index]["pane_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let pending = state["pending_prompts"]
                        .as_object_mut()
                        .unwrap()
                        .remove(&pane_id);
                    match pending.and_then(|v| v.as_str().map(str::to_owned)) {
                        Some(prompt) => {
                            let agent = fake_complete_prompt(&mut state, index, &prompt);
                            fake_ok_json(argv, "agent", "send-keys", json!({"agent": agent}))
                        }
                        None => fake_ok_text(argv, ""),
                    }
                }
                None => fake_err(argv, format!("agent not found: {name}")),
            }
        }
        _ => fake_err(argv, format!("unsupported command: {group} {action}")),
    };
    save_fake_state(state_path, &state);
    result
}

pub(super) fn fixture() -> (Sandbox, Store, Fake) {
    fixture_in(Sandbox::new())
}

pub(super) fn fixture_in(sandbox: Sandbox) -> (Sandbox, Store, Fake) {
    let locks = Arc::new(AtomicU8::new(0));
    let state = sandbox.0.join("herdr.json");
    let script = sandbox.0.join("isolated-herdr");
    let config = sandbox.0.join("config");
    let runtime = sandbox.0.join("runtime");
    fs::create_dir(&config).unwrap();
    fs::create_dir(&runtime).unwrap();
    // The wrapper exports isolated state/HOME for the real fake executable.
    // Process-global environment is never changed by parallel unit tests.
    crate::usage::test_scripts::write_script(&script, format!("#!/bin/sh\nexport HERDR_BIN_PATH={}\nexport MV_FAKE_HERDR_STATE={}\nexport HOME={}\nexport HERDR_PLUGIN_CONFIG_DIR={}\nexport HERDR_PLUGIN_STATE_DIR={}\nexec {} \"$@\"\n",
        quote(&fake_binary().to_string_lossy()), quote(&state.to_string_lossy()), quote(&sandbox.0.to_string_lossy()),
        quote(&config.to_string_lossy()), quote(&runtime.to_string_lossy()), quote(&fake_binary().to_string_lossy())), 0o700);
    let cwd = sandbox.0.join("writer's lane");
    let launch = PreparedLaunch {
        project_root: sandbox.0.clone(),
        project: "sandbox".into(),
        cwd: cwd.clone(),
        task_id: "20261102-builder-abcdef".into(),
        agent_name: "example-builder".into(),
        role: "builder".into(),
        kind: "codex".into(),
        model: "test-model".into(),
        seat: "test-seat".into(),
        brief: "scoped task\n".into(),
        native_args: argv::native_args("test-model", "codex", Some("high"), &cwd),
        environment: vec![
            ("CODEX_HOME".into(), config.to_string_lossy().into_owned()),
            (
                "MULTIVERSE_STATE_DIR".into(),
                runtime.to_string_lossy().into_owned(),
            ),
            (
                "HERDR_BIN_PATH".into(),
                script.to_string_lossy().into_owned(),
            ),
        ],
        clear_auth: vec!["OPENAI_API_KEY".into()],
        command: None,
    };
    let store = Store {
        launch,
        lane_env_file: None,
        reader_sandbox: None,
        ssh_guard: None,
        lane_env_released: 0,
        tentative: true,
        lane_stands: true,
        prepare_failed: false,
        prepared_under_fleet: Vec::new(),
        created_lane: false,
        trust: None,
        hub_root: Ok(None),
        locks: locks.clone(),
        released: 0,
        setup_failed: false,
        release_failed: false,
        routing_failed: false,
        taken: HashSet::new(),
        warnings: Vec::new(),
        admission_failed: false,
        halt_failed: false,
        keep_on_failure: true,
        // Zero by default so a persistently-failing `agent start` fails
        // fast instead of spinning for Python's real 5-second budget;
        // a test exercising the retry itself overrides this upward.
        shell_retry: Duration::ZERO,
        // Off unless a test is about the start-screen extension.
        screen_wait: Duration::ZERO,
        always_agent_start: true,
        dispatched: Vec::new(),
        launch_ids: Vec::new(),
        started: Vec::new(),
        panes: Vec::new(),
        panes_fails: false,
        failed_to_start: Vec::new(),
        failed_to_start_fails: false,
        trips: Vec::new(),
        trip_fails: false,
        notes: Vec::new(),
        signal: Arc::new(AtomicUsize::new(0)),
        holds_released: 0,
        holding: false,
        interrupt_setup: false,
        interrupt_started: false,
    };
    let fake = Fake {
        script,
        state,
        locks,
        subprocess: false,
        calls: Vec::new(),
        fleet_held: Vec::new(),
        fail: None,
        trust: false,
        unreadable: false,
        fail_reads_after_prompt: false,
        prompted: false,
        stalled_prompts: 0,
        start_not_ready: false,
        start_error_code: "agent_not_ready",
        never_ready: false,
        ready_after_lists: None,
        start_failures: 0,
        blank_starts: 0,
        entryless_starts: 0,
        command_route: false,
        claude_detect_delay: 0,
        split_done: false,
        detected_once: false,
        banner: None,
        stuck_pastes: 0,
        stuck_composer_text: None,
        composer_kind: None,
        enter_submits: true,
        enter_error: None,
        leave_scrollback_ghost: false,
        leave_scrollback_ghost_echo: false,
        dialog_after_paste: None,
        dialog_after_paste_repeats: 0,
        trust_clears_after_reads: None,
        trust_clear_repeats: 0,
        second_get_override: None,
        gets_since_prompt: 0,
        agy_ready_after_reads: None,
        drop_prompts: 0,
        agy_menu_after_prompt: None,
        agy_menu_echoes_brief: false,
        agy_menu_reads: None,
        observe_on_pane_close: None,
        seen_at_pane_close: Vec::new(),
    };
    (sandbox, store, fake)
}
pub(super) fn timing() -> Timing {
    Timing {
        readiness: Duration::ZERO,
        prompt: Duration::ZERO,
        poll: Duration::ZERO,
    }
}

pub(super) fn closed_panes(fake: &Fake) -> Vec<&str> {
    fake.called("pane", "close")
        .into_iter()
        .map(|call| call.argv[3].as_str())
        .collect()
}

pub(super) fn evidence(store: &Store, name: &str) -> Option<String> {
    fs::read_to_string(
        store
            .launch
            .project_root
            .join(".multiverse/evidence")
            .join(format!("{}-{name}.txt", store.launch.task_id)),
    )
    .ok()
}

/// [`Fake`], with the dispatch interrupted right after the first call
/// of `at` returns.
pub(super) struct InterruptAfter {
    pub(super) fake: Fake,
    at: (&'static str, &'static str),
    signal: Arc<AtomicUsize>,
    /// How many calls had been made once it was interrupted.
    interrupted_at: Option<usize>,
}
impl InterruptAfter {
    pub(super) fn new(store: &Store, fake: Fake, at: (&'static str, &'static str)) -> Self {
        Self {
            fake,
            at,
            signal: store.signal.clone(),
            interrupted_at: None,
        }
    }
    /// `group action target` of every call after the interrupt.
    pub(super) fn calls_after(&self) -> Vec<String> {
        let from = self.interrupted_at.expect("the interrupt was never sent");
        self.fake.calls[from..]
            .iter()
            .map(|call| call.argv[1..].join(" "))
            .collect()
    }
}
impl Herdr for InterruptAfter {
    fn call(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
    ) -> Result<CommandResult, RunnerError> {
        let result = self.fake.call(command, timeout);
        if self.interrupted_at.is_none()
            && command.argv[1] == self.at.0
            && command.argv[2..].iter().any(|arg| arg == self.at.1)
        {
            self.signal.store(15, Ordering::SeqCst);
            self.interrupted_at = Some(self.fake.calls.len());
        }
        result
    }
}

pub(super) fn assert_interrupted(store: &Store, error: &RunnerError, pane: &str) {
    assert!(matches!(error, RunnerError::Interrupted), "{error:?}");
    assert!(store.started.is_empty());
    assert_eq!(store.failed_to_start.len(), 1);
    let (_, recorded_pane, reason) = &store.failed_to_start[0];
    assert_eq!(recorded_pane, pane);
    assert_eq!(reason, "dispatch interrupted");
    assert_eq!(store.released, 1);
    assert_eq!(store.holds_released, 1);
    assert_eq!(store.locks.load(Ordering::SeqCst), 0);
}

// --- Task `20261225-builder-440360`: a trust or permission screen counts
// as still starting, and earns one bounded extension of the start check.

/// Every start screen recognised, per vendor.
pub(super) const START_SCREENS: &[(&str, &str, StartScreen)] = &[
    (
        "claude",
        include_str!("../../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
        StartScreen::FolderTrust,
    ),
    (
        "claude",
        include_str!("../../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt"),
        StartScreen::Permission,
    ),
    ("codex", CODEX_TRUST, StartScreen::FolderTrust),
    ("codex", CODEX_APPROVAL, StartScreen::Permission),
    ("grok", GROK_TRUST, StartScreen::FolderTrust),
    ("grok", GROK_APPROVAL, StartScreen::Permission),
];
pub(super) const CODEX_TRUST: &str =
    include_str!("../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt");
pub(super) const CODEX_APPROVAL: &str =
    include_str!("../../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt");
pub(super) const GROK_APPROVAL: &str =
    include_str!("../../../../tests/fixtures/sandbox-dialog/grok-reviewer-tool-approval.txt");

/// `launch.sh` exactly as `write_launch_script` writes it for `line`.
pub(super) fn guarded_launch_script(launch: &PreparedLaunch, line: &str) -> String {
    let guard = lane_guard_dir(launch).unwrap();
    format!("{}\n{line}\n", lane_guard_setup_line(&guard))
}

/// A Codex screen with a person's unsent text in the input box.
pub(super) const HALF_TYPED: &str = "Ready >\n› half a line\n\n  sample-model · 90% left\n";

// --- Card `20261122-b-1961a6`: grok's first-run folder-trust dialog
// ("Do you trust the contents of this directory? y/n") is
// needs-attention, never failed while it is up, and the brief is
// (re-)delivered once a later read shows it cleared. ---

pub(super) const GROK_TRUST: &str =
    include_str!("../../../../tests/fixtures/sandbox-dialog/grok-trust-directory.txt");

/// A readiness budget long enough for the trust-clear wait to take its
/// second read; every other budget stays zero, as in [`timing`].
pub(super) fn trust_clear_timing() -> Timing {
    Timing {
        readiness: Duration::from_secs(5),
        prompt: Duration::ZERO,
        poll: Duration::ZERO,
    }
}

pub(super) fn grok_fixture() -> (Sandbox, Store, Fake) {
    let (sandbox, mut store, fake) = fixture();
    store.launch.kind = "grok".into();
    (sandbox, store, fake)
}

// --- Card `20261204-b-5c4414`: wait for Antigravity's idle prompt
// before the first brief, verify delivery, retry once, and never
// answer a trust dialog. Codex/claude/grok argv is unchanged. ---

pub(super) const AGY_IDLE: &str =
    include_str!("../../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");

// Observed startup footer excerpt reported in card `20261204-b-693616`
// and this task's brief; unlike AGY_IDLE, it has no lone `>` line.
pub(super) const AGY_STARTUP_FOOTER: &str = "  ? for shortcuts\n  Auto mode\n";

// Antigravity 1.5.24's single-line composer, without a shortcuts footer.
pub(super) const AGY_INLINE_AUTO_MODE: &str = "Antigravity CLI\n\n  > Auto mode\n";

// Sanitized Antigravity 1.5.25 idle screen from card `20261205-b-bcbb27`.
pub(super) const AGY_1_5_25_IDLE: &str = r"      ▄▀▀▄        Antigravity CLI 1.5.25
     ▀▀▀▀▀▀       user@example.com (Plan)
    ▀▀▀▀▀▀▀▀      Gemini 4 Neon (High)
   ▄▀▀    ▀▀▄     ~/Code/example
  ▄▀▀      ▀▀▄

────────────────────────────────────────────────────────────
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)
────────────────────────────────────────────────────────────
? for shortcuts                                    auto · Gemini 4 Neon · high · AI Credits: 2000
";

pub(super) const AGY_TRUST: &str = "Do you trust the contents of this project?\n\n\
         > Yes, I trust this folder\n  No, I don't trust this folder\n";

// Sanitized Antigravity 1.5.25 screen a few seconds after it accepted
// a brief (card `20261206-b-f80020`, task f420d2's pane capture): its
// generating footer contains `esc to cancel` alongside session telemetry
// and a live braille spinner above the composer.
pub(super) const AGY_GENERATING: &str = "● Explored 1 file (brief.md) (ctrl+o to expand)

  I've read the task brief and will now inspect the layout.

● Ran (git status && ls -la) (ctrl+o to expand)
⣾  Target scope strictly restricts modifications to documentation files... 4s
─────────────────────────────────────────────────────────────────────────────
>
─────────────────────────────────────────────────────────────────────────────
esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000
";

pub(super) const AGY_MENU: &str = "? Select a mode\n\
         > Auto mode\n  Review mode\n\n\
         Enter to select · ↑/↓ to navigate · Esc to cancel\n";

pub(super) const AGY_MENU_ESC_ONLY: &str = "? Search commands\n\
         > /model\n  /help\n\n\
         Esc to cancel\n";

pub(super) fn agy_fixture() -> (Sandbox, Store, Fake) {
    let (sandbox, mut store, mut fake) = fixture();
    store.launch.kind = "antigravity".into();
    store
        .launch
        .environment
        .retain(|(key, _)| key == "MULTIVERSE_STATE_DIR");
    store.launch.environment.push((
        "HOME".into(),
        sandbox.0.join("home").to_string_lossy().into(),
    ));
    store.launch.cwd = store
        .launch
        .project_root
        .join(".multiverse/worktrees")
        .join(&store.launch.task_id);
    store.launch.native_args =
        argv::native_args("test-model", "antigravity", Some("high"), &store.launch.cwd);
    fake.banner = Some(AGY_IDLE);
    (sandbox, store, fake)
}

pub(super) fn seed_agy_settings(sandbox: &Sandbox, folders: Value) -> (PathBuf, Vec<u8>) {
    let path = sandbox.0.join("home/.gemini/antigravity-cli/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = serde_json::to_vec(&json!({
        "trustedWorkspaces": folders, "model": "preserve-me",
        "permissions": {"deny": ["write_file(.env)"]}
    }))
    .unwrap();
    fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

pub(super) fn start_native_args(fake: &Fake) -> Vec<String> {
    let start = fake.called("agent", "start")[0];
    let boundary = start.argv.iter().position(|s| s == "--").unwrap();
    start.argv[boundary + 1..].to_vec()
}

// --- Vendor exhaustion/dialog wiring (card `20261103-b-566e90`'s
// runner half): `limits::classify`/`blocking_prompt::classify_prompt`
// reused from the readiness/first-prompt path
// (`refuse_if_parked_on_dialog`) and the dispatch-failure path (the
// `trip_breaker` call in `dispatch`'s own `if let Err(error) = &attempt`
// block), against the same captured fixtures `health.rs` and
// `blocking_prompt.rs`/`limits.rs` already pin. One fixture per vendor. ---

pub(super) const CODEX_EXHAUSTED: &str =
    include_str!("../../../../tests/fixtures/rate-limit/codex-out-of-credits.txt");

pub(super) const CODEX_MODEL_SWITCH: &str =
    include_str!("../../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt");

pub(super) const GROK_EXHAUSTED: &str =
    include_str!("../../../../tests/fixtures/rate-limit/grok-weekly-limit-reached.txt");

/// Fixed-width character wrap, oblivious to word boundaries — a
/// composer box reflows whatever is typed at its own fixed inner
/// width, including straight through the middle of one of the brief's
/// three un-spaced, backtick-quoted paths, which routinely run longer
/// than `width` on their own. Every row is bordered like grok's own
/// boxed composer (`tests/fixtures/rate-limit/grok-weekly-quota-
/// remaining.txt`), which claude shares (`composer_marker`); the first
/// row opens with `kind`'s own marker.
pub(super) fn boxed_composer(prompt: &str, kind: &str, width: usize) -> String {
    let marked: Vec<char> = format!("{} {prompt}", composer_marker(kind))
        .chars()
        .collect();
    let border = "─".repeat(width + 2);
    let mut out = format!("╭{border}╮\n");
    let mut i = 0;
    while i < marked.len() {
        let end = (i + width).min(marked.len());
        let row: String = marked[i..end].iter().collect();
        out.push_str(&format!("│ {row:<width$} │\n"));
        i = end;
    }
    out.push_str(&format!("╰{border}╯"));
    out
}
