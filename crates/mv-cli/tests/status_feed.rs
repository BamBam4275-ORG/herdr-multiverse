//! `multiverse status --json` v1 (`card 20261204-b-b04f14`, status feed
//! slices 1–2 of `docs/proposals/status-feed.md` §6): golden shape, `null`
//! rather than `0`/`[]` when Herdr is unreachable, single pane read and
//! classification per Herdr-`blocked` agent, no writes anywhere (tree,
//! bytes, mtimes), no `grok` spawn, no secrets or dialog text, and a
//! latency budget.
//!
//! Every run uses an isolated fake Herdr (`HERDR_BIN_PATH`), a temporary
//! config/state/HOME, and an environment cleared of pane, socket and auth
//! variables — never the real fleet.
//!
//! What needs a held `heavy` slot, a vendor's own program, a sweep, file
//! modes or a time budget runs on Unix only, and says so.

#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

use serde_json::Value;
#[cfg(unix)]
use support::stderr;
use support::{assert_code, stdout};
use time::{Duration, OffsetDateTime};

const CANARY_TOKEN: &str = "sk-ant-api03-CANARYTOKENq7w8e9r0t1y2u3i4o5p6a7s8d9f0g1h2j3k4l5";
const CANARY_EMAIL: &str = "canary-login@example.invalid";
const CANARY_HOST: &str = "canary-host.example.invalid";
const CANARY_DIR: &str = "canary-path-q9z";
const CANARY_TEXTS: &[&str] = &[
    "CANARY-PANE-TEXT",
    "CANARY-BRIEF-TEXT",
    "CANARY-MAIL-BODY",
    "CANARY-BACKLOG-TITLE",
    "CANARY-BACKLOG-WHY",
    "CANARY-UNAVAILABLE-REASON",
    "CANARY-GAUGE-LABEL",
    "canary-evidence",
];

struct Fleet {
    _temp: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
    config: PathBuf,
    herdr: PathBuf,
    agents_file: PathBuf,
    panes_dir: PathBuf,
    calls_file: PathBuf,
    projects: Vec<(String, PathBuf)>,
}

fn stamp(instant: OffsetDateTime) -> String {
    let utc = instant.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    )
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// A fleet of `extra_projects + 2` projects: `alpha` (live Nexus, one live
/// worker, an owed reply, a P1 card, a full cycle) and `beta` (quota
/// parked, unread mail), plus `extra_projects` quiet ones for timing.
fn fleet(extra_projects: usize) -> Fleet {
    let temp = mv_core::test_support::private_tempdir();
    let root = temp.path().to_owned();
    let canary = root.join(CANARY_DIR);
    for dir in ["home", "state", "config", "tmp", "outside"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let claude_home = canary.join("claude-home");
    let codex_home = canary.join("codex-home");
    fs::create_dir_all(&claude_home).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    // Fake vendor login files carrying an identity and a token.
    fs::write(
        claude_home.join(".credentials.json"),
        format!(r#"{{"email":"{CANARY_EMAIL}","accessToken":"{CANARY_TOKEN}"}}"#),
    )
    .unwrap();
    fs::write(
        codex_home.join("auth.json"),
        format!(r#"{{"email":"{CANARY_EMAIL}","OPENAI_API_KEY":"{CANARY_TOKEN}"}}"#),
    )
    .unwrap();

    let mut names = vec![
        ("alpha".to_string(), Some("al".to_string())),
        ("beta".to_string(), Some("be".to_string())),
    ];
    for index in 0..extra_projects {
        names.push((format!("quiet{index:02}"), None));
    }
    let mut projects_toml = String::new();
    let mut projects = Vec::new();
    for (name, short) in &names {
        let path = canary.join(name);
        fs::create_dir_all(path.join(".multiverse")).unwrap();
        projects_toml.push_str(&format!(
            "[projects.{name}]\npath = '{}'\n{}\n[projects.{name}.chains]\nbuilder = [\"codex-b\"]\nscout = [\"codex-b\"]\n\n",
            path.display(),
            short
                .as_ref()
                .map(|s| format!("short = \"{s}\"\n"))
                .unwrap_or_default(),
        ));
        projects.push((name.clone(), path));
    }
    let config = format!(
        r#"max_concurrent = 4

[accounts.claude-a]
kind = "claude"
vendor = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{claude_home}'
pool = "claude:a"
short = "cla"
command = "claude"
interactive = true
health_url = "https://{CANARY_HOST}/health"

[accounts.codex-b]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:b"
short = "cxb"
health_url = "https://{CANARY_HOST}/codex"

[accounts.grok-c]
kind = "grok"
vendor = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "grok:c"
short = "grc"

[accounts.spare-d]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:d"
short = "spd"
available = false
unavailable_reason = 'CANARY-UNAVAILABLE-REASON at {canary}/reason'

{projects_toml}[roles.scout]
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
alpha = ["beta"]
beta = ["alpha"]
"#,
        claude_home = claude_home.display(),
        codex_home = codex_home.display(),
        canary = canary.display(),
    );
    let config_path = root.join("config/config.toml");
    fs::write(&config_path, config).unwrap();
    mv_config::load::load_config(&config_path)
        .expect("status fixture must be valid under the real config schema");

    let state = root.join("state");
    let now = OffsetDateTime::now_utc();
    let alpha = &projects[0].1;
    let beta = &projects[1].1;

    // Stored gauges: a fresh codex reading with a weekly secondary, and a
    // stale grok reading. Labels carry canary text that must not leak.
    fs::write(
        state.join("gauge-state.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "codex:b": {
                "vendor": "codex",
                "percent_left": 62,
                "label": "CANARY-GAUGE-LABEL primary",
                "resets_at": stamp(now + Duration::hours(3)),
                "observed_at": stamp(now - Duration::minutes(2)),
                "window_minutes": 300,
                "secondary_percent_left": 80,
                "secondary_label": "CANARY-GAUGE-LABEL weekly",
                "secondary_resets_at": stamp(now + Duration::days(3)),
                "secondary_window_minutes": 10080
            },
            "grok:c": {
                "vendor": "grok",
                "percent_left": 12.5,
                "label": "CANARY-GAUGE-LABEL grok",
                "observed_at": stamp(now - Duration::hours(8)),
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // An open breaker whose evidence path must never be emitted.
    fs::write(
        state.join("breaker-state.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "claude:a": {
                "caller": "cmd_accounts",
                "evidence_path": format!("{}/canary-evidence/pane.txt", canary.display()),
                "kind": "rolling",
                "reset_at": stamp(now + Duration::hours(1)),
                "rule": "claude_usage_limit_reached",
                "tripped_at": stamp(now - Duration::minutes(5)),
            }
        }))
        .unwrap(),
    )
    .unwrap();
    mv_engine::seatstate::set_cap(&state, "codex-b", Some(2)).unwrap();
    mv_engine::seatstate::set_prefer(&state, "codex-b", true).unwrap();
    mv_state::halt::write_halt_state(
        &state,
        &mv_state::halt::HaltState {
            halted: true,
            reason: Some(format!("fleet down: rotating token={CANARY_TOKEN}")),
            at: Some(stamp(now - Duration::minutes(30))),
        },
    )
    .unwrap();

    // alpha: one live worker task with a canary brief, a full cycle, a P1
    // card, and an ask from beta it has not answered.
    let worker = mv_engine::runner::naming::agent_name("alpha", "buil", None, "cxb", "al").unwrap();
    let nexus = mv_engine::fleet_start::nexus_agent_name("alpha", "cla", "al").unwrap();
    let task = "20261204-builder-abc123";
    fs::create_dir_all(alpha.join(".multiverse/tasks").join(task)).unwrap();
    fs::write(
        alpha.join(".multiverse/tasks").join(task).join("brief.md"),
        "# CANARY-BRIEF-TEXT\n",
    )
    .unwrap();
    fs::write(
        alpha.join(".multiverse/routing.log"),
        format!(
            "{dispatched}\tevent=dispatch\ttask={task}\tproject=alpha\trole=builder\taccount=codex-b\tpool=codex:b\tagent={worker}\toutcome=chain-primary\n\
             {started}\tevent=started\ttask={task}\tpane=w1:p2\n",
            dispatched = stamp(now - Duration::minutes(20)),
            started = stamp(now - Duration::minutes(19)),
        ),
    )
    .unwrap();
    let identity = |text: &str| text.to_string();
    mv_state::activity::send_message(
        &mv_state::activity::ProjectLog::open("alpha", alpha),
        "ask-1",
        "beta",
        "alpha",
        "CANARY-MAIL-BODY please answer",
        true,
        None,
        true,
        &identity,
    )
    .unwrap();
    mv_state::activity::send_message(
        &mv_state::activity::ProjectLog::open("beta", beta),
        "note-1",
        "alpha",
        "beta",
        "CANARY-MAIL-BODY fyi",
        false,
        None,
        true,
        &identity,
    )
    .unwrap();
    mv_state::backlog::add(
        alpha,
        "CANARY-BACKLOG-TITLE",
        "alpha",
        "CANARY-BACKLOG-WHY",
        None,
        None,
        None,
        "P1",
        None,
    )
    .unwrap();
    mv_state::backlog::add(
        alpha,
        "CANARY-BACKLOG-TITLE two",
        "alpha",
        "",
        None,
        None,
        None,
        "P2",
        None,
    )
    .unwrap();
    let mail_look = now - Duration::minutes(4);
    let reconcile = now - Duration::minutes(3);
    fs::write(
        alpha.join(".multiverse/activity.lastseen"),
        format!("1\t{}\n", stamp(mail_look)),
    )
    .unwrap();
    fs::write(
        alpha.join(".multiverse/orchestrator-pass"),
        format!(
            "reconcile={}\tbacklog={}\n",
            stamp(reconcile),
            stamp(reconcile)
        ),
    )
    .unwrap();
    fs::write(alpha.join(".multiverse/passdown.state"), "up\n").unwrap();
    fs::write(beta.join(".multiverse/passdown.state"), "quota-pending\n").unwrap();
    // Quiet projects: a short routing log so the timing run reads real logs.
    for (name, path) in projects.iter().skip(2) {
        let mut log = String::new();
        for index in 0..40 {
            log.push_str(&format!(
                "{}\tevent=dispatch\ttask=20261101-scout-{index:06x}\tproject={name}\trole=scout\taccount=codex-b\tpool=codex:b\toutcome=chain-primary\n\
                 {}\tevent=result\ttask=20261101-scout-{index:06x}\tstatus=done\tstate=done\trevisions=0\n",
                stamp(now - Duration::days(3)),
                stamp(now - Duration::days(3) + Duration::minutes(5)),
            ));
        }
        fs::write(path.join(".multiverse/routing.log"), log).unwrap();
    }

    let agents_file = root.join("outside/agents.json");
    fs::write(
        &agents_file,
        serde_json::json!({"result": {"agents": [
            {"pane_id": "w1:p1", "name": nexus, "agent_status": "idle"},
            {"pane_id": "w1:p2", "name": worker, "agent_status": "working"},
            {"pane_id": "w1:p3", "name": "operator-scratch-shell", "agent_status": "idle"},
        ]}})
        .to_string(),
    )
    .unwrap();
    let panes_dir = root.join("outside/panes");
    fs::create_dir_all(&panes_dir).unwrap();
    let calls_file = root.join("outside/herdr-calls.log");
    // The Herdr of these tests: the agents of a file, and for each pane its
    // text, a failure, or a canary that nothing may print.
    let mut rules = vec![
        serde_json::json!({"args": ["agent", "list", "..."], "if_env": "MV_TEST_HERDR_DOWN",
            "stderr": "herdr: socket unavailable\n", "code": 1}),
        serde_json::json!({"args": ["agent", "list", "..."], "stdout_file": agents_file}),
    ];
    for pane in 1..=6 {
        let id = format!("w1:p{pane}");
        let args = ["pane", "read", id.as_str(), "..."];
        let fail = panes_dir.join(format!("w1_p{pane}.fail"));
        let text = panes_dir.join(format!("w1_p{pane}.txt"));
        rules.push(serde_json::json!({"args": args, "if_file": fail,
            "stderr": "pane read failed\n", "code": 1}));
        rules.push(serde_json::json!({"args": args, "if_file": text, "stdout_file": text}));
    }
    rules.push(serde_json::json!({"args": ["pane", "read", "..."],
        "stdout": "CANARY-PANE-TEXT\n"}));
    rules.push(serde_json::json!({"code": 1}));
    let herdr = support::logging_stand_in(
        &root.join("outside"),
        "fake-herdr",
        Some(&calls_file),
        Value::from(rules),
    );
    Fleet {
        _temp: temp,
        state,
        config: config_path,
        herdr,
        agents_file,
        panes_dir,
        calls_file,
        projects,
        root,
    }
}

impl Fleet {
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_multiverse"));
        // Only executable lookup survives: no pane, socket, auth, config or
        // Git variable can connect this run to a real fleet.
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        support::keep_system_environment(&mut command);
        command
            .current_dir(self.root.join("outside"))
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("TEMP", self.root.join("tmp"))
            .env("TMP", self.root.join("tmp"))
            .env("XDG_CONFIG_HOME", self.root.join("home/.config"))
            .env("XDG_STATE_HOME", self.root.join("home/.local/state"))
            .env("HERDR_PLUGIN_CONFIG_DIR", self.root.join("config"))
            .env("HERDR_PLUGIN_STATE_DIR", &self.state)
            .env("MULTIVERSE_CONFIG", &self.config)
            .env("MULTIVERSE_STATE_DIR", &self.state)
            .env("MULTIVERSE_ALLOW_TEMP_PROJECTS", "1")
            .env("HERDR_BIN_PATH", &self.herdr)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(mv_state::worktrees::CWD_PROBE_OVERRIDE_ENV, "none")
            // Canary credentials in the environment.
            .env("ANTHROPIC_API_KEY", CANARY_TOKEN)
            .env("OPENAI_API_KEY", CANARY_TOKEN);
        command
    }

    fn status(&self, herdr_down: bool) -> (Output, Value) {
        let mut command = self.command();
        command.args(["status", "--json"]);
        if herdr_down {
            command.env("MV_TEST_HERDR_DOWN", "1");
        }
        let output = command.output().expect("run built multiverse binary");
        assert_code(&output, 0);
        let text = stdout(&output);
        assert_eq!(text.lines().count(), 1, "one line of JSON: {text}");
        let doc: Value = serde_json::from_str(&text).expect("stdout is JSON");
        (output, doc)
    }

    fn set_pane_text(&self, pane_id: &str, text: &str) {
        let key = pane_id.replace(':', "_");
        fs::write(self.panes_dir.join(format!("{key}.txt")), text).unwrap();
    }

    fn set_pane_read_fail(&self, pane_id: &str) {
        let key = pane_id.replace(':', "_");
        fs::write(self.panes_dir.join(format!("{key}.fail")), "fail\n").unwrap();
    }

    fn herdr_calls(&self) -> Vec<String> {
        fs::read_to_string(&self.calls_file)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// `type` or `type|null` per leaf; arrays hold one element template that
/// every actual element must match. Objects must match key-for-key.
fn check_shape(template: &Value, actual: &Value, at: &str) {
    match template {
        Value::String(kinds) => {
            let kind = match actual {
                Value::Null => "null",
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            assert!(
                kinds.split('|').any(|k| k == kind),
                "{at}: expected {kinds}, got {actual}"
            );
        }
        Value::Object(fields) => {
            let Value::Object(actual_fields) = actual else {
                panic!("{at}: expected an object, got {actual}");
            };
            let want: Vec<&String> = fields.keys().collect();
            let got: Vec<&String> = actual_fields.keys().collect();
            assert_eq!(got, want, "{at}: field set");
            for (key, sub) in fields {
                check_shape(sub, &actual_fields[key], &format!("{at}.{key}"));
            }
        }
        Value::Array(element) => {
            let Value::Array(items) = actual else {
                panic!("{at}: expected an array, got {actual}");
            };
            for (index, item) in items.iter().enumerate() {
                check_shape(&element[0], item, &format!("{at}[{index}]"));
            }
        }
        other => panic!("bad template at {at}: {other}"),
    }
}

const SHAPE: &str = r#"{
  "schema_version": "number",
  "kind": "string",
  "generated_at": "string",
  "producer": {"version": "string", "trigger": "string", "interval_s": "number|null", "herdr_ok": "bool"},
  "fleet": {
    "max_concurrent": "number",
    "workers": "number|null",
    "working": "number|null",
    "unrecognized": "number|null",
    "halt": {"halted": "bool", "kind": "string|null", "reason": "string|null", "since": "string|null"},
    "heavy_slots": {"pools": [{
      "pool": "string",
      "capacity": "number",
      "held": "number",
      "orphaned": "bool",
      "external": "bool",
      "holders": [{
        "request_id": "string",
        "project": "string|null",
        "task": "string|null",
        "role": "string|null",
        "label": "string",
        "since": "string|null",
        "age_s": "number|null"
      }],
      "waiting": [{
        "request_id": "string",
        "project": "string|null",
        "task": "string|null",
        "role": "string|null",
        "label": "string",
        "queued_at": "string|null",
        "position": "number"
      }],
      "orphans": [{
        "slot": "number",
        "request_id": "string|null",
        "project": "string|null",
        "task": "string|null",
        "role": "string|null",
        "label": "string|null",
        "since": "string|null",
        "age_s": "number|null",
        "pgid": "number|null",
        "pgid_alive": "bool|null"
      }]
    }]},
    "grants": "object|null",
    "own_queues": [{"project": "string", "used": "number", "max_lanes": "number", "seat": "string|null"}],
    "dispatch_queue": {"waiting": "number", "by_project": [{"project": "string", "waiting": "number", "wait_seconds_p50": "number", "wait_seconds_max": "number"}]}
  },
  "seats": [{
    "name": "string",
    "vendor": "string",
    "pool": "string",
    "usage": "object|null",
    "open": "number|null",
    "cap": "number|null",
    "preferred": "bool",
    "available": "bool",
    "breaker": {"state": "string", "kind": "string|null", "rule": "string|null", "reset_at": "string|null", "manual": "bool"},
    "max_lanes": "number|null",
    "effective_cap": "number|null"
  }],
  "projects": [{
    "name": "string",
    "short": "string",
    "nexus": {"alive": "bool|null", "parked": "bool|null"},
    "passdown_state": "string|null",
    "lanes": {"running": "number|null", "blocked": "number|null", "awaiting": "number|null", "needs_nexus": "number|null", "acknowledged": "number|null"},
    "owed_replies": "number|null",
    "unread_mail": "number|null",
    "p1_open": "number|null",
    "last_cycle_at": "string|null",
    "seat": "string|null",
    "queue": "string",
    "max_lanes": "number|null",
    "seat_caps": "object",
    "single_vendor_review": "bool",
    "borrowed_critics": "array",
    "seat_lanes": "array|null",
    "github": "object|null"
  }],
  "blocked": "array|null"
}"#;

const BLOCKED_ENTRY_SHAPE: &str = r#"{
  "project": "string|null",
  "task": "string|null",
  "role": "string|null",
  "seat": "string|null",
  "dialog_kind": "string",
  "rule": "string|null",
  "since": "string|null",
  "age_s": "number|null"
}"#;

const USAGE_SHAPE: &str = r#"{
  "source": "string",
  "pct_left": "number|null",
  "window": "string|null",
  "window_minutes": "number|null",
  "resets_at": "string|null",
  "observed_at": "string|null",
  "stale": "bool",
  "last_error": "null",
  "secondary": "object|null"
}"#;

const SECONDARY_SHAPE: &str =
    r#"{"pct_left": "number|null", "window": "string|null", "resets_at": "string|null"}"#;

fn seat<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["seats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|seat| seat["name"] == name)
        .unwrap_or_else(|| panic!("seat {name} missing: {doc}"))
}

fn project<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["name"] == name)
        .unwrap_or_else(|| panic!("project {name} missing: {doc}"))
}

