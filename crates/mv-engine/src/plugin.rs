//! The rules behind the hidden `multiverse plugin` commands, which do what
//! `scripts/plugin-action.sh` (with `warn-version-drift.sh`),
//! `inspect-task.sh`, `reclaim-preview.sh`, `open-dashboard.sh`,
//! `open-pickers.sh`, `dashboard-pane.sh`, `pickers-pane.sh` and
//! `reconcile-event.sh` do. Exit codes, texts and exported values are the
//! scripts' own; `scripts/tests/test_plugin_parity.py` compares the two.
//! The plugin manifest calls these commands; the scripts stay for one more release.
//!
//! A managed action uses only the directories Herdr names. There is no
//! fallback to another configuration, which could select another fleet.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR_STR};

use mv_herdr::argv::{self, HerdrCommand};
use mv_herdr::listing::readable_panes;
use mv_herdr::run::refuses_real_herdr;
use mv_state::event_debounce::whole_number;
use regex::Regex;

pub const CONFIG_DIR_ENV: &str = "HERDR_PLUGIN_CONFIG_DIR";
pub const STATE_DIR_ENV: &str = "HERDR_PLUGIN_STATE_DIR";
pub const PLUGIN_ROOT_ENV: &str = "HERDR_PLUGIN_ROOT";
pub const CONTEXT_ENV: &str = "HERDR_PLUGIN_CONTEXT_JSON";
pub const EVENT_ENV: &str = "HERDR_PLUGIN_EVENT";
pub const EVENT_PAYLOAD_ENV: &str = "HERDR_PLUGIN_EVENT_JSON";
pub const PANE_ID_ENV: &str = "HERDR_PANE_ID";
/// Seconds in which a second event for the same task does nothing; 0 turns
/// that off.
pub const DEBOUNCE_ENV: &str = "MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS";
/// Set for the later runs of one action, so that only the first one warns
/// about a version mismatch.
pub const VERSION_CHECKED_ENV: &str = "MULTIVERSE_PLUGIN_VERSION_CHECKED";

const MANIFEST: &str = "herdr-plugin.toml";
/// `id` in the manifest.
const PLUGIN_ID: &str = "multiverse";
/// The two events in the manifest.
const STATUS_CHANGED: &str = "pane.agent_status_changed";
const PANE_EXITED: &str = "pane.exited";
const DEFAULT_DEBOUNCE: u64 = 5;

/// A plugin command that stops before it runs anything: exit 3, with this
/// text on stderr.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Refusal(String);

/// What Herdr and the system told this process about how it was started.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub config_dir: Option<OsString>,
    pub state_dir: Option<OsString>,
    pub plugin_root: Option<OsString>,
    pub argv0: Option<OsString>,
    pub pwd: Option<OsString>,
    pub cwd: Option<PathBuf>,
    pub current_exe: Option<PathBuf>,
}

/// One managed action, ready to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedAction {
    /// The plugin checkout.
    pub root: PathBuf,
    /// `bin/multiverse` in that checkout, spelled as the seeds store it.
    pub binary: PathBuf,
    /// Variables to set, or with `None` to remove. They always replace an
    /// inherited value.
    pub vars: Vec<(&'static str, Option<OsString>)>,
}

impl Launch {
    pub fn from_process() -> Self {
        Self {
            config_dir: std::env::var_os(CONFIG_DIR_ENV),
            state_dir: std::env::var_os(STATE_DIR_ENV),
            plugin_root: std::env::var_os(PLUGIN_ROOT_ENV),
            argv0: std::env::args_os().next(),
            pwd: std::env::var_os("PWD"),
            cwd: std::env::current_dir().ok(),
            current_exe: std::env::current_exe().ok(),
        }
    }

    /// The environment for the action whose first word is `first_word`.
    pub fn action(&self, first_word: Option<&OsStr>) -> Result<ManagedAction, Refusal> {
        let (config, state_dir) = self.fleet("plugin-action")?;
        // `import-python` puts config.toml there, so it alone runs without it.
        let needs_config = first_word.is_none_or(|word| word != "import-python");
        if needs_config && !readable_file(Path::new(&config)) {
            return Err(Refusal(format!(
                "plugin-action: configure {} first (herdr plugin config-dir multiverse); \
                 see docs/install.md",
                Path::new(&config).display()
            )));
        }
        self.managed(config, state_dir, !may_write(first_word))
    }

    /// The state directory for `plugin event`, or `None` where it has nothing
    /// to do: before the first configuration, and outside a checkout. Herdr
    /// sends events all the time, so neither is worth a message.
    pub fn event_state_dir(&self) -> Result<Option<PathBuf>, Refusal> {
        let (config, state_dir) = self.fleet("reconcile-event")?;
        let ready = readable_file(Path::new(&config)) && self.root().is_some();
        Ok(ready.then(|| PathBuf::from(state_dir)))
    }

    /// The environment for one run of `plugin event`.
    pub fn event_step(&self, step: EventStep<'_>) -> Result<ManagedAction, Refusal> {
        let (config, state_dir) = self.fleet("reconcile-event")?;
        self.managed(config, state_dir, step.is_read_only())
    }

    /// `config.toml` and the state directory, both as Herdr names them.
    fn fleet(&self, command: &str) -> Result<(OsString, &OsStr), Refusal> {
        let config_dir = absolute_dir(command, CONFIG_DIR_ENV, self.config_dir.as_deref())?;
        let state_dir = absolute_dir(command, STATE_DIR_ENV, self.state_dir.as_deref())?;
        // Appended as text: `Path::join` would drop a doubled separator that
        // the script keeps.
        let mut config = config_dir.to_owned();
        config.push(MAIN_SEPARATOR_STR);
        config.push("config.toml");
        Ok((config, state_dir))
    }

    fn managed(
        &self,
        config: OsString,
        state_dir: &OsStr,
        read_only: bool,
    ) -> Result<ManagedAction, Refusal> {
        let root = self.checkout()?;
        let binary = binary_in(&root);
        let vars = vec![
            ("MULTIVERSE_CONFIG", Some(config)),
            ("MULTIVERSE_STATE_DIR", Some(state_dir.to_owned())),
            ("MULTIVERSE_INVOCATION", Some(shell_invocation(&binary)?)),
            (
                "MULTIVERSE_READ_ONLY",
                read_only.then(|| OsString::from("1")),
            ),
        ];
        Ok(ManagedAction { root, binary, vars })
    }

    /// The plugin checkout this program belongs to, or why there is none.
    pub fn checkout(&self) -> Result<PathBuf, Refusal> {
        self.root().ok_or_else(|| {
            Refusal(format!(
                "plugin-action: this program is not bin/multiverse of a plugin checkout with \
                 {MANIFEST}; start it from there, or set {PLUGIN_ROOT_ENV}"
            ))
        })
    }

