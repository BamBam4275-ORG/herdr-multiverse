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

#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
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

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// A fleet of `extra_projects + 2` projects: `alpha` (live Nexus, one live
/// worker, an owed reply, a P1 card, a full cycle) and `beta` (quota
/// parked, unread mail), plus `extra_projects` quiet ones for timing.
fn fleet(extra_projects: usize) -> Fleet {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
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
unavailable_reason = "CANARY-UNAVAILABLE-REASON at {canary}/reason"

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
    let herdr = root.join("outside/fake-herdr");
    write_executable(
        &herdr,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MV_TEST_HERDR_CALLS\"\n\
         if [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n\
           if [ -n \"${MV_TEST_HERDR_DOWN:-}\" ]; then echo 'herdr: socket unavailable' >&2; exit 1; fi\n\
           cat \"$MV_TEST_AGENTS_FILE\"\n  exit 0\nfi\n\
         if [ \"$1\" = pane ] && [ \"$2\" = read ]; then\n\
           pane=\"$3\"\n\
           key=$(printf '%s' \"$pane\" | tr ':' '_')\n\
           if [ -f \"$MV_TEST_PANES_DIR/$key.fail\" ]; then echo 'pane read failed' >&2; exit 1; fi\n\
           if [ -f \"$MV_TEST_PANES_DIR/$key.txt\" ]; then cat \"$MV_TEST_PANES_DIR/$key.txt\"; exit 0; fi\n\
           printf '%s\\n' 'CANARY-PANE-TEXT'\n  exit 0\nfi\n\
         exit 1\n",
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
        command
            .current_dir(self.root.join("outside"))
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_CONFIG_HOME", self.root.join("home/.config"))
            .env("XDG_STATE_HOME", self.root.join("home/.local/state"))
            .env("HERDR_PLUGIN_CONFIG_DIR", self.root.join("config"))
            .env("HERDR_PLUGIN_STATE_DIR", &self.state)
            .env("MULTIVERSE_CONFIG", &self.config)
            .env("MULTIVERSE_STATE_DIR", &self.state)
            .env("MULTIVERSE_ALLOW_TEMP_PROJECTS", "1")
            .env("HERDR_BIN_PATH", &self.herdr)
            .env("MV_TEST_HERDR_CALLS", &self.calls_file)
            .env("MV_TEST_AGENTS_FILE", &self.agents_file)
            .env("MV_TEST_PANES_DIR", &self.panes_dir)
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
    "heavy_slots": "null",
    "grants": "object|null"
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
    "breaker": {"state": "string", "kind": "string|null", "rule": "string|null", "reset_at": "string|null", "manual": "bool"}
  }],
  "projects": [{
    "name": "string",
    "short": "string",
    "nexus": {"alive": "bool|null", "parked": "bool|null"},
    "passdown_state": "string|null",
    "lanes": {"running": "number|null", "blocked": "number|null", "awaiting": "number|null"},
    "owed_replies": "number|null",
    "unread_mail": "number|null",
    "p1_open": "number|null",
    "last_cycle_at": "string|null"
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
    assert_eq!(f["heavy_slots"], Value::Null);
    assert_eq!(
        f["grants"],
        serde_json::json!({"reserved": 0, "entries": []}),
        "no grant-state.json reads as an empty, known reservation set"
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
        for field in ["running", "blocked", "awaiting"] {
            assert_eq!(project["lanes"][field], Value::Null, "{}", project["name"]);
        }
    }
    // State-only facts stay known.
    assert_eq!(doc["fleet"]["max_concurrent"], 4);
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

type Tree = BTreeMap<PathBuf, (Option<Vec<u8>>, i64, i64, u32)>;

/// Every file and directory under `root`: bytes (files only), mtime
/// seconds and nanoseconds, and mode.
fn tree(root: &Path) -> Tree {
    fn walk(base: &Path, current: &Path, out: &mut Tree) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let bytes = meta.is_file().then(|| fs::read(&path).unwrap());
            out.insert(
                path.strip_prefix(base).unwrap().to_owned(),
                (bytes, meta.mtime(), meta.mtime_nsec(), meta.mode()),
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
        (None, meta.mtime(), meta.mtime_nsec(), meta.mode()),
    );
    walk(root, root, &mut out);
    out
}

/// Falsifier: the state dir, the config dir, HOME and every project tree
/// are identical (tree, bytes, mtimes) after `status` runs, with Herdr up
/// and with Herdr down — and `MULTIVERSE_GROK_BIN` is never spawned. The
/// positive control proves the sentinel script works: the write-path
/// `accounts usage` does spawn it.
#[test]
fn status_writes_nothing_and_never_spawns_grok() {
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
            .env(mv_engine::usage::GROK_BIN_ENV, &grok);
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

    // Positive control: the write path spawns the same script.
    let output = fleet
        .command()
        .args(["accounts", "usage"])
        .env(mv_engine::usage::GROK_BIN_ENV, &grok)
        .output()
        .unwrap();
    assert!(
        sentinel.exists(),
        "control: plain `accounts usage` should spawn the sentinel grok\n{}",
        String::from_utf8_lossy(&output.stderr)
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
            assert!(
                !haystack.contains(fleet.root.to_str().unwrap()),
                "an absolute sandbox path leaked: {haystack}"
            );
            assert!(!haystack.contains("://"), "a URL leaked: {haystack}");
        }
        // No path of any kind: nothing the feed emits contains a '/'.
        assert!(!text.contains('/'), "a path-like value leaked: {text}");
        // The halt reason survives only redacted.
        assert!(text.contains("fleet down: rotating"), "{text}");
    }
}

/// Falsifier: p95 stays under budget on 32 fixture projects.
///
/// Card `20261206-b-a039fb`: on a heavily loaded host, a single 20-run batch
/// occasionally hit transient scheduling spikes past 1.5 s even while reruns
/// finished in 0.87–1.2 s. Run up to `BATCHES` batches (stopping on the first
/// passing batch) and scale the budget from an interleaved `multiverse
/// --version` calibration clamped to `[BASE_BUDGET, MAX_BUDGET]`, so load
/// spikes do not flake while genuine slowdowns in `status --json` still fail.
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

/// Both output surfaces share one observation and one serialization, so no
/// timestamp normalization or key reordering can hide a wire-format drift.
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
    assert_eq!(fs::read_dir(snapshot.parent().unwrap()).unwrap().count(), 1);

    // A read-only consumer must not refresh an existing snapshot.
    let before = tree(&fleet.state);
    fleet.status(false);
    assert_eq!(tree(&fleet.state), before);
}

#[test]
fn status_write_refuses_a_status_directory_symlink_outside_state() {
    let fleet = fleet(0);
    let outside = fleet.root.join("escaped-snapshot");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, fleet.state.join("status")).unwrap();
    let before = tree(&outside);
    let output = fleet
        .command()
        .args(["status", "--write"])
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert_eq!(tree(&outside), before);
}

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