fn is_utc_z(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| text.len() == 20 && text.ends_with('Z') && text.as_bytes()[10] == b'T')
}

#[test]
fn status_json_matches_the_v1_golden_shape_and_values() {
    let fleet = fleet(0);
    let (output, doc) = fleet.status(false);

    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    // `Value` sorts keys, so pin the raw top-level order separately: the
    // typed structs emit §4's declaration order.
    let raw = stdout(&output);
    let positions: Vec<usize> = [
        "\"schema_version\"",
        "\"kind\"",
        "\"generated_at\"",
        "\"producer\"",
        "\"fleet\"",
        "\"seats\"",
        "\"projects\"",
        "\"blocked\"",
    ]
    .iter()
    .map(|key| raw.find(key).unwrap_or_else(|| panic!("{key} missing")))
    .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{raw}");
    for seat in doc["seats"].as_array().unwrap() {
        if !seat["usage"].is_null() {
            check_shape(
                &serde_json::from_str(USAGE_SHAPE).unwrap(),
                &seat["usage"],
                "usage",
            );
            if !seat["usage"]["secondary"].is_null() {
                check_shape(
                    &serde_json::from_str(SECONDARY_SHAPE).unwrap(),
                    &seat["usage"]["secondary"],
                    "secondary",
                );
            }
        }
    }

    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["kind"], "multiverse.status");
    assert!(is_utc_z(&doc["generated_at"]), "{}", doc["generated_at"]);
    assert_eq!(doc["producer"]["trigger"], "command");
    assert_eq!(doc["producer"]["interval_s"], Value::Null);
    assert_eq!(doc["producer"]["herdr_ok"], true);
    assert_eq!(doc["producer"]["version"], env!("CARGO_PKG_VERSION"));

    let f = &doc["fleet"];
    assert_eq!(f["max_concurrent"], 4);
    assert_eq!(f["workers"], 1);
    assert_eq!(f["working"], 1);
    assert_eq!(f["unrecognized"], 1, "only operator-scratch-shell");
    assert_eq!(
        f["heavy_slots"],
        idle_heavy_slots(),
        "no heavy/ directory reads as an idle local pool"
    );
    assert_eq!(
        f["grants"],
        serde_json::json!({"reserved": 0, "entries": []}),
        "no grant-state.json reads as an empty, known reservation set"
    );
    assert_eq!(
        f["dispatch_queue"],
        serde_json::json!({"waiting": 0, "by_project": []}),
        "no dispatch tickets reads as waiting 0 and []"
    );
    assert_eq!(f["halt"]["halted"], true);
    assert_eq!(f["halt"]["kind"], "fleet_down");
    assert!(is_utc_z(&f["halt"]["since"]));

    // Seats are sorted by name.
    let names: Vec<&str> = doc["seats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["claude-a", "codex-b", "grok-c", "spare-d"]);
    let codex = seat(&doc, "codex-b");
    assert_eq!(codex["pool"], "codex:b");
    assert_eq!(codex["open"], 1);
    assert_eq!(codex["cap"], 2);
    assert_eq!(codex["preferred"], true);
    assert_eq!(codex["available"], true);
    assert_eq!(codex["breaker"]["state"], "closed");
    let usage = &codex["usage"];
    assert_eq!(
        usage["source"],
        format!("builtin:{}", codex["vendor"].as_str().unwrap())
    );
    assert_eq!(usage["pct_left"], 62);
    assert_eq!(usage["window"], "5h");
    assert_eq!(usage["window_minutes"], 300);
    assert_eq!(usage["stale"], false);
    assert!(is_utc_z(&usage["resets_at"]) && is_utc_z(&usage["observed_at"]));
    assert_eq!(usage["secondary"]["pct_left"], 80);
    assert_eq!(usage["secondary"]["window"], "weekly");

    let claude = seat(&doc, "claude-a");
    assert_eq!(
        claude["open"], 1,
        "the live Nexus pane sits on the interactive seat"
    );
    assert_eq!(claude["cap"], Value::Null);
    assert_eq!(
        claude["usage"],
        Value::Null,
        "no stored gauge, no live read"
    );
    assert_eq!(claude["breaker"]["state"], "open");
    assert_eq!(claude["breaker"]["kind"], "rolling");
    assert_eq!(claude["breaker"]["rule"], "claude_usage_limit_reached");
    assert!(is_utc_z(&claude["breaker"]["reset_at"]));

    let grok = seat(&doc, "grok-c");
    assert_eq!(grok["available"], true);
    assert_eq!(grok["open"], 0);
    assert_eq!(grok["usage"]["pct_left"], 12.5);
    assert_eq!(
        grok["usage"]["stale"], true,
        "8h-old reading is past the 6h cap"
    );
    assert_eq!(grok["usage"]["secondary"], Value::Null);
    let spare = seat(&doc, "spare-d");
    assert_eq!(spare["available"], false);
    assert_eq!(spare["usage"], Value::Null);

    // Projects keep config declaration order.
    let names: Vec<&str> = doc["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta"]);
    let alpha = project(&doc, "alpha");
    assert_eq!(alpha["short"], "al");
    assert_eq!(alpha["nexus"]["alive"], true);
    assert_eq!(alpha["nexus"]["parked"], false);
    assert_eq!(alpha["passdown_state"], "up");
    assert_eq!(alpha["lanes"]["running"], 1);
    assert_eq!(alpha["lanes"]["blocked"], 0);
    assert_eq!(alpha["lanes"]["awaiting"], 0);
    assert_eq!(alpha["owed_replies"], 1);
    assert_eq!(alpha["unread_mail"], 1);
    assert_eq!(alpha["p1_open"], 1);
    assert!(
        is_utc_z(&alpha["last_cycle_at"]),
        "{}",
        alpha["last_cycle_at"]
    );
    let beta = project(&doc, "beta");
    assert_eq!(beta["nexus"]["alive"], false);
    assert_eq!(beta["passdown_state"], "quota-pending");
    assert_eq!(beta["owed_replies"], 0);
    assert_eq!(beta["unread_mail"], 1);
    assert_eq!(beta["p1_open"], 0);
    assert_eq!(beta["last_cycle_at"], Value::Null, "no cycle stamps at all");
    assert_eq!(beta["lanes"]["running"], 0);

    // No blocked agents in the baseline fixture: empty array and zero pane reads.
    assert_eq!(doc["blocked"], serde_json::json!([]));
    assert_eq!(fleet.herdr_calls(), ["agent list"]);
}