    /// The first choice is the path the program was started by, as the
    /// scripts use `$0`: the invocation is part of the seed digest, and
    /// another spelling of the same directory marks every seed as out of
    /// date. `HERDR_PLUGIN_ROOT` and the running file are for a start through
    /// `PATH` or a link. Whichever is used, its `bin/multiverse` has to be
    /// the running file.
    fn root(&self) -> Option<PathBuf> {
        let running = self.current_exe.as_deref()?;
        let is_ours = |root: &PathBuf| same_file(&binary_in(root), running);
        let has_manifest = |root: &PathBuf| root.join(MANIFEST).is_file();
        self.started_path()
            .and_then(|path| checkout_of(&path))
            .filter(|root| is_ours(root) && has_manifest(root))
            .or_else(|| {
                self.plugin_root
                    .as_ref()
                    .map(PathBuf::from)
                    .filter(|root| root.is_absolute() && is_ours(root))
            })
            .or_else(|| {
                checkout_of(running)
                    .filter(|root| root.is_absolute() && is_ours(root) && has_manifest(root))
            })
    }

    /// `argv[0]` as an absolute path; `None` for a bare name found on `PATH`.
    fn started_path(&self) -> Option<PathBuf> {
        let argv0 = Path::new(self.argv0.as_deref()?);
        if argv0.is_absolute() {
            return Some(argv0.to_path_buf());
        }
        if argv0.components().count() < 2 {
            return None;
        }
        Some(self.shell_cwd()?.join(argv0))
    }

    /// What `pwd` prints in a shell started here: `$PWD` while it names the
    /// current directory, else the directory without links.
    pub fn shell_cwd(&self) -> Option<PathBuf> {
        let cwd = self.cwd.as_deref()?;
        let named = self
            .pwd
            .as_deref()
            .map(Path::new)
            .filter(|pwd| pwd.is_absolute() && same_file(pwd, cwd));
        Some(named.unwrap_or(cwd).to_path_buf())
    }
}

fn absolute_dir<'a>(
    command: &str,
    name: &str,
    value: Option<&'a OsStr>,
) -> Result<&'a OsStr, Refusal> {
    value
        .filter(|value| Path::new(value).is_absolute())
        .ok_or_else(|| Refusal(format!("{command}: {name} must be an absolute directory")))
}

fn readable_file(path: &Path) -> bool {
    // The type first: opening a named pipe would wait for its writer.
    path.is_file() && File::open(path).is_ok()
}

/// `start` writes session state and `import-python` puts config and state
/// into place. Everything else, a word nobody knows included, is read-only.
fn may_write(first_word: Option<&OsStr>) -> bool {
    first_word.is_some_and(|word| word == "start" || word == "import-python")
}

fn binary_in(root: &Path) -> PathBuf {
    root.join("bin")
        .join(format!("multiverse{}", std::env::consts::EXE_SUFFIX))
}

/// The directory two levels above `program`, with `.` and `..` resolved in
/// the text, as `cd` and `pwd` do.
fn checkout_of(program: &Path) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for component in program.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            other => path.push(other),
        }
    }
    Some(path.parent()?.parent()?.to_path_buf())
}

fn same_file(one: &Path, other: &Path) -> bool {
    match (fs::canonicalize(one), fs::canonicalize(other)) {
        (Ok(one), Ok(other)) => one == other,
        _ => false,
    }
}

/// `binary` as one single-quoted shell word, byte for byte what
/// `plugin-action.sh` exports.
// Unix only: a path is bytes there, which need not be UTF-8, and the readers
// of the value expect POSIX quoting.
#[cfg(unix)]
fn shell_invocation(binary: &Path) -> Result<OsString, Refusal> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let mut word = vec![b'\''];
    for &byte in binary.as_os_str().as_bytes() {
        if byte == b'\'' {
            word.extend_from_slice(b"'\\''");
        } else {
            word.push(byte);
        }
    }
    word.push(b'\'');
    Ok(OsString::from_vec(word))
}

/// Card 20261229-b-ca0f0b decides how `MULTIVERSE_INVOCATION` is written on
/// Windows. Seeds, timers and status lines store the value, so a guess here
/// would outlive the decision.
#[cfg(not(unix))]
fn shell_invocation(_binary: &Path) -> Result<OsString, Refusal> {
    Err(Refusal(
        "plugin-action: plugin actions do not run on Windows yet: the form of \
         MULTIVERSE_INVOCATION is not decided (card 20261229-b-ca0f0b)"
            .to_owned(),
    ))
}

/// The warning for a checkout whose manifest names another version than this
/// program. `herdr plugin link` runs no build, so a linked checkout keeps its
/// old `bin/multiverse` after a pull. `checked` is [`VERSION_CHECKED_ENV`].
/// Never a reason to fail the action.
pub fn version_warning(
    root: &Path,
    program_version: &str,
    checked: Option<&OsStr>,
) -> Option<String> {
    if checked.is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let manifest = fs::read(root.join(MANIFEST)).ok()?;
    let manifest = String::from_utf8_lossy(&manifest);
    let manifest_version = manifest_version(&manifest)?;
    (manifest_version != program_version).then(|| {
        format!(
            "multiverse plugin: warning: bin/multiverse reports \"multiverse {program_version}\", \
             but herdr-plugin.toml is version {manifest_version}; rebuild it and copy it to bin/ \
             (docs/install.md, \"Local development\")"
        )
    })
}

/// The quoted value on the first `version = "..."` line; an empty one counts
/// as none.
fn manifest_version(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("version")?;
            if !rest.starts_with([' ', '=']) {
                return None;
            }
            let (_, quoted) = rest.split_once('"')?;
            Some(quoted.split_once('"')?.0)
        })
        .filter(|version| !version.is_empty())
}

/// The pane or agent `plugin inspect-task` asks about, from Herdr's context
/// snapshot.
///
/// The keys are tried in this order, each at its first match in the text and
/// at any depth. Pane ids and agent names are ASCII identifiers; any other
/// value counts as absent, so no JSON escape is ever taken for a name. The
/// text is not parsed as JSON: broken JSON gives whatever still matches.
pub fn context_selector(context: &str) -> Result<String, Refusal> {
    // awk joined the lines of the text before it searched.
    let context = context.replace('\n', "");
    first_field(&context, &["focused_pane_id", "pane_id", "agent_name"]).ok_or_else(|| {
        Refusal("inspect-task: context has no focused pane ID or agent name".to_owned())
    })
}

fn first_field(text: &str, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| field(text, key))
}

