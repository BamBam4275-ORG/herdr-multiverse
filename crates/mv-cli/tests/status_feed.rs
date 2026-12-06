//! `multiverse status --json` v1 core (card `20261204-b-b04f14`, status feed
//! slice 1 of `docs/proposals/status-feed.md` §6): golden shape, `null`
//! rather than `0` when Herdr is unreachable, no writes anywhere (tree,
//! bytes, mtimes), no `grok` spawn, no secrets, and a latency budget.
//!
//! Every run uses an isolated fake Herdr (`HERDR_BIN_PATH`), a temporary
//! config/state/HOME, and an environment cleared of pane, socket and auth
//! variables — never the real fleet.

#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::fs;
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
    let calls_file = root.join("outside/herdr-calls.log");
    let herdr = root.join("outside/fake-herdr");
    write_executable(
        &herdr,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MV_TEST_HERDR_CALLS\"\n\
         if [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n\
           if [ -n \"${MV_TEST_HERDR_DOWN:-}\" ]; then echo 'herdr: socket unavailable' >&2; exit 1; fi\n\
           cat \"$MV_TEST_AGENTS_FILE\"\n  exit 0\nfi\n\
         if [ \"$1\" = pane ] && [ \"$2\" = read ]; then\n\
           printf '%s\\n' '{\"result\":{\"text\":\"CANARY-PANE-TEXT\"}}'\n  exit 0\nfi\n\
         exit 1\n",
    );
    Fleet {
        _temp: temp,
        state,
        config: config_path,
        herdr,
        agents_file,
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
    "heavy_slots": "null"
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
  }]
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

    // One Herdr question, and never a pane read.
    assert_eq!(fleet.herdr_calls(), ["agent list"]);
}

#[test]
fn unreachable_herdr_gives_null_not_zero_for_every_herdr_derived_field() {
    let fleet = fleet(0);
    let (_, doc) = fleet.status(true);
    check_shape(&serde_json::from_str(SHAPE).unwrap(), &doc, "$");
    assert_eq!(doc["producer"]["herdr_ok"], false);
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

/// §5 enforcement: no canary credential, identity, path, host, or content
/// string appears in the output, with Herdr up or down.
#[test]
fn status_emits_no_canary_secret_path_host_or_content() {
    let fleet = fleet(0);
    for herdr_down in [false, true] {
        let (output, _) = fleet.status(herdr_down);
        let text = stdout(&output);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        for haystack in [&text, &stderr] {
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

/// Falsifier: p95 > 1.5 s on N fixture projects.
#[test]
fn status_p95_stays_under_budget_on_many_projects() {
    const PROJECTS: usize = 30;
    const RUNS: usize = 20;
    let fleet = fleet(PROJECTS);
    assert_eq!(fleet.projects.len(), PROJECTS + 2);
    let mut times = Vec::new();
    for _ in 0..RUNS {
        let started = std::time::Instant::now();
        let (_, doc) = fleet.status(false);
        times.push(started.elapsed());
        assert_eq!(doc["projects"].as_array().unwrap().len(), PROJECTS + 2);
    }
    times.sort();
    let p95 = times[(RUNS * 95).div_ceil(100) - 1];
    eprintln!(
        "status --json over {} projects: p95 {p95:?}, all {times:?}",
        PROJECTS + 2
    );
    assert!(
        p95 < std::time::Duration::from_millis(1500),
        "p95 {p95:?} over budget: {times:?}"
    );
}