#[test]
fn unreachable_herdr_gives_null_not_zero_for_every_herdr_derived_field() {
    let fleet = fleet(0);
    let (_, doc) = fleet.status(true);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    assert_eq!(doc["producer"]["herdr_ok"], false);
    assert_eq!(
        doc["blocked"],
        Value::Null,
        "blocked must be null, not [], when Herdr is unreachable"
    );
    for field in ["workers", "working", "unrecognized"] {
        assert_eq!(doc["fleet"][field], Value::Null, "fleet.{field}");
    }
    for seat in doc["seats"].as_array().unwrap() {
        assert_eq!(seat["open"], Value::Null, "{}", seat["name"]);
    }
    for project in doc["projects"].as_array().unwrap() {
        for field in ["alive", "parked"] {
            assert_eq!(project["nexus"][field], Value::Null, "{}", project["name"]);
        }
        for field in [
            "running",
            "blocked",
            "awaiting",
            "needs_nexus",
            "acknowledged",
        ] {
            assert_eq!(project["lanes"][field], Value::Null, "{}", project["name"]);
        }
    }
    // State-only facts stay known.
    assert_eq!(doc["fleet"]["max_concurrent"], 4);
    assert_eq!(
        doc["fleet"]["heavy_slots"],
        idle_heavy_slots(),
        "heavy slots are state-file facts, not Herdr facts"
    );
    assert_eq!(
        doc["fleet"]["grants"],
        serde_json::json!({"reserved": 0, "entries": []}),
        "grants are state-file facts, not Herdr facts"
    );
    assert_eq!(doc["fleet"]["halt"]["halted"], true);
    assert_eq!(seat(&doc, "codex-b")["cap"], 2);
    assert_eq!(project(&doc, "alpha")["owed_replies"], 1);
    assert_eq!(project(&doc, "alpha")["p1_open"], 1);
}

type Tree = BTreeMap<PathBuf, (Option<Vec<u8>>, SystemTime, u32)>;

/// Every file and directory under `root`: bytes (files only), mtime, and
/// mode (0 on Windows, which has none).
fn tree(root: &Path) -> Tree {
    #[cfg(unix)]
    fn mode(meta: &fs::Metadata) -> u32 {
        meta.mode()
    }
    #[cfg(windows)]
    fn mode(_: &fs::Metadata) -> u32 {
        0
    }
    fn walk(base: &Path, current: &Path, out: &mut Tree) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let bytes = meta.is_file().then(|| fs::read(&path).unwrap());
            out.insert(
                path.strip_prefix(base).unwrap().to_owned(),
                (bytes, meta.modified().unwrap(), mode(&meta)),
            );
            if meta.is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Tree::new();
    let meta = fs::metadata(root).unwrap();
    out.insert(
        PathBuf::new(),
        (None, meta.modified().unwrap(), mode(&meta)),
    );
    walk(root, root, &mut out);
    out
}