fn field(text: &str, key: &str) -> Option<String> {
    let pattern = format!(r#""{key}"[ \t\r\n]*:[ \t\r\n]*"([^"]*)""#);
    let field = Regex::new(&pattern).expect("a fixed pattern around a fixed key");
    let value = field.captures(text)?.get(1)?.as_str();
    is_plain(value).then(|| value.to_owned())
}

/// Whether `value` can be a pane id, an agent name or a status label.
fn is_plain(value: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"_:.-".contains(&byte);
    !value.is_empty() && value.bytes().all(plain)
}

/// What Herdr says about one event, as its variables hold it; a missing one
/// is empty.
#[derive(Clone, Debug, Default)]
pub struct Event {
    pub name: String,
    pub payload: String,
    pub context: String,
    pub pane_id: String,
}

impl Event {
    pub fn from_process() -> Self {
        let text = |name: &str| {
            std::env::var_os(name)
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        Self {
            name: text(EVENT_ENV),
            payload: text(EVENT_PAYLOAD_ENV),
            context: text(CONTEXT_ENV),
            pane_id: text(PANE_ID_ENV),
        }
    }

    /// The pane or agent whose task may have finished, read as
    /// [`context_selector`] reads its text. `None` for another event, without
    /// a pane, and for a change to `working`: reconcile leaves a working pane
    /// alone. No other label decides anything, since only the status file
    /// says that a task is finished.
    pub fn selector(&self) -> Option<String> {
        if !matches!(self.name.as_str(), "" | STATUS_CHANGED | PANE_EXITED) {
            return None;
        }
        let selector = first_field(&self.payload, &["pane_id", "agent_name"])
            .or_else(|| is_plain(&self.pane_id).then(|| self.pane_id.clone()))
            .or_else(|| {
                first_field(&self.context, &["pane_id", "focused_pane_id", "agent_name"])
            })?;
        let status = first_field(&self.payload, &["agent_status", "status"]);
        let working = self.name == STATUS_CHANGED && status.as_deref() == Some("working");
        (!working).then_some(selector)
    }
}

/// A task whose status file holds an outcome that `routing.log` does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnrecordedTask {
    /// Empty if the report names none.
    pub task: String,
    pub project: String,
}

/// The task in `report`, the output of [`EventStep::Inspect`], if reconcile
/// has something to record for it.
pub fn unrecorded_task(report: &str) -> Option<UnrecordedTask> {
    let first = |name: &str| {
        report
            .lines()
            .find_map(|line| line.strip_prefix(name).filter(|value| !value.is_empty()))
    };
    let project = first("project: ")?;
    first("status: ")?
        .ends_with(" (unrecorded)")
        .then(|| UnrecordedTask {
            task: first("task: ").unwrap_or_default().to_owned(),
            project: project.to_owned(),
        })
}

/// The value of [`DEBOUNCE_ENV`] in seconds; anything but a whole number
/// counts as unset.
pub fn debounce_seconds(value: Option<&OsStr>) -> u64 {
    value
        .and_then(OsStr::to_str)
        .and_then(whole_number)
        .unwrap_or(DEFAULT_DEBOUNCE)
}

/// One run of this program during `plugin event`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventStep<'a> {
    /// Finds the task of a pane or agent and its project. Fails unless there
    /// is exactly one.
    Inspect(&'a str),
    /// Records what is finished in the project with this name.
    Reconcile(&'a str),
    /// Writes the status snapshot of the fleet.
    Snapshot,
}

impl<'a> EventStep<'a> {
    pub fn words(self) -> Vec<&'a str> {
        match self {
            Self::Inspect(selector) => vec!["tasks", "--read-only", "--for-pane", selector],
            Self::Reconcile(project) => vec!["tasks", "--reconcile", "--", project],
            Self::Snapshot => vec!["status", "--write", "--trigger", "event"],
        }
    }

    fn is_read_only(self) -> bool {
        matches!(self, Self::Inspect(_))
    }
}

/// Reconciles `project`, then writes the snapshot, also when the first
/// failed. `run` returns an exit code; the result is the first one that is
/// not 0.
pub fn refresh(project: &str, mut run: impl FnMut(EventStep<'_>) -> u8) -> u8 {
    let reconciled = run(EventStep::Reconcile(project));
    let written = run(EventStep::Snapshot);
    if reconciled == 0 {
        written
    } else {
        reconciled
    }
}

/// A `[[panes]]` entry of the manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Dashboard,
    Pickers,
}

impl Pane {
    pub const ALL: [Self; 2] = [Self::Dashboard, Self::Pickers];

    /// Its `id`, which is also its word on the command line.
    pub fn entrypoint(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Pickers => "pickers",
        }
    }

    /// Its `title`. Herdr makes that the label of the pane it opens, so an
    /// open one is found by it.
    fn title(self) -> &'static str {
        match self {
            Self::Dashboard => "Multiverse Board",
            Self::Pickers => "Multiverse Pickers",
        }
    }

    /// The name `plugin open` reports under: that of its script.
    pub fn opener(self) -> &'static str {
        match self {
            Self::Dashboard => "open-dashboard",
            Self::Pickers => "open-pickers",
        }
    }
}

/// Refuses `plugin open` where it would start a real Herdr from a test,
/// before anything runs.
pub fn check_opener_herdr(pane: Pane) -> Result<(), Refusal> {
    if !refuses_real_herdr(&argv::herdr_binary()) {
        return Ok(());
    }
    Err(Refusal(format!(
        "{}: refusing the bare `herdr` token: HERDR_BIN_PATH is unset/blank and \
         MV_TEST_FORBID_REAL_HERDR forbids falling back to a real herdr on PATH",
        pane.opener()
    )))
}

/// The last step of `plugin open`: a line for stdout, then the Herdr command
/// that focuses or opens the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    pub note: String,
    pub command: HerdrCommand,
}

/// Focuses `pane` where `listing`, the reply to `herdr pane list`, shows it,
/// and opens it otherwise. A second pane is a smaller harm than an action
/// that does nothing, so a reply that cannot be read counts as "not open".
/// `workspace` is `HERDR_WORKSPACE_ID`.
pub fn opening(pane: Pane, listing: &str, workspace: Option<&OsStr>) -> Opening {
    let opener = pane.opener();
    match open_pane(pane, listing, workspace) {
        Some(pane_id) => Opening {
            note: format!("{opener}: focusing {pane_id}"),
            command: argv::plugin_pane_focus(&pane_id),
        },
        None => {
            let entrypoint = pane.entrypoint();
            Opening {
                note: format!("{opener}: opening {PLUGIN_ID} {entrypoint}"),
                command: argv::plugin_pane_open_default(PLUGIN_ID, entrypoint),
            }
        }
    }
}

/// The first open `pane` in `workspace`, else the first anywhere. A record
/// without a pane id or a workspace counts as unreadable, as in the scripts.
fn open_pane(pane: Pane, listing: &str, workspace: Option<&OsStr>) -> Option<String> {
    let mut first = None;
    for record in readable_panes(listing) {
        let home = record.workspace_id.unwrap_or_default();
        if record.label.as_deref() != Some(pane.title())
            || record.pane_id.is_empty()
            || home.is_empty()
        {
            continue;
        }
        if workspace.is_some_and(|workspace| workspace == home.as_str()) {
            return Some(record.pane_id);
        }
        first.get_or_insert(record.pane_id);
    }
    first
}

/// One run of this program in a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneStep<'a> {
    Board,
    Pickers,
    Decisions,
    /// Focuses the pane with this id; types nothing into it.
    Focus(&'a str),
}

