//! Data-driven subprocess fixture for mv-herdr's integration tests. A copied
//! fake reads only its own adjacent `.runner.json`, before normal CLI routing.
//! A file with `rules` is one of `rules.rs`, for the tests of mv-cli.
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, ExitCode};
use std::time::Duration;

#[path = "rules.rs"]
mod rules;

pub(super) fn reply(args: &[String]) -> Option<ExitCode> {
    match args.first().map(String::as_str) {
        Some("--runner-echo") => {
            println!("{}", args.get(1).expect("echo text"));
            return Some(ExitCode::SUCCESS);
        }
        Some("--runner-sleep") => {
            std::thread::sleep(Duration::from_secs(60));
            return Some(ExitCode::SUCCESS);
        }
        Some("--runner-grandchild") => {
            // The test owns the listening socket. Holding this connection
            // proves that a real grandchild ran and lets it observe our death.
            let mut stream = TcpStream::connect(&args[1]).unwrap();
            stream.write_all(b"R").unwrap();
            std::thread::sleep(Duration::from_secs(60));
            drop(stream);
            return Some(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let executable = env::current_exe().unwrap();
    let path = executable.with_extension("runner.json");
    if !path.exists() {
        return None;
    }
    let mut response: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    if response.get("rules").is_some() {
        let rules = serde_json::from_value(response).expect("rules of the stand-in");
        return rules::answer(&rules, args);
    }
    if let Some(trace) = response.get("trace").and_then(Value::as_str) {
        fs::write(trace, serde_json::to_vec(args).unwrap()).unwrap();
    }
    if let Some(counter) = response.get("count").and_then(Value::as_str) {
        let count = fs::read_to_string(counter)
            .ok()
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(0)
            + 1;
        fs::write(counter, count.to_string()).unwrap();
        response = response[if count == 1 { "first" } else { "later" }].clone();
    }
    match response.get("mode").and_then(Value::as_str) {
        Some("stdin") => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            std::io::stdout().write_all(&input).unwrap();
        }
        Some("args") => println!("{}", json!({"result":{"args":args}})),
        Some("env") => {
            let mut values = serde_json::Map::new();
            for (label, name) in [
                ("socket", "HERDR_SOCKET_PATH"),
                ("pane", "HERDR_PANE_ID"),
                ("tab", "HERDR_TAB_ID"),
                ("workspace", "HERDR_WORKSPACE_ID"),
                ("env", "HERDR_ENV"),
                ("bin", "HERDR_BIN_PATH"),
                ("plugin", "HERDR_PLUGIN_STATE_DIR"),
            ] {
                values.insert(
                    label.into(),
                    Value::String(env::var(name).unwrap_or_default()),
                );
            }
            println!("{}", json!({"result":values}));
        }
        Some("probe") => {
            // Changes are confined to this disposable subprocess.
            env::set_current_dir(response["cwd"].as_str().unwrap()).unwrap();
            env::set_var("PATH", response["path"].as_str().unwrap());
            if response["allow_herdr"].as_bool() == Some(true) {
                env::set_var("MV_TEST_FORBID_REAL_HERDR", "0");
            }
            let argv = serde_json::from_value(response["argv"].clone()).unwrap();
            let command = mv_herdr::argv::HerdrCommand::new(argv);
            let observed = match mv_herdr::run::run(&command, Some(Duration::from_secs(5))) {
                Ok(result) => json!({"stdout":result.stdout, "code":result.returncode}),
                Err(mv_herdr::error::HerdrError::MissingBinary { source, .. }) => {
                    json!({"kind":format!("{:?}", source.kind()), "error":source.to_string()})
                }
                Err(error) => json!({"error":error.to_string()}),
            };
            println!("{}", json!({"result":observed}));
        }
        Some("tree") => {
            let mut child = Command::new(&executable)
                .arg("--runner-grandchild")
                .arg(response["address"].as_str().unwrap())
                .spawn()
                .unwrap();
            let _ = child.wait();
        }
        Some("leftover") => {
            // Deliberately leave a live child holding the output pipe: the
            // caller's process-group/job cleanup, rather than wait(), owns it.
            #[allow(clippy::zombie_processes)]
            let _child = Command::new(&executable)
                .arg("--runner-sleep")
                .spawn()
                .unwrap();
            println!("answered");
        }
        None => {
            std::io::stdout()
                .write_all(response["stdout"].as_str().unwrap_or_default().as_bytes())
                .unwrap();
            std::io::stderr()
                .write_all(response["stderr"].as_str().unwrap_or_default().as_bytes())
                .unwrap();
            std::thread::sleep(Duration::from_millis(
                response["sleep_ms"].as_u64().unwrap_or(0),
            ));
        }
        Some(mode) => panic!("unknown runner mode {mode}"),
    }
    Some(ExitCode::from(
        u8::try_from(response["code"].as_u64().unwrap_or(0)).unwrap(),
    ))
}