// Unix only: a sweep asks the tools of the host, here shell scripts.
/// Falsifier: the state dir, the config dir, HOME and every project tree
/// are identical (tree, bytes, mtimes) after `status` runs, with Herdr up
/// and with Herdr down — and `MULTIVERSE_GROK_BIN` is never spawned. The
/// positive control proves the sentinel script works: the write-path
/// `sweep --tick` does spawn it (using the test-only grok probe timeout
/// override so first exec of a newly written script does not race the 2s
/// production deadline under host load, card `20261207-b-5f828f`).
#[cfg(unix)]
#[test]
fn status_writes_nothing_and_never_spawns_grok() {
    const GROK_CONTROL_TIMEOUT_MS: &str = "20000";

    let fleet = fleet(0);
    let sentinel = fleet.root.join("outside/grok-invoked");
    let grok = fleet.root.join("outside/fake-grok");
    write_executable(
        &grok,
        &format!(
            "#!/bin/sh\nprintf 'invoked\\n' > '{}'\nprintf '%s\\n' '{{\"left_pct\":91}}'\n",
            sentinel.display()
        ),
    );
    let watched = ["state", "config", "home", CANARY_DIR];
    let before: Vec<Tree> = watched.iter().map(|d| tree(&fleet.root.join(d))).collect();

    for herdr_down in [false, true] {
        let mut command = fleet.command();
        command
            .args(["status", "--json"])
            .env(mv_engine::usage::GROK_BIN_ENV, &grok)
            .env(
                mv_engine::usage::GROK_USAGE_TIMEOUT_OVERRIDE_ENV,
                GROK_CONTROL_TIMEOUT_MS,
            );
        if herdr_down {
            command.env("MV_TEST_HERDR_DOWN", "1");
        }
        assert_code(&command.output().unwrap(), 0);
    }
    let after: Vec<Tree> = watched.iter().map(|d| tree(&fleet.root.join(d))).collect();
    for ((dir, before), after) in watched.iter().zip(&before).zip(&after) {
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>(),
            "{dir}: tree changed"
        );
        for (path, entry) in before {
            assert_eq!(
                Some(entry),
                after.get(path),
                "{dir}/{}: changed",
                path.display()
            );
        }
    }
    assert!(
        !sentinel.exists(),
        "status must never spawn MULTIVERSE_GROK_BIN"
    );

    // Read paths (`accounts`, `accounts usage`) must also never spawn `grok`.
    for argv in [&["accounts"][..], &["accounts", "usage"][..]] {
        let output = fleet
            .command()
            .args(argv)
            .env(mv_engine::usage::GROK_BIN_ENV, &grok)
            .env(
                mv_engine::usage::GROK_USAGE_TIMEOUT_OVERRIDE_ENV,
                GROK_CONTROL_TIMEOUT_MS,
            )
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert!(
            !sentinel.exists(),
            "{argv:?} must never spawn MULTIVERSE_GROK_BIN"
        );
    }

    // Positive control: the write path (`sweep --tick` when unhalted) spawns the same script.
    let _ = fs::remove_file(fleet.state.join("halt"));
    let output = fleet
        .command()
        .args(["sweep", "--tick"])
        .env(mv_engine::usage::GROK_BIN_ENV, &grok)
        .env(
            mv_engine::usage::GROK_USAGE_TIMEOUT_OVERRIDE_ENV,
            GROK_CONTROL_TIMEOUT_MS,
        )
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(
        sentinel.exists(),
        "control: `sweep --tick` should spawn the sentinel grok\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// Unix only: a sweep asks the tools of the host, here shell scripts.
/// Card `20261207-b-5f828f`: prove the test-only timeout override reaches
/// `mv_engine::usage::run_grok_usage_command` inside the `multiverse` binary:
/// a fake `grok` that sleeps past the 2s production deadline still runs to
/// completion and records its gauge when `MULTIVERSE_TEST_GROK_TIMEOUT_MS`
/// extends the budget.
#[cfg(unix)]
#[test]
fn sweep_grok_probe_honours_test_timeout_override() {
    let fleet = fleet(0);
    let _ = fs::remove_file(fleet.state.join("halt"));
    let sentinel = fleet.root.join("outside/slow-grok-invoked");
    let grok = fleet.root.join("outside/slow-fake-grok");
    write_executable(
        &grok,
        &format!(
            "#!/bin/sh\nsleep 3\nprintf 'invoked\\n' > '{}'\nprintf '%s\\n' '{{\"left_pct\":91}}'\n",
            sentinel.display()
        ),
    );
    let output = fleet
        .command()
        .args(["sweep", "--tick"])
        .env(mv_engine::usage::GROK_BIN_ENV, &grok)
        // Card `20261212-b-dd1ba7`: 120s, so a loaded host never times out
        // the 3s fake; the production 2s budget still would.
        .env(mv_engine::usage::GROK_USAGE_TIMEOUT_OVERRIDE_ENV, "120000")
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(
        sentinel.exists(),
        "test-only timeout override should let a >2s fake grok complete\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let gauges = mv_state::gauge::load(&fleet.state);
    assert_eq!(
        gauges.get("grok:c").and_then(|entry| entry.percent_left),
        Some(91.0),
        "completed grok probe should update gauge-state.json"
    );
}

/// §4a unknown vs empty: an unreadable grant store is `fleet.grants: null`
/// with the rest of the feed intact and exit 0, never zero reservations.
#[test]
fn corrupt_grant_state_gives_null_grants_without_failing_status() {
    let fleet = fleet(0);
    let path = fleet.state.join("grant-state.json");
    fs::write(&path, "{not json").unwrap();
    let (_, doc) = fleet.status(false);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    assert_eq!(doc["fleet"]["grants"], Value::Null);
    assert_eq!(doc["fleet"]["max_concurrent"], 4);
    assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");
}

/// Unreadable dispatch-queue tickets are `fleet.dispatch_queue: null`,
/// never `{ waiting: 0, by_project: [] }`. Readable empty stays that
/// object. No extra field is added, so the readable JSON shape is
/// unchanged (`schema_version` 1).
#[test]
fn corrupt_dispatch_queue_is_null_not_empty() {
    let fleet = fleet(0);
    let (_, empty) = fleet.status(false);
    assert_eq!(
        empty["fleet"]["dispatch_queue"],
        serde_json::json!({"waiting": 0, "by_project": []}),
        "missing tickets are an empty queue, not null"
    );
    let tickets = fleet.state.join("dispatch-queue/tickets");
    fs::create_dir_all(&tickets).unwrap();
    let ticket = tickets.join("000000000003-20261209-builder-aaaaaa.json");
    fs::write(&ticket, "{").unwrap();
    let (output, doc) = fleet.status(false);
    assert_code(&output, 0);
    assert_eq!(doc["fleet"]["dispatch_queue"], Value::Null);
    assert_eq!(doc["schema_version"], 1);
    let fleet_keys: Vec<&str> = doc["fleet"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        !fleet_keys.contains(&"dispatch_queue_error"),
        "readable-case JSON keys must stay: {fleet_keys:?}"
    );
    assert_eq!(fs::read_to_string(&ticket).unwrap(), "{");
}

/// The `fleet.heavy_slots` value for a fleet with no `heavy/` directory and
/// default `[heavy]` config: one idle local pool, never `null`.
fn idle_heavy_slots() -> Value {
    serde_json::json!({"pools": [{
        "pool": "local", "capacity": 1, "held": 0, "orphaned": false, "external": false,
        "holders": [], "waiting": [], "orphans": []
    }]})
}

#[cfg(unix)]
fn heavy_meta(task: &str, label: &str) -> mv_state::heavy_store::TicketMeta {
    mv_state::heavy_store::TicketMeta {
        project: Some("alpha".into()),
        task_id: Some(task.into()),
        role: Some("builder".into()),
        label: label.into(),
        deadline: None,
    }
}

/// Lock `path` exclusively from this test process, as an outside holder
/// would; the lock lasts until the returned file is dropped.
#[cfg(unix)]
fn hold_exclusive(path: &Path) -> fs::File {
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .unwrap();
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    file
}

// Unix only: it holds the lock of a `heavy` slot, which Windows does not run yet.
/// D4: a live holder and a waiter are reported in queue order with the
/// same pool shape `heavy status --json` uses, with Herdr up or down, and
/// reading them creates or changes nothing under `heavy/`.
#[cfg(unix)]
#[test]
fn heavy_slots_report_the_live_holder_and_waiters_in_queue_order() {
    let fleet = fleet(0);
    let mut first = mv_state::heavy_store::enqueue(
        &fleet.state,
        "local",
        heavy_meta("20261206-builder-aaaaaa", "cargo test"),
    )
    .unwrap();
    let _slot = first.try_admit(1).unwrap().expect("head of an idle queue");
    let second = mv_state::heavy_store::enqueue(
        &fleet.state,
        "local",
        heavy_meta("20261206-builder-bbbbbb", "release-check"),
    )
    .unwrap();
    let before = tree(&fleet.state.join("heavy"));
    for herdr_down in [false, true] {
        let (_, doc) = fleet.status(herdr_down);
        check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
        let pools = doc["fleet"]["heavy_slots"]["pools"].as_array().unwrap();
        assert_eq!(pools.len(), 1, "no build_host: local pool only");
        let local = &pools[0];
        assert_eq!(local["pool"], "local");
        assert_eq!(local["capacity"], 1);
        assert_eq!(local["held"], 1);
        assert_eq!(local["orphaned"], false);
        assert_eq!(local["external"], false);
        let holder = &local["holders"][0];
        assert_eq!(holder["request_id"], first.request_id());
        assert_eq!(holder["project"], "alpha");
        assert_eq!(holder["task"], "20261206-builder-aaaaaa");
        assert_eq!(holder["role"], "builder");
        assert_eq!(holder["label"], "cargo test");
        assert!(is_utc_z(&holder["since"]), "{}", holder["since"]);
        assert!(holder["age_s"].is_u64());
        assert_eq!(local["holders"].as_array().unwrap().len(), 1);
        let waiter = &local["waiting"][0];
        assert_eq!(waiter["request_id"], second.request_id());
        assert_eq!(waiter["task"], "20261206-builder-bbbbbb");
        assert_eq!(waiter["label"], "release-check");
        assert_eq!(waiter["position"], 1);
        assert!(is_utc_z(&waiter["queued_at"]), "{}", waiter["queued_at"]);
        assert_eq!(local["waiting"].as_array().unwrap().len(), 1);
    }
    assert_eq!(
        before,
        tree(&fleet.state.join("heavy")),
        "status wrote heavy/"
    );
}

// Unix only: it holds the lock of a `heavy` slot, which Windows does not run yet.
/// A slot held with no live ticket (a descendant that outlived its
/// wrapper) is `orphaned`, not idle and not external.
#[cfg(unix)]
#[test]
fn heavy_slots_report_an_orphaned_slot() {
    let fleet = fleet(0);
    let heavy = fleet.state.join("heavy");
    fs::create_dir_all(&heavy).unwrap();
    let _slot = hold_exclusive(&heavy.join("local.slot.lock"));
    let (_, doc) = fleet.status(false);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    let local = &doc["fleet"]["heavy_slots"]["pools"][0];
    assert_eq!(local["held"], 1);
    assert_eq!(local["orphaned"], true);
    assert_eq!(local["external"], false);
    assert_eq!(local["holders"], serde_json::json!([]));
    assert_eq!(
        local["orphans"],
        serde_json::json!([{"slot": 0, "request_id": null, "project": null, "task": null,
            "role": null, "label": null, "since": null, "age_s": null,
            "pgid": null, "pgid_alive": null}]),
        "no holder record: nothing to attribute"
    );
}

// Unix only: it holds the lock of a `heavy` slot, which Windows does not run yet.
/// An orphaned slot is attributed from its holder record: the last
/// admission's identity and recorded `pgid`, with no pid, cwd or path. A
/// record written before attribution existed (only `request_id` and
/// `admitted_at`) still reads, with every other field `null`.
#[cfg(unix)]
#[test]
fn heavy_slots_attribute_an_orphan_from_its_holder_record() {
    let fleet = fleet(0);
    let heavy = fleet.state.join("heavy");
    fs::create_dir_all(&heavy).unwrap();
    let _slot = hold_exclusive(&heavy.join("local.slot.lock"));
    let holder = heavy.join("local.holder.json");
    fs::write(
        &holder,
        r#"{"schema_version":1,"request_id":"h-0123456789ab","admitted_at":"2026-12-21T02:00:00Z"}"#,
    )
    .unwrap();
    let (_, doc) = fleet.status(false);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    let orphan = &doc["fleet"]["heavy_slots"]["pools"][0]["orphans"][0];
    assert_eq!(orphan["request_id"], "h-0123456789ab");
    assert_eq!(orphan["since"], "2026-12-21T02:00:00Z");
    assert!(orphan["age_s"].is_u64());
    for key in ["project", "task", "role", "label", "pgid", "pgid_alive"] {
        assert!(orphan[key].is_null(), "old record {key}: {orphan}");
    }

    // A group number no process can hold: probed, never signalled, empty.
    fs::write(
        &holder,
        r#"{"schema_version":1,"request_id":"h-0123456789ab","admitted_at":"2026-12-21T02:00:00Z",
        "project":"alpha","task_id":"20261221-builder-aaaaaa","role":"builder",
        "label":"token=secret-value cargo","pid":2147483646,"pgid":2147483646,"cwd":"/canary/cwd"}"#,
    )
    .unwrap();
    let (output, doc) = fleet.status(false);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    let orphan = &doc["fleet"]["heavy_slots"]["pools"][0]["orphans"][0];
    assert_eq!(orphan["project"], "alpha");
    assert_eq!(orphan["task"], "20261221-builder-aaaaaa");
    assert_eq!(orphan["role"], "builder");
    assert_eq!(orphan["pgid"], 2147483646u32);
    assert_eq!(orphan["pgid_alive"], false);
    let text = stdout(&output);
    assert!(!text.contains("secret-value"), "label not redacted: {text}");
    assert!(!text.contains("/canary/cwd"), "cwd leaked: {text}");
}

/// Compact `serde_json::to_string` of `HeavySlots` as `status --json` emits
/// it (`status.rs` `encode`: one line, no spaces). Field order is the
/// `HeavySlots` / `HeavyPool` declaration order; there is no
/// `skip_serializing_if`. Default `[heavy]` is one local pool of capacity 1.
///
/// The live-holder case (`heavy_slots_report_the_live_holder_and_waiters_in_queue_order`)
/// is skipped: its `since` / `age_s` values move with the clock.
#[cfg(unix)]
const HEAVY_SLOTS_IDLE_JSON: &str = r#""heavy_slots":{"pools":[{"pool":"local","capacity":1,"held":0,"orphaned":false,"external":false,"holders":[],"waiting":[],"orphans":[]}]}"#;
#[cfg(unix)]
const HEAVY_SLOTS_ORPHANED_JSON: &str = r#""heavy_slots":{"pools":[{"pool":"local","capacity":1,"held":1,"orphaned":true,"external":false,"holders":[],"waiting":[],"orphans":[{"slot":0,"request_id":null,"project":null,"task":null,"role":null,"label":null,"since":null,"age_s":null,"pgid":null,"pgid_alive":null}]}]}"#;

/// Slice `"heavy_slots":{...}` out of compact `status --json` stdout by
/// counting braces outside strings. Never re-serialize parsed JSON.
#[cfg(unix)]
fn heavy_slots_member(stdout: &str) -> &str {
    const KEY: &str = "\"heavy_slots\":";
    let start = stdout
        .find(KEY)
        .unwrap_or_else(|| panic!("heavy_slots missing: {stdout}"));
    let after_key = start + KEY.len();
    let rest = &stdout[after_key..];
    let ws = rest.bytes().take_while(u8::is_ascii_whitespace).count();
    assert!(
        rest.as_bytes().get(ws) == Some(&b'{'),
        "heavy_slots value is not an object: {stdout}"
    );
    let object_at = after_key + ws;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (i, ch) in stdout[object_at..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &stdout[start..object_at + i + ch.len_utf8()];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced heavy_slots object: {stdout}");
}

// Unix only: it holds the lock of a `heavy` slot, which Windows does not run yet.
/// Byte-exact pin of `fleet.heavy_slots` as `status --json` prints it:
/// idle (no `heavy/` directory) with Herdr up or down, and an orphaned
/// slot whose holders stay empty so the bytes do not move with time.
#[cfg(unix)]
#[test]
fn heavy_slots_json_bytes_match_the_golden() {
    let fleet = fleet(0);
    for herdr_down in [false, true] {
        let (output, _) = fleet.status(herdr_down);
        assert_eq!(
            heavy_slots_member(&stdout(&output)),
            HEAVY_SLOTS_IDLE_JSON,
            "herdr_down={herdr_down}"
        );
    }

    let heavy = fleet.state.join("heavy");
    fs::create_dir_all(&heavy).unwrap();
    let _slot = hold_exclusive(&heavy.join("local.slot.lock"));
    let (output, _) = fleet.status(false);
    assert_eq!(
        heavy_slots_member(&stdout(&output)),
        HEAVY_SLOTS_ORPHANED_JSON
    );
}

// Unix only: it holds the lock of a `heavy` slot, which Windows does not run yet.
/// Critic note N2: an outside holder of `[heavy] host_lock` (a manual
/// `flock` user or another state dir) is reported `external`, never
/// `orphaned`. A configured `build_host` adds a `remote` pool whose alias
/// never appears in the feed.
#[cfg(unix)]
#[test]
fn heavy_slots_report_an_external_host_lock_holder_not_an_orphan() {
    let fleet = fleet(0);
    let host_lock = fleet.root.join("outside/host.lock");
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(&fleet.config)
        .unwrap();
    std::io::Write::write_all(
        &mut config,
        format!(
            "\n[heavy]\nhost_lock = '{}'\nbuild_host = '{CANARY_HOST}'\n",
            host_lock.display()
        )
        .as_bytes(),
    )
    .unwrap();
    drop(config);

    let (output, doc) = fleet.status(false);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    let pools = &doc["fleet"]["heavy_slots"]["pools"];
    assert_eq!(
        pools[0],
        idle_heavy_slots()["pools"][0],
        "missing host lock"
    );
    assert_eq!(
        pools[1],
        serde_json::json!({
            "pool": "remote", "capacity": 1, "held": 0, "orphaned": false, "external": false,
            "holders": [], "waiting": [], "orphans": []
        })
    );
    assert!(!host_lock.exists(), "status must not create the host lock");

    let held = hold_exclusive(&host_lock);
    let (held_output, doc) = fleet.status(false);
    let local = &doc["fleet"]["heavy_slots"]["pools"][0];
    assert_eq!(local["held"], 1);
    assert_eq!(local["external"], true);
    assert_eq!(
        local["orphaned"], false,
        "an outside holder is not an orphan"
    );
    assert_eq!(local["holders"], serde_json::json!([]));
    assert_eq!(doc["fleet"]["heavy_slots"]["pools"][1]["held"], 0);
    for text in [stdout(&output), stdout(&held_output)] {
        assert!(!text.contains(CANARY_HOST), "build_host leaked: {text}");
        assert!(!text.contains('/'), "a path leaked: {text}");
    }

    drop(held);
    let (_, doc) = fleet.status(false);
    assert_eq!(doc["fleet"]["heavy_slots"]["pools"][0]["external"], false);
    assert_eq!(doc["fleet"]["heavy_slots"]["pools"][0]["held"], 0);
}

/// Falsifier for D4 unknown vs idle: a corrupt ticket (or holder record)
/// makes `fleet.heavy_slots` `null` with the rest of the feed intact and
/// exit 0 — never an idle pool with `held: 0`. Herdr being down does not
/// change that.
#[test]
fn corrupt_heavy_state_gives_null_heavy_slots_without_failing_status() {
    let fleet = fleet(0);
    let tickets = fleet.state.join("heavy/tickets/local");
    fs::create_dir_all(&tickets).unwrap();
    let ticket = tickets.join("000000000001-h-0123456789ab.json");
    fs::write(&ticket, "{not json").unwrap();
    for herdr_down in [false, true] {
        let (_, doc) = fleet.status(herdr_down);
        assert_eq!(doc["fleet"]["heavy_slots"], Value::Null);
        assert_eq!(doc["fleet"]["max_concurrent"], 4);
        assert_eq!(
            doc["fleet"]["grants"],
            serde_json::json!({"reserved": 0, "entries": []})
        );
    }
    assert_eq!(fs::read_to_string(&ticket).unwrap(), "{not json");

    fs::remove_file(&ticket).unwrap();
    let (_, doc) = fleet.status(false);
    assert_eq!(doc["fleet"]["heavy_slots"], idle_heavy_slots(), "control");

    fs::write(fleet.state.join("heavy/local.holder.json"), "{}").unwrap();
    let (_, doc) = fleet.status(false);
    assert_eq!(doc["fleet"]["heavy_slots"], Value::Null, "corrupt holder");
}

/// §5 enforcement: no canary credential, identity, path, host, or content
/// string appears in the output, with Herdr up or down.
#[test]
fn status_emits_no_canary_secret_path_host_or_content() {
    let fleet = fleet(0);
    for herdr_down in [false, true] {
        let (output, _) = fleet.status(herdr_down);
        let text = stdout(&output);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let mut command = fleet.command();
        command.args(["status", "--write"]);
        if herdr_down {
            command.env("MV_TEST_HERDR_DOWN", "1");
        }
        let written = command.output().unwrap();
        assert_code(&written, 0);
        let snapshot = fs::read_to_string(fleet.state.join("status/status.json")).unwrap();
        for haystack in [&text, &stderr, &snapshot] {
            for needle in [
                CANARY_TOKEN,
                "CANARYTOKEN",
                CANARY_EMAIL,
                CANARY_HOST,
                CANARY_DIR,
            ]
            .iter()
            .chain(CANARY_TEXTS)
            {
                assert!(!haystack.contains(needle), "{needle} leaked: {haystack}");
            }
            // As it is, and as JSON writes a Windows path.
            let root = fleet.root.to_str().unwrap();
            for root in [root.to_owned(), root.replace('\\', "\\\\")] {
                assert!(
                    !haystack.contains(&root),
                    "an absolute sandbox path leaked: {haystack}"
                );
            }
            assert!(!haystack.contains("://"), "a URL leaked: {haystack}");
        }
        // No path of any kind: nothing the feed emits contains a '/'.
        assert!(!text.contains('/'), "a path-like value leaked: {text}");
        // The halt reason survives only redacted.
        assert!(text.contains("fleet down: rotating"), "{text}");
    }
}

// Unix only: the budget is measured there.
/// Falsifier: p95 stays under budget on 32 fixture projects.
///
/// Card `20261206-b-a039fb`: on a heavily loaded host, a single 20-run batch
/// occasionally hit transient scheduling spikes past 1.5 s even while reruns
/// finished in 0.87–1.2 s. Run up to `BATCHES` batches (stopping on the first
/// passing batch) and scale the budget from an interleaved `multiverse
/// --version` calibration clamped to `[BASE_BUDGET, MAX_BUDGET]`, so load
/// spikes do not flake while genuine slowdowns in `status --json` still fail.
#[cfg(unix)]
#[test]
fn status_p95_stays_under_budget_on_many_projects() {
    const PROJECTS: usize = 30;
    const RUNS: usize = 20;
    const BATCHES: usize = 3;
    const BASE_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);
    const MAX_BUDGET: std::time::Duration = std::time::Duration::from_millis(3500);
    const CALIBRATION_RATIO: u32 = 60;

    let fleet = fleet(PROJECTS);
    assert_eq!(fleet.projects.len(), PROJECTS + 2);

    // One unmeasured warm-up keeps cold binary/page-cache startup out of the
    // first batch's tail.
    let (_, warmup_doc) = fleet.status(false);
    assert_eq!(
        warmup_doc["projects"].as_array().unwrap().len(),
        PROJECTS + 2
    );

    let mut batch_summaries = Vec::new();
    for batch in 1..=BATCHES {
        let mut status_times = Vec::with_capacity(RUNS);
        let mut cal_times = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            let cal_started = std::time::Instant::now();
            let cal_output = fleet
                .command()
                .arg("--version")
                .output()
                .expect("run multiverse --version calibration");
            assert_code(&cal_output, 0);
            cal_times.push(cal_started.elapsed());

            let started = std::time::Instant::now();
            let (_, doc) = fleet.status(false);
            status_times.push(started.elapsed());
            assert_eq!(doc["projects"].as_array().unwrap().len(), PROJECTS + 2);
        }
        status_times.sort();
        cal_times.sort();
        let p95 = status_times[(RUNS * 95).div_ceil(100) - 1];
        let cal_median = cal_times[RUNS / 2];
        let budget = cal_median
            .saturating_mul(CALIBRATION_RATIO)
            .clamp(BASE_BUDGET, MAX_BUDGET);
        eprintln!(
            "status --json over {} projects (batch {batch}/{BATCHES}): p95 {p95:?}, \
             calibration median {cal_median:?}, budget {budget:?}, all {status_times:?}",
            PROJECTS + 2
        );
        if p95 < budget {
            return;
        }
        batch_summaries.push(format!(
            "batch {batch}: p95={p95:?} budget={budget:?} cal_median={cal_median:?} all={status_times:?}"
        ));
    }
    panic!(
        "status --json over {} projects exceeded budget in all {BATCHES} batches:\n{}",
        PROJECTS + 2,
        batch_summaries.join("\n")
    );
}