impl<'a> PaneStep<'a> {
    pub fn words(self) -> Vec<&'a str> {
        match self {
            Self::Board => vec!["board", "--all", "--read-only"],
            Self::Pickers => vec!["pickers"],
            Self::Decisions => vec!["pickers", "--decisions"],
            Self::Focus(pane_id) => vec!["pickers", "--focus", pane_id],
        }
    }

    /// Whether [`show_pane`] prints its stdout. The others write to the
    /// caller's own, the board to a terminal it can measure.
    pub fn is_captured(self) -> bool {
        matches!(self, Self::Pickers | Self::Decisions)
    }
}

/// What a pane shows before its shell. `typed` is stdin when that is a
/// terminal; without it nothing is asked. `run` returns the stdout of a
/// captured step and reports its own failures. No failure ends this, a closed
/// output included: the shell afterwards is worth more than the report.
pub fn show_pane(
    pane: Pane,
    typed: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    mut run: impl FnMut(PaneStep<'_>) -> Vec<u8>,
) {
    if pane == Pane::Dashboard {
        run(PaneStep::Board);
        return;
    }
    let report = run(PaneStep::Pickers);
    print_report(out, &report);
    let Some(typed) = typed else { return };
    print_report(out, &run(PaneStep::Decisions));
    let _ = write!(err, "Select 1-9 to focus a picker, or q to quit: ");
    let _ = err.flush();
    if let Some(pane_id) = chosen_pane(&report, &read_choice(typed)) {
        run(PaneStep::Focus(&pane_id));
    }
}

/// Prints `report` with one line break at its end, or nothing at all, and
/// before the next step writes to the same stdout.
fn print_report(out: &mut dyn Write, report: &[u8]) {
    let end = report.iter().rposition(|byte| *byte != b'\n');
    if let Some(end) = end {
        let _ = out.write_all(&report[..=end]);
        let _ = out.write_all(b"\n");
    }
    let _ = out.flush();
}

/// The line typed at the prompt; an unfinished one counts as empty.
fn read_choice(typed: &mut dyn BufRead) -> String {
    let mut line = Vec::new();
    // A failed read leaves no line break, so it needs no case of its own.
    let _ = typed.read_until(b'\n', &mut line);
    line.strip_suffix(b"\n")
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .unwrap_or_default()
}

/// The pane id, column 3, of the first row of `report` whose number is
/// `choice`. The printed rows decide, never a new scan: a picker that opens or
/// closes while the prompt waits would move the numbers.
fn chosen_pane(report: &[u8], choice: &str) -> Option<String> {
    if matches!(choice, "" | "q" | "Q") {
        return None;
    }
    let report = String::from_utf8_lossy(report);
    let mut row = report.lines().find_map(|line| {
        let mut columns = line.split([' ', '\t']).filter(|column| !column.is_empty());
        same_number(columns.next()?, choice).then_some(columns)
    })?;
    row.nth(1).map(str::to_owned)
}

/// awk's `==` for a column and a typed word: as numbers where both are, so
/// that ` 2` and `02` choose row 2.
fn same_number(column: &str, choice: &str) -> bool {
    let number = |text: &str| text.trim_matches([' ', '\t']).parse::<f64>().ok();
    column == choice || number(column).is_some_and(|value| number(choice) == Some(value))
}

/// The shell a pane leaves behind: `$SHELL` if it is a file that `executable`
/// accepts, else `/bin/sh`.
#[cfg(unix)]
pub fn pane_shell(shell: Option<&OsStr>, executable: impl Fn(&Path) -> bool) -> PathBuf {
    shell
        .map(Path::new)
        .filter(|shell| shell.is_file() && executable(shell))
        .unwrap_or(Path::new("/bin/sh"))
        .to_path_buf()
}

/// Windows has no `$SHELL` and no `/bin/sh`. Which shell a pane leaves behind
/// there is part of card 20261229-b-ca0f0b, so this is an error and not a
/// guess.
#[cfg(windows)]
pub fn pane_shell(
    _shell: Option<&OsStr>,
    _executable: impl Fn(&Path) -> bool,
) -> Result<PathBuf, Refusal> {
    Err(Refusal(
        "plugin pane: the shell of a pane is not supported on Windows yet (card \
         20261229-b-ca0f0b)"
            .to_owned(),
    ))
}

/// One run of this program during `plugin reclaim-preview`. Both are readers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewStep<'a> {
    /// Its stdout is the list of projects.
    ListProjects,
    /// Its output goes straight to the caller's.
    Project(&'a str),
}

impl<'a> PreviewStep<'a> {
    pub fn words(self) -> Vec<&'a str> {
        match self {
            Self::ListProjects => vec!["projects", "--names"],
            Self::Project(name) => vec!["tasks", "--read-only", "--reclaimable", "--", name],
        }
    }
}

/// How one [`PreviewStep`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepResult {
    pub code: u8,
    /// Only read for [`PreviewStep::ListProjects`].
    pub stdout: String,
}