/// Slice 2: for each Herdr-`blocked` agent, do exactly one pane read,
/// classify via the shared vendor-aware classifiers, emit `blocked[]`
/// entries (with `task: null` for a blocked Nexus), never read non-blocked
/// panes, write nothing on disk, and never leak dialog text or canaries.
#[test]
fn blocked_agents_read_each_blocked_pane_once_and_classify_without_leaking_text() {
    let fleet = fleet(0);
    let now = OffsetDateTime::now_utc();
    let alpha = &fleet.projects[0].1;
    let beta = &fleet.projects[1].1;

    let alpha_nexus = mv_engine::fleet_start::nexus_agent_name("alpha", "cla", "al").unwrap();
    let beta_nexus = mv_engine::fleet_start::nexus_agent_name("beta", "cla", "be").unwrap();
    let alpha_builder =
        mv_engine::runner::naming::agent_name("alpha", "buil", None, "cxb", "al").unwrap();
    let alpha_scout =
        mv_engine::runner::naming::agent_name("alpha", "scou", None, "grc", "al").unwrap();
    let beta_scout =
        mv_engine::runner::naming::agent_name("beta", "scou", None, "cxb", "be").unwrap();

    // Append an active grok scout task to alpha's routing log and a codex
    // scout task to beta's routing log.
    let mut alpha_log = fs::read_to_string(alpha.join(".multiverse/routing.log")).unwrap();
    alpha_log.push_str(&format!(
        "{dispatched}\tevent=dispatch\ttask=20261204-scout-def456\tproject=alpha\trole=scout\taccount=grok-c\tpool=grok:c\tagent={alpha_scout}\toutcome=chain-primary\n\
         {started}\tevent=started\ttask=20261204-scout-def456\tpane=w1:p4\n",
        dispatched = stamp(now - Duration::minutes(12)),
        started = stamp(now - Duration::minutes(11)),
    ));
    fs::write(alpha.join(".multiverse/routing.log"), alpha_log).unwrap();
    fs::write(
        beta.join(".multiverse/routing.log"),
        format!(
            "{dispatched}\tevent=dispatch\ttask=20261204-scout-789012\tproject=beta\trole=scout\taccount=codex-b\tpool=codex:b\tagent={beta_scout}\toutcome=chain-primary\n\
             {started}\tevent=started\ttask=20261204-scout-789012\tpane=w1:p5\n",
            dispatched = stamp(now - Duration::minutes(15)),
            started = stamp(now - Duration::minutes(14)),
        ),
    )
    .unwrap();

    // Seed pane-watch.json for the blocked Nexus and the blocked codex
    // builder (newer than its task start) so `since` reflects pane-watch.
    fs::write(
        fleet.state.join("pane-watch.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "w1:p1": {
                "content_hash": "1111",
                "last_changed_at": stamp(now - Duration::minutes(4)),
            },
            "w1:p2": {
                "content_hash": "2222",
                "last_changed_at": stamp(now - Duration::minutes(6)),
            }
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        &fleet.agents_file,
        serde_json::json!({"result": {"agents": [
            {"pane_id": "w1:p1", "name": alpha_nexus, "agent_status": "blocked"},
            {"pane_id": "w1:p2", "name": alpha_builder, "agent_status": "blocked"},
            {"pane_id": "w1:p3", "name": "operator-scratch-shell", "agent_status": "idle"},
            {"pane_id": "w1:p4", "name": alpha_scout, "agent_status": "blocked"},
            {"pane_id": "w1:p5", "name": beta_scout, "agent_status": "blocked"},
            {"pane_id": "w1:p6", "name": beta_nexus, "agent_status": "working"},
        ]}})
        .to_string(),
    )
    .unwrap();

    // Feed real dialog captures plus unique canary dialog strings on each
    // blocked pane; non-blocked panes carry distinctive canaries too.
    let codex_sandbox = format!(
        "CANARY-DIALOG-SANDBOX-HEADER\n{}",
        include_str!("../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt")
    );
    let grok_trust = format!(
        "CANARY-DIALOG-TRUST-HEADER\n{}",
        include_str!("../../../tests/fixtures/sandbox-dialog/grok-trust-directory.txt")
    );
    let codex_update = format!(
        "CANARY-DIALOG-UPDATE-HEADER\n{}",
        include_str!("../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt")
    );
    let nexus_picker = "CANARY-DIALOG-NEXUS-QUESTION\n\
         Which option should we pick?\n\
         1. Keep existing plan\n\
         2. Pause until tomorrow\n\
         Enter to select · ↑/↓ choose · Esc to cancel\n";
    fleet.set_pane_text("w1:p1", nexus_picker);
    fleet.set_pane_text("w1:p2", &codex_sandbox);
    fleet.set_pane_text("w1:p4", &grok_trust);
    fleet.set_pane_text("w1:p5", &codex_update);
    fleet.set_pane_text("w1:p3", "CANARY-UNREAD-IDLE-PANE");
    fleet.set_pane_text("w1:p6", "CANARY-UNREAD-WORKING-PANE");

    let watched = ["state", "config", "home", CANARY_DIR];
    let before: Vec<Tree> = watched.iter().map(|d| tree(&fleet.root.join(d))).collect();

    let (output, doc) = fleet.status(false);

    // Canary check first: dialog text and canary strings never appear in
    // stdout or stderr, regardless of classification.
    let text = stdout(&output);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    for haystack in [&text, &stderr] {
        for forbidden in [
            "CANARY-DIALOG-SANDBOX-HEADER",
            "CANARY-DIALOG-TRUST-HEADER",
            "CANARY-DIALOG-UPDATE-HEADER",
            "CANARY-DIALOG-NEXUS-QUESTION",
            "CANARY-UNREAD-IDLE-PANE",
            "CANARY-UNREAD-WORKING-PANE",
            "CANARY-PANE-TEXT",
            "Would you like to run the following command",
            "Yes, proceed",
            "loopback ports",
            "Do you trust the contents of this directory",
            "Grok Build",
            "Update available!",
            "brew upgrade",
            "Which option should we pick",
            "Enter to select",
        ] {
            assert!(
                !haystack.contains(forbidden),
                "dialog text leaked ({forbidden:?}): {haystack}"
            );
        }
    }
    assert!(!text.contains('/'), "a path-like value leaked: {text}");

    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");

    let entry_template: Value = serde_json::from_str(BLOCKED_ENTRY_SHAPE).unwrap();
    let blocked = doc["blocked"].as_array().expect("blocked is an array");
    assert_eq!(blocked.len(), 4, "doc={doc}");
    for (index, entry) in blocked.iter().enumerate() {
        check_shape(&entry_template, entry, &format!("$.blocked[{index}]"));
    }

    let find = |project_name: &str, task_id: Option<&str>| -> &Value {
        blocked
            .iter()
            .find(|e| e["project"].as_str() == Some(project_name) && e["task"].as_str() == task_id)
            .unwrap_or_else(|| panic!("missing blocked entry ({project_name}, {task_id:?}): {doc}"))
    };

    // 1. Blocked codex builder -> permission / codex_sandbox_permission_request
    let b = find("alpha", Some("20261204-builder-abc123"));
    assert_eq!(b["role"], "builder");
    assert_eq!(b["seat"], "codex-b");
    assert_eq!(b["dialog_kind"], "permission");
    assert_eq!(b["rule"], "codex_sandbox_permission_request");
    assert!(is_utc_z(&b["since"]), "{}", b["since"]);
    assert!(
        b["age_s"]
            .as_u64()
            .is_some_and(|s| (300..=420).contains(&s)),
        "{b}"
    );

    // 2. Blocked grok scout -> trust / trust_dialog
    let s = find("alpha", Some("20261204-scout-def456"));
    assert_eq!(s["role"], "scout");
    assert_eq!(s["seat"], "grok-c");
    assert_eq!(s["dialog_kind"], "trust");
    assert_eq!(s["rule"], "trust_dialog");
    assert!(is_utc_z(&s["since"]), "{}", s["since"]);
    assert!(s["age_s"].as_u64().is_some_and(|s| s >= 600), "{s}");

    // 3. Blocked codex scout -> update / codex_cli_update_prompt
    let u = find("beta", Some("20261204-scout-789012"));
    assert_eq!(u["role"], "scout");
    assert_eq!(u["seat"], "codex-b");
    assert_eq!(u["dialog_kind"], "update");
    assert_eq!(u["rule"], "codex_cli_update_prompt");
    assert!(is_utc_z(&u["since"]), "{}", u["since"]);
    assert!(u["age_s"].as_u64().is_some_and(|s| s >= 780), "{u}");

    // 4. Blocked Nexus -> task: null, role: "nexus", dialog_kind: "other", rule: null
    let n = find("alpha", None);
    assert_eq!(n["role"], "nexus");
    assert_eq!(n["seat"], "claude-a");
    assert_eq!(n["dialog_kind"], "other");
    assert_eq!(n["rule"], Value::Null);
    assert!(is_utc_z(&n["since"]), "{}", n["since"]);
    assert!(
        n["age_s"]
            .as_u64()
            .is_some_and(|s| (180..=300).contains(&s)),
        "{n}"
    );

    // Exactly one Herdr `agent list` plus one `pane read` per Herdr-blocked pane.
    let calls = fleet.herdr_calls();
    assert_eq!(calls[0], "agent list");
    let mut pane_reads: Vec<&str> = calls[1..].iter().map(String::as_str).collect();
    pane_reads.sort_unstable();
    assert_eq!(
        pane_reads,
        [
            "pane read w1:p1 --source visible",
            "pane read w1:p2 --source visible",
            "pane read w1:p4 --source visible",
            "pane read w1:p5 --source visible",
        ],
        "expected exactly one pane read per blocked agent, got {calls:?}"
    );

    // Pure read: no tree, byte, or mtime changes anywhere.
    let after: Vec<Tree> = watched.iter().map(|d| tree(&fleet.root.join(d))).collect();
    for ((dir, before), after) in watched.iter().zip(&before).zip(&after) {
        assert_eq!(before, after, "{dir}: mutated by status with blocked panes");
    }
}