/// Previews every configured project by name, because `tasks --reclaimable`
/// alone covers the current directory's project or refuses. One failing
/// project does not hide the rest; the result is the first failure's code.
pub fn reclaim_preview(
    out: &mut dyn Write,
    err: &mut dyn Write,
    mut run: impl FnMut(PreviewStep<'_>) -> io::Result<StepResult>,
) -> io::Result<u8> {
    let listed = run(PreviewStep::ListProjects)?;
    if listed.code != 0 {
        return Ok(listed.code);
    }
    let projects = listed.stdout.trim_end_matches('\n');
    if projects.is_empty() {
        writeln!(out, "reclaim-preview: no projects configured")?;
        return Ok(0);
    }
    let mut first_failure = 0;
    for project in projects.split('\n') {
        writeln!(out, "\nReclaim preview: {project}")?;
        // The next run writes to the same stdout.
        out.flush()?;
        let code = run(PreviewStep::Project(project))?.code;
        if code != 0 {
            writeln!(err, "reclaim-preview: {project} failed (exit {code})")?;
            if first_failure == 0 {
                first_failure = code;
            }
        }
    }
    Ok(first_failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A checkout with a manifest and a `bin/multiverse`, and Herdr's two
    /// directories beside it.
    struct Checkout {
        _temp: tempfile::TempDir,
        base: PathBuf,
    }

    impl Checkout {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = fs::canonicalize(temp.path()).unwrap();
            for dir in ["it's a checkout/bin", "config", "state"] {
                fs::create_dir_all(base.join(dir)).unwrap();
            }
            let checkout = Self { _temp: temp, base };
            fs::write(
                checkout.root().join(MANIFEST),
                "id = \"multiverse\"\nversion = \"1.2.3\"\n",
            )
            .unwrap();
            fs::write(binary_in(&checkout.root()), "").unwrap();
            fs::write(checkout.base.join("config/config.toml"), "").unwrap();
            checkout
        }

        fn root(&self) -> PathBuf {
            self.base.join("it's a checkout")
        }

        /// Started as Herdr starts a manifest command: in the checkout, by a
        /// relative path.
        fn launch(&self) -> Launch {
            Launch {
                config_dir: Some(self.base.join("config").into()),
                state_dir: Some(self.base.join("state").into()),
                plugin_root: None,
                argv0: Some(Path::new("bin").join("multiverse").into()),
                pwd: None,
                cwd: Some(self.root()),
                current_exe: Some(binary_in(&self.root())),
            }
        }
    }

    fn refusal(launch: &Launch, word: &str) -> String {
        launch.action(Some(OsStr::new(word))).unwrap_err().0
    }

    #[test]
    fn a_missing_or_relative_plugin_directory_is_refused_without_a_fallback() {
        let checkout = Checkout::new();
        for bad in [None, Some(""), Some("relative/path")] {
            let bad = bad.map(OsString::from);
            let mut launch = checkout.launch();
            launch.config_dir = bad.clone();
            assert_eq!(
                refusal(&launch, "import-python"),
                "plugin-action: HERDR_PLUGIN_CONFIG_DIR must be an absolute directory"
            );
            let mut launch = checkout.launch();
            launch.state_dir = bad;
            assert_eq!(
                refusal(&launch, "import-python"),
                "plugin-action: HERDR_PLUGIN_STATE_DIR must be an absolute directory"
            );
        }
    }

    #[test]
    fn a_config_that_is_missing_or_no_file_is_refused() {
        let checkout = Checkout::new();
        let config = checkout.base.join("config").join("config.toml");
        let expected = format!(
            "plugin-action: configure {} first (herdr plugin config-dir multiverse); \
             see docs/install.md",
            config.display()
        );
        fs::remove_file(&config).unwrap();
        assert_eq!(refusal(&checkout.launch(), "doctor"), expected);
        assert_eq!(checkout.launch().action(None).unwrap_err().0, expected);
        fs::create_dir(&config).unwrap();
        assert_eq!(refusal(&checkout.launch(), "start"), expected);
    }

    #[test]
    fn only_start_and_import_python_may_write() {
        for word in ["start", "import-python"] {
            assert!(may_write(Some(OsStr::new(word))), "{word}");
        }
        for word in [
            "doctor",
            "dispatch",
            "Start",
            "no-such-word",
            "--config",
            "",
        ] {
            assert!(!may_write(Some(OsStr::new(word))), "{word}");
        }
        assert!(!may_write(None));
    }

    #[test]
    fn the_checkout_is_the_one_the_running_file_belongs_to() {
        let checkout = Checkout::new();
        let root = checkout.root();
        // As started, whatever Herdr names.
        let mut launch = checkout.launch();
        launch.plugin_root = Some(checkout.base.clone().into());
        assert_eq!(launch.root(), Some(root.clone()));
        // `.` and `..` are resolved in the text.
        launch.argv0 = Some(root.join("config/.././bin/multiverse").into());
        assert_eq!(launch.root(), Some(root.clone()));
        // A bare name says nothing; then Herdr's directory, then the file.
        launch.argv0 = Some("multiverse".into());
        launch.cwd = Some(checkout.base.clone());
        launch.plugin_root = Some(root.clone().into());
        assert_eq!(launch.root(), Some(root.clone()));
        launch.plugin_root = None;
        assert_eq!(launch.root(), Some(root.clone()));
        // A directory whose bin/multiverse is another file is never used.
        let other = checkout.base.join("other");
        fs::create_dir_all(other.join("bin")).unwrap();
        fs::write(other.join(MANIFEST), "").unwrap();
        fs::write(binary_in(&other), "").unwrap();
        launch.plugin_root = Some(other.into());
        assert_eq!(launch.root(), Some(root.clone()));
        // Without a manifest only Herdr's own word is enough.
        fs::remove_file(root.join(MANIFEST)).unwrap();
        assert_eq!(launch.root(), None);
        assert!(refusal(&launch, "doctor").contains("herdr-plugin.toml"));
        launch.plugin_root = Some(root.clone().into());
        assert_eq!(launch.root(), Some(root));
    }

    // Unix only: the values need the POSIX invocation, and the links below
    // need no privilege there.
    #[cfg(unix)]
    mod unix {
        use super::*;

        fn var(action: &ManagedAction, name: &str) -> Option<OsString> {
            let found: Vec<_> = action.vars.iter().filter(|(key, _)| *key == name).collect();
            assert_eq!(found.len(), 1, "{name}: {:?}", action.vars);
            found[0].1.clone()
        }

        #[test]
        fn every_managed_value_is_set_or_removed() {
            let checkout = Checkout::new();
            for (word, marker) in [
                (Some("doctor"), Some("1")),
                (Some("no-such-word"), Some("1")),
                (None, Some("1")),
                (Some("start"), None),
                (Some("import-python"), None),
            ] {
                let action = checkout.launch().action(word.map(OsStr::new)).unwrap();
                assert_eq!(action.binary, checkout.root().join("bin/multiverse"));
                assert_eq!(
                    var(&action, "MULTIVERSE_CONFIG"),
                    Some(checkout.base.join("config/config.toml").into())
                );
                assert_eq!(
                    var(&action, "MULTIVERSE_STATE_DIR"),
                    Some(checkout.base.join("state").into())
                );
                assert_eq!(
                    var(&action, "MULTIVERSE_READ_ONLY"),
                    marker.map(OsString::from),
                    "{word:?}"
                );
            }
        }

        #[test]
        fn an_event_looks_the_task_up_read_only_and_then_writes() {
            let checkout = Checkout::new();
            for (step, marker) in [
                (EventStep::Inspect("w1:p1"), Some("1")),
                (EventStep::Reconcile("sandbox"), None),
                (EventStep::Snapshot, None),
            ] {
                let action = checkout.launch().event_step(step).unwrap();
                let like = checkout.launch().action(Some(OsStr::new("start"))).unwrap();
                assert_eq!(
                    var(&action, "MULTIVERSE_READ_ONLY"),
                    marker.map(OsString::from),
                    "{step:?}"
                );
                for name in [
                    "MULTIVERSE_CONFIG",
                    "MULTIVERSE_STATE_DIR",
                    "MULTIVERSE_INVOCATION",
                ] {
                    assert_eq!(var(&action, name), var(&like, name), "{step:?}");
                }
            }
        }

        #[test]
        fn import_python_alone_runs_without_a_config() {
            let checkout = Checkout::new();
            fs::remove_file(checkout.base.join("config/config.toml")).unwrap();
            let import = checkout.launch().action(Some(OsStr::new("import-python")));
            assert!(import.is_ok(), "{import:?}");
        }

        #[test]
        fn the_config_path_keeps_the_directory_as_herdr_wrote_it() {
            let checkout = Checkout::new();
            let mut launch = checkout.launch();
            let mut config_dir = checkout.base.join("config").into_os_string();
            config_dir.push("/");
            launch.config_dir = Some(config_dir.clone());
            config_dir.push("/config.toml");
            let action = launch.action(Some(OsStr::new("doctor"))).unwrap();
            assert_eq!(var(&action, "MULTIVERSE_CONFIG"), Some(config_dir));
        }

        #[test]
        fn the_invocation_is_one_quoted_shell_word() {
            let checkout = Checkout::new();
            let action = checkout.launch().action(Some(OsStr::new("start"))).unwrap();
            let expected = format!(
                "'{}/it'\\''s a checkout/bin/multiverse'",
                checkout.base.display()
            );
            assert_eq!(var(&action, "MULTIVERSE_INVOCATION"), Some(expected.into()));
        }

        #[test]
        fn a_path_that_is_not_utf_8_keeps_its_bytes() {
            use std::os::unix::ffi::OsStrExt;
            let path = Path::new(OsStr::from_bytes(b"/a\xff'b"));
            let word = shell_invocation(path).unwrap();
            assert_eq!(word.as_bytes(), b"'/a\xff'\\''b'");
        }

        #[test]
        fn a_linked_directory_is_spelled_as_a_shell_there_would() {
            let checkout = Checkout::new();
            let link = checkout.base.join("link");
            std::os::unix::fs::symlink(checkout.root(), &link).unwrap();
            // A relative start: the directory without links, unless $PWD
            // names this very directory.
            let mut launch = checkout.launch();
            launch.plugin_root = Some(link.clone().into());
            assert_eq!(launch.root(), Some(checkout.root()));
            launch.pwd = Some(link.clone().into());
            assert_eq!(launch.root(), Some(link.clone()));
            launch.pwd = Some(checkout.base.clone().into());
            assert_eq!(launch.root(), Some(checkout.root()));
            // An absolute start keeps its own spelling.
            launch.argv0 = Some(link.join("bin/multiverse").into());
            assert_eq!(launch.root(), Some(link));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_the_card_that_decides_the_invocation() {
        let checkout = Checkout::new();
        assert!(refusal(&checkout.launch(), "doctor").contains("20261229-b-ca0f0b"));
    }

    #[test]
    fn the_version_line_is_read_as_the_script_reads_it() {
        for (manifest, version) in [
            ("version = \"1.2.3\"\n", Some("1.2.3")),
            ("version=\"1.2.3\" # \"x\"\r\n", Some("1.2.3")),
            (
                "min_herdr_version = \"0.9.0\"\nversions = \"9\"\nversion = \"1\"\nversion = \"2\"\n",
                Some("1"),
            ),
            ("version = 1\nversion = \"2\"\n", Some("2")),
            ("version = \"\"\nversion = \"2\"\n", None),
            (" version = \"1\"\n", None),
            ("", None),
        ] {
            assert_eq!(manifest_version(manifest), version, "{manifest:?}");
        }
    }

    #[test]
    fn only_a_different_version_warns_and_only_once_per_action() {
        let checkout = Checkout::new();
        let root = checkout.root();
        assert_eq!(version_warning(&root, "1.2.3", None), None);
        let warning =
            "multiverse plugin: warning: bin/multiverse reports \"multiverse 0.0.1\", but \
             herdr-plugin.toml is version 1.2.3; rebuild it and copy it to bin/ \
             (docs/install.md, \"Local development\")";
        for unset in [None, Some(OsStr::new(""))] {
            assert_eq!(
                version_warning(&root, "0.0.1", unset).as_deref(),
                Some(warning)
            );
        }
        assert_eq!(version_warning(&root, "0.0.1", Some(OsStr::new("1"))), None);
        fs::remove_file(root.join(MANIFEST)).unwrap();
        assert_eq!(version_warning(&root, "0.0.1", None), None);
    }

    #[test]
    fn the_selector_takes_the_first_plain_value_in_key_order() {
        for (context, selector) in [
            (
                r#"{"agent_name":"mv-a","pane_id":"w3:p9","focused_pane_id":"w2:p7"}"#,
                "w2:p7",
            ),
            (r#"{"agent_name":"mv-a","pane_id":"w3:p9"}"#, "w3:p9"),
            (r#"{"agent_name" : "mv.a_b-1"}"#, "mv.a_b-1"),
            // The first match in the text, at any depth.
            (r#"{"x":{"pane_id":"w1:p1"},"pane_id":"w2:p2"}"#, "w1:p1"),
            // A value that is no string does not match, so a later one does.
            (r#"{"pane_id":null,"x":{"pane_id":"w2:p2"}}"#, "w2:p2"),
            // A refused value makes way for the next key, not for the same
            // key further on.
            (
                r#"{"focused_pane_id":"$(x)","y":{"focused_pane_id":"w1:p1"},"pane_id":"w2:p2"}"#,
                "w2:p2",
            ),
            // Line breaks go, wherever they are.
            ("{\n  \"pane_id\":\n    \"w1:\np1\"\n}", "w1:p1"),
            // Not JSON.
            (r#"garbage "pane_id":"w1:p1" and more"#, "w1:p1"),
        ] {
            assert_eq!(context_selector(context).unwrap(), selector, "{context}");
        }
        for context in [
            "",
            "{}",
            "not json",
            r#"{"focused_pane_id":""}"#,
            r#"{"focused_pane_id":"$(touch surprise)"}"#,
            r#"{"focused_pane_id":"w1\u003ap1"}"#,
            r#"{"focused_pane_id":"é"}"#,
            r#"{"focused_pane_id":7}"#,
        ] {
            assert_eq!(
                context_selector(context).unwrap_err().0,
                "inspect-task: context has no focused pane ID or agent name",
                "{context}"
            );
        }
    }

    fn event(name: &str, payload: &str) -> Event {
        Event {
            name: name.to_owned(),
            payload: payload.to_owned(),
            ..Event::default()
        }
    }

    #[test]
    fn an_event_names_its_pane_before_the_process_and_the_context_do() {
        let context = r#"{"agent_name":"mv-c","focused_pane_id":"w3:p2","pane_id":"w3:p1"}"#;
        for (payload, pane_id, context, selector) in [
            (
                r#"{"event":"pane.exited","data":{"agent_name":"mv-a","pane_id":"w1:p1"}}"#,
                "w2:p1",
                context,
                Some("w1:p1"),
            ),
            (r#"{"agent_name":"mv-a"}"#, "w2:p1", context, Some("mv-a")),
            ("{}", "w2:p1", context, Some("w2:p1")),
            // Refused values make way for the next source.
            (
                r#"{"pane_id":"$(x)","agent_name":"w1\u003ap1"}"#,
                "w2 p1",
                context,
                Some("w3:p1"),
            ),
            (
                "",
                "",
                r#"{"agent_name":"mv-c","focused_pane_id":"w3:p2"}"#,
                Some("w3:p2"),
            ),
            ("", "", r#"{"agent_name":"mv-c"}"#, Some("mv-c")),
            // Unlike the text of `inspect-task`, a line break stays.
            ("{\"pane_id\":\"w1:\np1\"}", "", "", None),
            ("{\n\"pane_id\"\n:\n\"w1:p1\"}", "", "", Some("w1:p1")),
            ("not json", "", "{}", None),
            ("", "", "", None),
        ] {
            let event = Event {
                pane_id: pane_id.to_owned(),
                context: context.to_owned(),
                ..event(PANE_EXITED, payload)
            };
            assert_eq!(event.selector().as_deref(), selector, "{event:?}");
        }
    }

    #[test]
    fn only_a_status_change_to_working_and_unknown_events_are_left_out() {
        let with_status = |key: &str, status: &str| {
            format!(r#"{{"data":{{"pane_id":"w1:p1","{key}":"{status}"}}}}"#)
        };
        for (name, payload, wakes) in [
            (STATUS_CHANGED, with_status("agent_status", "idle"), true),
            (STATUS_CHANGED, with_status("agent_status", "done"), true),
            (STATUS_CHANGED, with_status("agent_status", "odd"), true),
            (STATUS_CHANGED, with_status("other", "working"), true),
            (
                STATUS_CHANGED,
                with_status("agent_status", "working"),
                false,
            ),
            (STATUS_CHANGED, with_status("status", "working"), false),
            // The pane is gone, whatever it was doing.
            (PANE_EXITED, with_status("agent_status", "working"), true),
            ("", with_status("agent_status", "working"), true),
            ("pane.created", with_status("agent_status", "idle"), false),
        ] {
            assert_eq!(
                event(name, &payload).selector().is_some(),
                wakes,
                "{name}: {payload}"
            );
        }
    }

    #[test]
    fn only_a_task_with_an_unrecorded_outcome_wakes_reconcile() {
        let report = |project: &str, status: &str| {
            format!("task: 20261204-critic-aaaaaa\nproject: {project}\nrole: critic\nstatus: {status}\n")
        };
        assert_eq!(
            unrecorded_task(&report("second project", "done (unrecorded)")),
            Some(UnrecordedTask {
                task: "20261204-critic-aaaaaa".to_owned(),
                project: "second project".to_owned(),
            })
        );
        for other in [
            report("sandbox", "done (recorded)"),
            report("sandbox", "stalled (stalled)"),
            report("sandbox", "done (unrecorded) "),
            report("", "done (unrecorded)"),
            "task: a\nproject: sandbox\n".to_owned(),
            "task: a\nstatus: done (unrecorded)\n".to_owned(),
            String::new(),
        ] {
            assert_eq!(unrecorded_task(&other), None, "{other:?}");
        }
        // The first line of a name counts, as a later one may be free text.
        let twice = report("sandbox", "done (recorded)") + "status: done (unrecorded)\n";
        assert_eq!(unrecorded_task(&twice), None);
        let unnamed = unrecorded_task("project: sandbox\nstatus: failed (unrecorded)\n");
        assert_eq!(unnamed.unwrap().task, "");
    }

    #[test]
    fn junk_in_the_debounce_variable_means_five_seconds() {
        for (value, seconds) in [
            ("0", 0),
            ("00", 0),
            ("60", 60),
            ("08", 8),
            ("", 5),
            ("junk", 5),
            ("-1", 5),
            ("+7", 5),
            ("1.5", 5),
            (" 7", 5),
            ("99999999999999999999999", 5),
        ] {
            assert_eq!(
                debounce_seconds(Some(OsStr::new(value))),
                seconds,
                "{value:?}"
            );
        }
        assert_eq!(debounce_seconds(None), 5);
    }

    #[test]
    fn the_snapshot_follows_a_failed_reconcile_and_the_first_failure_counts() {
        for (reconciled, written, code) in [(0, 0, 0), (3, 0, 3), (3, 1, 3), (0, 1, 1)] {
            let mut calls = Vec::new();
            let result = refresh("second project", |step| {
                assert!(!step.is_read_only());
                calls.push(step.words().join(" "));
                match step {
                    EventStep::Reconcile(_) => reconciled,
                    _ => written,
                }
            });
            assert_eq!(result, code);
            assert_eq!(
                calls,
                [
                    "tasks --reconcile -- second project",
                    "status --write --trigger event",
                ]
            );
        }
    }

    #[test]
    fn an_event_is_quiet_until_there_is_a_configuration_and_a_checkout() {
        let checkout = Checkout::new();
        let state_dir = |launch: &Launch| launch.event_state_dir().unwrap();
        assert_eq!(
            state_dir(&checkout.launch()),
            Some(checkout.base.join("state"))
        );
        let mut elsewhere = checkout.launch();
        elsewhere.argv0 = None;
        elsewhere.current_exe = Some(checkout.base.join("config").join("config.toml"));
        assert_eq!(state_dir(&elsewhere), None);
        let config = checkout.base.join("config").join("config.toml");
        fs::remove_file(&config).unwrap();
        assert_eq!(state_dir(&checkout.launch()), None);
        fs::create_dir(&config).unwrap();
        assert_eq!(state_dir(&checkout.launch()), None);
        // A wrong start by Herdr is reported before anything else.
        for (name, bad) in [
            (CONFIG_DIR_ENV, None),
            (CONFIG_DIR_ENV, Some("relative/path")),
            (STATE_DIR_ENV, Some("")),
            (STATE_DIR_ENV, Some("relative/path")),
        ] {
            let mut launch = checkout.launch();
            let bad = bad.map(OsString::from);
            if name == CONFIG_DIR_ENV {
                launch.config_dir = bad;
            } else {
                launch.state_dir = bad;
            }
            assert_eq!(
                launch.event_state_dir().unwrap_err().0,
                format!("reconcile-event: {name} must be an absolute directory")
            );
        }
    }

    /// Fails if an entry of the manifest is renamed and this module is not:
    /// the pane would then never be found, or never open.
    #[test]
    fn the_panes_are_those_of_the_manifest() {
        let path = crate::runner::manifest_dir::resolve(env!("CARGO_MANIFEST_DIR"))
            .join("../../herdr-plugin.toml");
        let manifest: toml_edit::DocumentMut = fs::read_to_string(path).unwrap().parse().unwrap();
        assert_eq!(manifest["id"].as_str(), Some(PLUGIN_ID));
        let panes: Vec<_> = manifest["panes"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["id"].as_str().unwrap(),
                    entry["title"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            panes,
            Pane::ALL.map(|pane| (pane.entrypoint(), pane.title()))
        );
    }

    #[test]
    fn an_open_pane_is_focused_here_first_and_then_anywhere() {
        let listing = r#"{"result":{"panes":[
            {"pane_id":"w1:p1","workspace_id":"w1"},
            {"pane_id":"w1:p2","workspace_id":"w1","label":"Multiverse Pickers"},
            {"pane_id":"w2:p1","workspace_id":"w2","label":"Multiverse Board"},
            {"pane_id":"w3:p1","workspace_id":"w3","label":"Multiverse Board"},
            {"pane_id":"w3:p2","workspace_id":"w3","label":"Multiverse Board"}]}}"#;
        for (pane, workspace, expected) in [
            (Pane::Dashboard, Some("w3"), "w3:p1"),
            (Pane::Dashboard, Some("w1"), "w2:p1"),
            (Pane::Dashboard, Some(""), "w2:p1"),
            (Pane::Dashboard, None, "w2:p1"),
            (Pane::Pickers, Some("w3"), "w1:p2"),
        ] {
            let opening = opening(pane, listing, workspace.map(OsStr::new));
            assert_eq!(
                opening.note,
                format!("{}: focusing {expected}", pane.opener())
            );
            assert_eq!(
                opening.command.argv[1..],
                ["plugin", "pane", "focus", expected],
                "{pane:?} in {workspace:?}"
            );
        }
    }

    #[test]
    fn a_pane_is_opened_when_none_can_be_read() {
        for listing in [
            r#"{"result":{"panes":[]}}"#,
            r#"{"result":{"panes":[{"pane_id":"w1:p1","workspace_id":"w1","label":"Multiverse board"}]}}"#,
            // Bad records: no pane id, an empty one, no workspace.
            r#"{"result":{"panes":[{"workspace_id":"w1","label":"Multiverse Board"},
                {"pane_id":"","workspace_id":"w1","label":"Multiverse Board"},
                {"pane_id":"w1:p1","label":"Multiverse Board"}]}}"#,
            r#"{"result":{"panes":[{"pane_id":"w1:p1""#,
            "not json",
            "",
        ] {
            let opening = opening(Pane::Dashboard, listing, Some(OsStr::new("w1")));
            assert_eq!(opening.note, "open-dashboard: opening multiverse dashboard");
            assert_eq!(
                opening.command.argv[1..],
                [
                    "plugin",
                    "pane",
                    "open",
                    "--plugin",
                    "multiverse",
                    "--entrypoint",
                    "dashboard"
                ],
                "{listing}"
            );
        }
    }

    /// Shows `pane` with `typed` at its prompt, over a report of two pickers;
    /// returns both outputs and the words of every run.
    fn shown(pane: Pane, typed: Option<&str>) -> (String, String, Vec<String>) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut calls = Vec::new();
        let mut typed = typed.map(str::as_bytes);
        let typed = typed.as_mut().map(|typed| typed as &mut dyn BufRead);
        show_pane(pane, typed, &mut out, &mut err, |step| {
            calls.push(step.words().join(" "));
            match step {
                PaneStep::Pickers => b"1  a  w1:p1  x\n2  b  w1:p2  y\n\n".to_vec(),
                PaneStep::Decisions => b"d1  a  card".to_vec(),
                PaneStep::Board | PaneStep::Focus(_) => {
                    assert!(!step.is_captured());
                    Vec::new()
                }
            }
        });
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            calls,
        )
    }

    #[test]
    fn a_pane_asks_only_at_a_terminal_and_only_for_pickers() {
        for typed in [None, Some("1\n")] {
            assert_eq!(
                shown(Pane::Dashboard, typed),
                (
                    String::new(),
                    String::new(),
                    vec!["board --all --read-only".to_owned()]
                )
            );
        }
        let report = "1  a  w1:p1  x\n2  b  w1:p2  y\n";
        assert_eq!(
            shown(Pane::Pickers, None),
            (report.to_owned(), String::new(), vec!["pickers".to_owned()])
        );
        assert_eq!(
            shown(Pane::Pickers, Some("2\nls\n")),
            (
                format!("{report}d1  a  card\n"),
                "Select 1-9 to focus a picker, or q to quit: ".to_owned(),
                vec![
                    "pickers".to_owned(),
                    "pickers --decisions".to_owned(),
                    "pickers --focus w1:p2".to_owned(),
                ]
            )
        );
    }

    #[test]
    fn the_choice_names_a_printed_row_or_nothing() {
        for (typed, pane_id) in [
            ("1\n", Some("w1:p1")),
            (" 2\n", Some("w1:p2")),
            ("02\n", Some("w1:p2")),
            ("3\n", None),
            ("q\n", None),
            ("Q\n", None),
            ("\n", None),
            ("d1\n", None),
            ("w1:p1\n", None),
            // The end of the input, not of a line.
            ("1", None),
            ("", None),
        ] {
            let (_, _, calls) = shown(Pane::Pickers, Some(typed));
            let focus = pane_id.map(|pane_id| format!("pickers --focus {pane_id}"));
            assert_eq!(calls.get(2), focus.as_ref(), "{typed:?}");
        }
        // A row without a third column.
        assert_eq!(chosen_pane(b"\nno pickers\n", "no"), None);
        assert_eq!(chosen_pane(b"", "1"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_the_card_that_decides_the_shell_of_a_pane() {
        let refused = pane_shell(Some(OsStr::new("shell")), |_| true).unwrap_err();
        assert!(refused.0.contains("not supported on Windows yet"));
        assert!(refused.0.contains("20261229-b-ca0f0b"));
    }

    // Unix only: `/bin/sh` is the fallback; Windows has the test above.
    #[cfg(unix)]
    #[test]
    fn a_shell_that_cannot_run_is_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let shell = temp.path().join("shell");
        fs::write(&shell, "").unwrap();
        assert_eq!(pane_shell(Some(shell.as_os_str()), |_| true), shell);
        let fallback = Path::new("/bin/sh");
        assert_eq!(pane_shell(Some(shell.as_os_str()), |_| false), fallback);
        let missing = temp.path().join("missing");
        for bad in [
            None,
            Some(OsStr::new("")),
            Some(temp.path().as_os_str()),
            Some(missing.as_os_str()),
        ] {
            assert_eq!(pane_shell(bad, |_| true), fallback, "{bad:?}");
        }
    }

    /// Runs the preview over scripted results; returns the code, both
    /// outputs, and the words of every run.
    fn preview(results: &[(u8, &str)]) -> (u8, String, String, Vec<String>) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut calls = Vec::new();
        let mut results = results.iter();
        let code = reclaim_preview(&mut out, &mut err, |step| {
            calls.push(step.words().join(" "));
            let (code, stdout) = results.next().expect("a scripted result for every run");
            Ok(StepResult {
                code: *code,
                stdout: (*stdout).to_owned(),
            })
        })
        .unwrap();
        assert!(results.next().is_none(), "a scripted run did not happen");
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            calls,
        )
    }

    #[test]
    fn the_preview_visits_every_project_and_keeps_the_first_failure() {
        let (code, out, err, calls) = preview(&[
            (0, "first\nsecond project\nthird\nlast\n"),
            (0, ""),
            (3, ""),
            (1, ""),
            (0, ""),
        ]);
        assert_eq!(code, 3);
        assert_eq!(
            out,
            "\nReclaim preview: first\n\nReclaim preview: second project\n\
             \nReclaim preview: third\n\nReclaim preview: last\n"
        );
        assert_eq!(
            err,
            "reclaim-preview: second project failed (exit 3)\n\
             reclaim-preview: third failed (exit 1)\n"
        );
        assert_eq!(
            calls,
            [
                "projects --names",
                "tasks --read-only --reclaimable -- first",
                "tasks --read-only --reclaimable -- second project",
                "tasks --read-only --reclaimable -- third",
                "tasks --read-only --reclaimable -- last",
            ]
        );
    }

    #[test]
    fn a_failing_or_empty_project_list_ends_the_preview() {
        let calls = vec!["projects --names".to_owned()];
        assert_eq!(
            preview(&[(3, "ignored\n")]),
            (3, String::new(), String::new(), calls.clone())
        );
        assert_eq!(
            preview(&[(0, "\n")]),
            (
                0,
                "reclaim-preview: no projects configured\n".to_owned(),
                String::new(),
                calls
            )
        );
    }
}