#[test]
fn blocked_agent_with_failed_pane_read_still_emits_other_entry() {
    let fleet = fleet(0);
    let alpha_builder =
        mv_engine::runner::naming::agent_name("alpha", "buil", None, "cxb", "al").unwrap();
    fs::write(
        &fleet.agents_file,
        serde_json::json!({"result": {"agents": [
            {"pane_id": "w1:p2", "name": alpha_builder, "agent_status": "blocked"},
        ]}})
        .to_string(),
    )
    .unwrap();
    fleet.set_pane_read_fail("w1:p2");

    let (_, doc) = fleet.status(false);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    let blocked = doc["blocked"].as_array().unwrap();
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0]["project"], "alpha");
    assert_eq!(blocked[0]["task"], "20261204-builder-abc123");
    assert_eq!(blocked[0]["dialog_kind"], "other");
    assert_eq!(blocked[0]["rule"], Value::Null);
    assert_eq!(
        fleet.herdr_calls(),
        ["agent list", "pane read w1:p2 --source visible"]
    );
}

// Unix only: file mode and inode.
/// Both output surfaces share one observation and one serialization, so no
/// timestamp normalization or key reordering can hide a wire-format drift.
#[cfg(unix)]
#[test]
fn status_write_matches_json_bytes_and_replaces_the_file_atomically() {
    let fleet = fleet(0);
    let snapshot = fleet.state.join("status/status.json");
    for trigger in ["command", "event", "tick", "timer"] {
        let output = fleet
            .command()
            .args(["status", "--json", "--write", "--trigger", trigger])
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert_eq!(fs::read(&snapshot).unwrap(), output.stdout);
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doc["producer"]["trigger"], trigger);
        assert_eq!(doc["producer"]["interval_s"], Value::Null);
        assert_eq!(
            fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let old = fs::read(&snapshot).unwrap();
    let mut old_reader = fs::File::open(&snapshot).unwrap();
    let old_inode = old_reader.metadata().unwrap().ino();
    let output = fleet
        .command()
        .args(["status", "--write"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(output.stdout.is_empty());
    assert_ne!(fs::metadata(&snapshot).unwrap().ino(), old_inode);
    let mut still_old = Vec::new();
    old_reader.read_to_end(&mut still_old).unwrap();
    assert_eq!(
        still_old, old,
        "open readers retain the complete prior snapshot"
    );
    let mut entries: Vec<_> = fs::read_dir(snapshot.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, ["status.generation", "status.json", "status.lock"]);

    // A read-only consumer must not refresh an existing snapshot.
    let before = tree(&fleet.state);
    fleet.status(false);
    assert_eq!(tree(&fleet.state), before);
}

/// A periodic writer's hidden `--interval-seconds N` is recorded as
/// `producer.interval_s`; it is accepted only beside `--write`.
#[test]
fn status_write_records_a_periodic_writers_interval() {
    let fleet = fleet(0);
    let snapshot = fleet.state.join("status/status.json");
    let output = fleet
        .command()
        .args([
            "status",
            "--json",
            "--write",
            "--trigger",
            "timer",
            "--interval-seconds",
            "45",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert_eq!(fs::read(&snapshot).unwrap(), output.stdout);
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["producer"]["trigger"], "timer");
    assert_eq!(doc["producer"]["interval_s"], 45);

    for argv in [
        vec!["status", "--json", "--interval-seconds", "45"],
        vec!["status", "--write", "--interval-seconds", "0"],
    ] {
        let output = fleet.command().args(&argv).output().unwrap();
        assert_code(&output, 2);
    }
}

#[test]
fn status_write_refuses_a_status_directory_symlink_outside_state() {
    let fleet = fleet(0);
    let outside = fleet.root.join("escaped-snapshot");
    fs::create_dir(&outside).unwrap();
    mv_core::test_support::link_dir(&outside, &fleet.state.join("status"));
    let before = tree(&outside);
    let output = fleet
        .command()
        .args(["status", "--write"])
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert_eq!(tree(&outside), before);
}

// Unix only: a sweep asks the tools of the host, here shell scripts.
#[cfg(unix)]
#[test]
fn sweep_tick_refreshes_snapshot_even_halted_but_previews_and_reads_do_not() {
    let fleet = fleet(0); // halted, so no vendor probe or heartbeat can run
    let tools = fleet.root.join("tools");
    fs::create_dir(&tools).unwrap();
    for name in ["docker", "df", "pmset", "ioreg", "lsof"] {
        write_executable(&tools.join(name), "#!/bin/sh\nexit 1\n");
    }
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    let snapshot = fleet.state.join("status/status.json");
    for flags in [vec![], vec!["--tick", "--dry-run"]] {
        let output = fleet
            .command()
            .env("PATH", &path)
            .arg("sweep")
            .args(flags)
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert!(!snapshot.exists());
    }
    let output = fleet
        .command()
        .env("PATH", &path)
        .env("MULTIVERSE_READ_ONLY", "1")
        .args(["sweep", "--tick"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(!snapshot.exists());
    let output = fleet
        .command()
        .env("PATH", &path)
        .args(["sweep", "--tick"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let doc: Value = serde_json::from_slice(&fs::read(&snapshot).unwrap()).unwrap();
    assert_eq!(doc["producer"]["trigger"], "tick");
    assert_eq!(doc["fleet"]["halt"]["halted"], true);
}

#[cfg(unix)]
fn provider_sandbox_with_fakes(
    min_interval_s: u32,
) -> (
    support::Sandbox,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    String,
) {
    let sandbox = support::Sandbox::new();
    let tools = sandbox.root.join("fake-bin");
    fs::create_dir_all(&tools).unwrap();
    for name in ["docker", "df", "pmset", "ioreg", "lsof"] {
        write_executable(&tools.join(name), "#!/bin/sh\nexit 1\n");
    }

    let cmd_calls = sandbox.root.join("cmd-provider.calls");
    let cmd_body = sandbox.root.join("cmd-provider.json");
    let cmd_fail = sandbox.root.join("cmd-provider.fail");
    let reset = stamp(OffsetDateTime::now_utc() + Duration::hours(3));
    fs::write(
        &cmd_body,
        format!(
            r#"{{"accounts":[{{"five_hour":{{"used":0.38,"resets_at":"{reset}","window_minutes":300}}}}]}}"#
        ),
    )
    .unwrap();
    let cmd_provider = sandbox.root.join("fake-cmd-provider");
    write_executable(
        &cmd_provider,
        &format!(
            "#!/bin/sh\necho call >> '{}'\nif [ -f '{}' ]; then exit 1; fi\ncat '{}'\n",
            cmd_calls.display(),
            cmd_fail.display(),
            cmd_body.display(),
        ),
    );

    let curl_calls = sandbox.root.join("curl.calls");
    let fake_curl = tools.join("curl");
    write_executable(
        &fake_curl,
        &format!(
            "#!/bin/sh\ncat >/dev/null\necho call >> '{}'\nprintf '%s\\n200' '{{\"left\":73,\"resets_at\":\"{reset}\",\"window\":300}}'\n",
            curl_calls.display(),
        ),
    );

    let grok_calls = sandbox.root.join("grok.calls");
    let fake_grok = sandbox.root.join("fake-grok");
    write_executable(
        &fake_grok,
        &format!(
            "#!/bin/sh\necho call >> '{}'\nprintf '%s\\n' '{{\"left_pct\":88}}'\n",
            grok_calls.display(),
        ),
    );

    let auth_file = sandbox.root.join("provider.token");
    fs::write(&auth_file, format!("{CANARY_TOKEN}\n")).unwrap();
    fs::set_permissions(&auth_file, fs::Permissions::from_mode(0o600)).unwrap();

    let codex_sessions = sandbox.root.join("codex-home/sessions/2026/12/06");
    fs::create_dir_all(&codex_sessions).unwrap();
    fs::write(
        codex_sessions.join("rollout-1.jsonl"),
        r#"{"type":"token_count","payload":{"rate_limits":{"primary":{"used_percent":40}}}}"#,
    )
    .unwrap();

    let config = format!(
        r#"max_concurrent = 4
dispatch_min_quota_percent = 5

[accounts.cmd-seat]
kind = "codex"
vendor = "codex"
short = "cm"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:cmd"

[accounts.cmd-seat.usage]
kind = "command"
argv = ['{cmd_provider}']
min_interval_s = {min_interval_s}

[accounts.cmd-seat.usage.map]
rows = "/accounts"
pct_used = "/five_hour/used"
scale = "unit"
aggregate = "max"
resets_at = "/five_hour/resets_at"
window = "/five_hour/window_minutes"

[accounts.http-seat]
kind = "claude"
vendor = "claude"
short = "ht"
command = "claude-wrap"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{claude_home}'
pool = "claude:http"

[accounts.http-seat.usage]
kind = "http-json"
url = "https://{CANARY_HOST}/quota"
auth_file = '{auth_file}'
min_interval_s = {min_interval_s}

[accounts.http-seat.usage.map]
pct_left = "/left"
scale = "percent"
resets_at = "/resets_at"
window = "/window"

[accounts.grok-seat]
kind = "grok"
vendor = "grok"
short = "gk"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "grok:builtin"

[accounts.codex-builtin]
kind = "codex"
vendor = "codex"
short = "cb"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:builtin"

[projects.sandbox]
path = '{project}'

[projects.sandbox.chains]
scout = ["cmd-seat", "http-seat"]
builder = ["cmd-seat", "http-seat"]

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
codex = "gpt-test"
claude = "claude-test"

[roles.builder]
write_scope = "declared"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.builder.models]
codex = "gpt-test"
claude = "claude-test"
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        claude_home = sandbox.root.join("claude-home").display(),
        cmd_provider = cmd_provider.display(),
        auth_file = auth_file.display(),
        project = sandbox.project.display(),
    );
    fs::create_dir_all(sandbox.root.join("claude-home")).unwrap();
    fs::write(sandbox.root.join("config/config.toml"), config).unwrap();
    mv_config::load::load_config(&sandbox.root.join("config/config.toml"))
        .expect("slice 5c fixture must be valid config");

    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    (
        sandbox, cmd_calls, cmd_body, cmd_fail, curl_calls, grok_calls, fake_grok, path,
    )
}

#[cfg(unix)]
fn call_count(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[cfg(unix)]
fn backdate_provider_attempts(state_dir: &Path, seconds_ago: i64) {
    let past = stamp(OffsetDateTime::now_utc() - Duration::seconds(seconds_ago));
    mv_state::gauge::with_locked(state_dir, |map| {
        for entry in map.values_mut() {
            entry
                .extra
                .insert("provider_attempted_at".into(), Value::from(past.clone()));
        }
    })
    .unwrap();
}

// Unix only: a provider, `curl` and `grok` are shell scripts here.
/// Slice 5c falsifier: read paths (`accounts`, `accounts usage`,
/// `accounts usage --json`, `board`, `board --read-only`, `status --json`,
/// `workers`, `dispatch --dry-run`) must NEVER spawn a configured provider,
/// `curl`, or `grok`, and must NEVER create or modify `gauge-state.json`.
#[cfg(unix)]
#[test]
fn slice_5c_read_paths_never_spawn_providers_curl_or_grok_and_never_write_gauge_state() {
    let (sandbox, cmd_calls, _cmd_body, _cmd_fail, curl_calls, grok_calls, fake_grok, path) =
        provider_sandbox_with_fakes(0);
    let state_dir = sandbox.root.join("runtime");
    let gauge_path = mv_state::gauge::store_path(&state_dir);
    let gauge_lock = gauge_path.with_extension("lock");
    assert!(!gauge_path.exists());

    let run_read = |argv: &[&str]| {
        let output = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("PATH", &path)
            .env(mv_engine::usage::GROK_BIN_ENV, &fake_grok)
            .args(argv)
            .output()
            .unwrap();
        assert_code(&output, 0);
        output
    };

    let project = sandbox.project.to_str().unwrap().to_owned();
    let read_commands: Vec<Vec<&str>> = vec![
        vec!["accounts"],
        vec!["accounts", "usage"],
        vec!["accounts", "usage", "--json"],
        vec!["board"],
        vec!["board", "--read-only"],
        vec!["status", "--json"],
        vec!["workers"],
        vec!["workers", "--json"],
        vec![
            "dispatch",
            &project,
            "verify read-only",
            "--role",
            "scout",
            "--dry-run",
        ],
    ];

    for argv in &read_commands {
        run_read(argv);
        assert_eq!(
            call_count(&cmd_calls),
            0,
            "{argv:?} must never spawn configured command provider"
        );
        assert_eq!(
            call_count(&curl_calls),
            0,
            "{argv:?} must never spawn curl for http-json provider"
        );
        assert_eq!(call_count(&grok_calls), 0, "{argv:?} must never spawn grok");
        assert!(
            !gauge_path.exists(),
            "{argv:?} must never create gauge-state.json"
        );
        assert!(
            !gauge_lock.exists(),
            "{argv:?} must never create gauge-state.lock"
        );
    }

    // With pre-existing gauge-state.json, read paths must leave its bytes untouched.
    let now = OffsetDateTime::now_utc();
    mv_state::gauge::with_locked(&state_dir, |map| {
        map.insert(
            "codex:cmd".into(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("codex".into()),
                percent_left: Some(62.0),
                observed_at: Some(stamp(now)),
                resets_at: Some(stamp(now + Duration::hours(2))),
                window_minutes: Some(300),
                ..Default::default()
            },
        );
    })
    .unwrap();
    let before = fs::read(&gauge_path).unwrap();
    for argv in &read_commands {
        run_read(argv);
        assert_eq!(
            fs::read(&gauge_path).unwrap(),
            before,
            "{argv:?} modified gauge-state.json"
        );
        assert_eq!(
            call_count(&cmd_calls),
            0,
            "{argv:?} spawned command provider"
        );
        assert_eq!(call_count(&curl_calls), 0, "{argv:?} spawned curl");
        assert_eq!(call_count(&grok_calls), 0, "{argv:?} spawned grok");
    }
}

// Unix only: a provider, `curl` and `grok` are shell scripts here.
/// `MULTIVERSE_READ_ONLY=1 status --write` (with or without `--json`) is
/// refused before any configured provider, `curl`, or `grok` runs and before
/// `gauge-state.json` or `status/status.json` is written; `status --json`
/// alone stays allowed under the same marker.
#[cfg(unix)]
#[test]
fn read_only_status_write_is_refused_before_any_provider_or_write() {
    let (sandbox, cmd_calls, _cmd_body, _cmd_fail, curl_calls, grok_calls, fake_grok, path) =
        provider_sandbox_with_fakes(0);
    let state_dir = sandbox.root.join("runtime");
    let gauge_path = mv_state::gauge::store_path(&state_dir);
    let snapshot = state_dir.join("status/status.json");
    let run = |argv: &[&str]| {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("PATH", &path)
            .env(mv_engine::usage::GROK_BIN_ENV, &fake_grok)
            .env("MULTIVERSE_READ_ONLY", "1")
            .args(argv)
            .output()
            .unwrap()
    };

    for argv in [
        vec!["status", "--write"],
        vec!["status", "--json", "--write"],
        vec![
            "status",
            "--write",
            "--trigger",
            "timer",
            "--interval-seconds",
            "60",
        ],
    ] {
        let output = run(&argv);
        assert_code(&output, 1);
        assert!(output.stdout.is_empty(), "{argv:?}: {}", stdout(&output));
        assert!(
            stderr(&output).contains("refused under MULTIVERSE_READ_ONLY=1"),
            "{argv:?}: {}",
            stderr(&output)
        );
        assert_eq!(
            call_count(&cmd_calls),
            0,
            "{argv:?} spawned command provider"
        );
        assert_eq!(call_count(&curl_calls), 0, "{argv:?} spawned curl");
        assert_eq!(call_count(&grok_calls), 0, "{argv:?} spawned grok");
        assert!(!gauge_path.exists(), "{argv:?} wrote gauge-state.json");
        assert!(!snapshot.exists(), "{argv:?} wrote status.json");
    }

    let output = run(&["status", "--json"]);
    assert_code(&output, 0);
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["kind"], "multiverse.status");
    assert_eq!(call_count(&cmd_calls), 0);
    assert_eq!(call_count(&curl_calls), 0);
    assert!(!gauge_path.exists());
    assert!(!snapshot.exists());
}

// Unix only: a provider, `curl` and `grok` are shell scripts here.
/// Slice 5c write-path refresh & reader convergence:
/// - `status --write`, `sweep --tick`, and real `dispatch` seat selection each
///   refresh configured providers at most once per `min_interval_s`.
/// - Provider failure keeps old `percent_left` and old `observed_at` while
///   recording `last_error` without leaking credentials.
/// - `accounts`, `accounts usage --json`, `board`, `status --json`, and
///   `dispatch` all agree on the exact same normalized percent for each seat.
#[cfg(unix)]
#[test]
fn slice_5c_write_paths_refresh_once_per_min_interval_keep_old_on_failure_and_converge_readers() {
    let (sandbox, cmd_calls, cmd_body, cmd_fail, curl_calls, grok_calls, fake_grok, path) =
        provider_sandbox_with_fakes(300);
    let state_dir = sandbox.root.join("runtime");

    let run = |argv: &[&str]| {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("PATH", &path)
            .env(mv_engine::usage::GROK_BIN_ENV, &fake_grok)
            .args(argv)
            .output()
            .unwrap()
    };

    // 1. `status --json --write` refreshes both configured providers once.
    let write_out = run(&["status", "--json", "--write"]);
    assert_code(&write_out, 0);
    let status_text = stdout(&write_out);
    assert!(!status_text.contains(CANARY_TOKEN));
    assert_eq!(
        call_count(&cmd_calls),
        1,
        "status --write runs command provider once"
    );
    assert_eq!(
        call_count(&curl_calls),
        1,
        "status --write runs http-json curl once"
    );
    assert_eq!(
        call_count(&grok_calls),
        0,
        "status --write must not spawn grok"
    );

    let doc: Value = serde_json::from_str(&status_text).unwrap();
    let seat_doc = |name: &str| {
        doc["seats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()
            .clone()
    };
    let cmd_status = seat_doc("cmd-seat");
    assert_eq!(cmd_status["usage"]["source"], "provider:command");
    assert_eq!(cmd_status["usage"]["pct_left"], 62);
    assert_eq!(cmd_status["usage"]["window"], "5h");
    assert_eq!(cmd_status["usage"]["last_error"], Value::Null);
    assert_eq!(cmd_status["usage"]["stale"], false);
    let first_observed = cmd_status["usage"]["observed_at"]
        .as_str()
        .unwrap()
        .to_owned();

    let http_status = seat_doc("http-seat");
    assert_eq!(http_status["usage"]["source"], "provider:http-json");
    assert_eq!(http_status["usage"]["pct_left"], 73);
    assert_eq!(http_status["usage"]["last_error"], Value::Null);
    assert_eq!(http_status["usage"]["stale"], false);

    // Repeat `status --write` within `min_interval_s`: throttled (no new provider calls).
    assert_code(&run(&["status", "--write"]), 0);
    assert_eq!(
        call_count(&cmd_calls),
        1,
        "repeat status --write must throttle"
    );
    assert_eq!(
        call_count(&curl_calls),
        1,
        "repeat status --write must throttle curl"
    );

    // Converged readers: `accounts`, `accounts usage --json`, `board`, `status --json`
    // all show the exact same normalized percent (62% for cmd-seat, 73% for http-seat)
    // and never trigger another refresh.
    let accounts_out = run(&["accounts"]);
    assert_code(&accounts_out, 0);
    let accounts_text = stdout(&accounts_out);
    assert!(accounts_text.contains("62% left"), "{accounts_text}");
    assert!(accounts_text.contains("73% left"), "{accounts_text}");

    let usage_json_out = run(&["accounts", "usage", "--json"]);
    assert_code(&usage_json_out, 0);
    let rows: Value = serde_json::from_str(&stdout(&usage_json_out)).unwrap();
    let row_pct = |name: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["account"] == name)
            .unwrap()["gauge"]["percent_left"]
            .clone()
    };
    assert_eq!(row_pct("cmd-seat"), 62);
    assert_eq!(row_pct("http-seat"), 73);
    assert_eq!(row_pct("codex-builtin"), 60);

    let board_out = run(&["board"]);
    assert_code(&board_out, 0);
    let board_text = stdout(&board_out);
    assert!(board_text.contains("primary: 62% left"), "{board_text}");
    assert!(board_text.contains("primary: 73% left"), "{board_text}");
    assert!(board_text.contains("primary: 60% left"), "{board_text}");
    assert_eq!(
        call_count(&cmd_calls),
        1,
        "readers must not call command provider"
    );
    assert_eq!(call_count(&curl_calls), 1, "readers must not call curl");

    // 2. `sweep --tick`: after min_interval_s elapses, refreshes once; failure keeps
    //    old value and old observed_at and records `last_error: "spawn"`.
    backdate_provider_attempts(&state_dir, 600);
    fs::write(&cmd_fail, "fail").unwrap();
    // Preview (`--dry-run`) must NOT invoke providers.
    assert_code(&run(&["sweep", "--tick", "--dry-run"]), 0);
    assert_eq!(
        call_count(&cmd_calls),
        1,
        "sweep --tick --dry-run must not refresh"
    );
    assert_eq!(
        call_count(&curl_calls),
        1,
        "sweep --tick --dry-run must not refresh curl"
    );

    assert_code(&run(&["sweep", "--tick"]), 0);
    assert_eq!(
        call_count(&cmd_calls),
        2,
        "sweep --tick must run command provider once"
    );
    assert_eq!(
        call_count(&curl_calls),
        2,
        "sweep --tick must run curl once"
    );
    // Repeat `sweep --tick` within min_interval_s: throttled even after failure.
    assert_code(&run(&["sweep", "--tick"]), 0);
    assert_eq!(
        call_count(&cmd_calls),
        2,
        "repeat sweep --tick must throttle after failure"
    );
    assert_eq!(
        call_count(&curl_calls),
        2,
        "repeat sweep --tick must throttle curl"
    );

    let after_fail_out = run(&["status", "--json"]);
    assert_code(&after_fail_out, 0);
    let after_fail: Value = serde_json::from_str(&stdout(&after_fail_out)).unwrap();
    let failed_cmd = after_fail["seats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "cmd-seat")
        .unwrap();
    assert_eq!(
        failed_cmd["usage"]["pct_left"], 62,
        "failure keeps old pct_left"
    );
    assert_eq!(
        failed_cmd["usage"]["observed_at"], first_observed,
        "failure keeps old observed_at"
    );
    assert_eq!(failed_cmd["usage"]["last_error"], "spawn");

    // 3. Real `dispatch` seat selection refreshes once per min_interval_s and
    //    routes using the freshly normalized gauge (cmd-seat drops to 5% left ->
    //    hits hard ceiling / draining -> dispatch falls through to http-seat).
    let _ = fs::remove_file(&cmd_fail);
    let new_reset = stamp(OffsetDateTime::now_utc() + Duration::hours(3));
    fs::write(
        &cmd_body,
        format!(
            r#"{{"accounts":[{{"five_hour":{{"used":0.95,"resets_at":"{new_reset}","window_minutes":300}}}}]}}"#
        ),
    )
    .unwrap();
    backdate_provider_attempts(&state_dir, 600);

    let project = sandbox.project.to_str().unwrap().to_owned();
    let dispatch_out = run(&[
        "dispatch",
        &project,
        "select seat on fresh gauge",
        "--role",
        "scout",
        "--yes",
    ]);
    assert_code(&dispatch_out, 0);
    let dispatch_text = stdout(&dispatch_out);
    assert!(
        dispatch_text.contains("http-seat"),
        "dispatch should fall through to http-seat after cmd-seat refreshes to 5% left:\n{dispatch_text}"
    );
    assert_eq!(
        call_count(&cmd_calls),
        3,
        "dispatch seat selection refreshes cmd-seat once"
    );
    assert_eq!(
        call_count(&curl_calls),
        3,
        "dispatch seat selection refreshes http-seat once"
    );

    // Second dispatch immediately within min_interval_s: throttled.
    let dispatch_out_2 = run(&[
        "dispatch",
        &project,
        "second dispatch throttled",
        "--role",
        "scout",
        "--yes",
    ]);
    assert_code(&dispatch_out_2, 0);
    assert_eq!(
        call_count(&cmd_calls),
        3,
        "repeat dispatch within min_interval_s must throttle"
    );
    assert_eq!(
        call_count(&curl_calls),
        3,
        "repeat dispatch within min_interval_s must throttle curl"
    );

    // Both `accounts` and `board` now agree on the newly refreshed 5% left (DRAINING) for cmd-seat.
    let accounts_after = stdout(&run(&["accounts"]));
    let board_after = stdout(&run(&["board"]));
    assert!(accounts_after.contains("5% left"), "{accounts_after}");
    assert!(accounts_after.contains("DRAINING"), "{accounts_after}");
    assert!(board_after.contains("primary: 5% left"), "{board_after}");
    assert!(board_after.contains("DRAINING"), "{board_after}");
    assert!(
        !fs::read_to_string(mv_state::gauge::store_path(&state_dir))
            .unwrap()
            .contains(CANARY_TOKEN),
        "gauge-state.json must never contain bearer token"
    );
}
