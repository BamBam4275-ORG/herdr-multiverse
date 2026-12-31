//! A program that a test describes in a file, in place of a shell script.
//!
//! The tests of mv-cli need more than one Herdr: one that refuses a single
//! command, a vendor's own program that must not be called, a `git` that is
//! never found. On Windows a shell script cannot stand in for any of them, so
//! they copy this program to the name they need and write the answers into the
//! `<name>.runner.json` beside it.
//!
//! The first rule that fits the call answers it. A call that no rule fits ends
//! with [`NO_RULE`] and says so, so that a test cannot pass by an answer that
//! nobody wrote down.
use serde::Deserialize;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// No program that the tests stand in for ends with this code by itself.
const NO_RULE: u8 = 99;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rules {
    /// Gets one line for each call, the arguments with a space between them,
    /// before the call is answered.
    log: Option<PathBuf>,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    /// The arguments of the call. `*` fits any one of them, and `...` at the
    /// end all that follow, if any. Without this the rule fits every call.
    args: Option<Vec<String>>,
    /// The rule fits only while this file exists.
    if_file: Option<PathBuf>,
    /// The rule fits only if this variable is set to a text that is not empty.
    if_env: Option<String>,
    /// Leave the answer to the Herdr with panes and agents in `fake-herdr.rs`.
    #[serde(default)]
    pass: bool,
    /// Text to add at the end of a file.
    append: Option<Append>,
    /// The end of this file gets all that the call reads on its standard
    /// input, after the text of `append`.
    append_stdin: Option<PathBuf>,
    /// Keep the exact arguments and a copy of the file named by the last one.
    /// Arguments are written last, as the readiness marker for the copy.
    capture_file: Option<CaptureFile>,
    #[serde(default)]
    sleep_ms: u64,
    /// Printed in this order, as far as they are given.
    #[serde(default)]
    stdout: String,
    stdout_file: Option<PathBuf>,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    code: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Append {
    path: PathBuf,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureFile {
    args: PathBuf,
    file: PathBuf,
}

impl Rule {
    fn fits(&self, args: &[String]) -> bool {
        self.args
            .as_ref()
            .is_none_or(|wanted| same_call(wanted, args))
            && self.if_file.as_ref().is_none_or(|path| path.exists())
            && self
                .if_env
                .as_ref()
                .is_none_or(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
    }

    fn capture(&self, args: &[String]) {
        if let Some(capture) = &self.capture_file {
            let file = args.last().expect("the stand-in got a file argument");
            fs::copy(file, &capture.file).expect("keep the file given to the stand-in");
            fs::write(&capture.args, serde_json::to_vec(args).unwrap())
                .expect("keep the arguments of the stand-in");
        }
    }

    fn write_down(&self, input: &mut impl Read) {
        if let Some(more) = &self.append {
            append(&more.path, more.text.as_bytes());
        }
        if let Some(path) = &self.append_stdin {
            let mut text = Vec::new();
            input
                .read_to_end(&mut text)
                .expect("read the input of the stand-in");
            append(path, &text);
        }
    }
}

fn same_call(wanted: &[String], given: &[String]) -> bool {
    let (wanted, given) = match wanted.split_last() {
        Some((last, first)) if last == "..." => (first, given.get(..first.len())),
        _ => (wanted, Some(given)),
    };
    given.is_some_and(|given| {
        wanted.len() == given.len()
            && wanted
                .iter()
                .zip(given)
                .all(|(wanted, given)| wanted == "*" || wanted == given)
    })
}

/// The end of this call, or `None` if the ordinary fake Herdr answers it.
pub(super) fn answer(rules: &Rules, args: &[String]) -> Option<ExitCode> {
    if let Some(log) = &rules.log {
        append(log, format!("{}\n", args.join(" ")).as_bytes());
    }
    let Some(rule) = rules.rules.iter().find(|rule| rule.fits(args)) else {
        eprintln!("the stand-in has no rule for: {}", args.join(" "));
        return Some(ExitCode::from(NO_RULE));
    };
    rule.capture(args);
    rule.write_down(&mut std::io::stdin());
    if rule.pass {
        return None;
    }
    std::thread::sleep(Duration::from_millis(rule.sleep_ms));
    let mut text = rule.stdout.clone().into_bytes();
    if let Some(path) = &rule.stdout_file {
        text.extend(fs::read(path).expect("read the file with the answer"));
    }
    // A caller that has gone away is not this program's fault.
    let _ = std::io::stdout().write_all(&text);
    let _ = std::io::stderr().write_all(rule.stderr.as_bytes());
    Some(ExitCode::from(rule.code))
}

/// One write, so that calls at the same time do not mix their lines.
fn append(path: &Path, text: &[u8]) {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(text))
        .expect("write the log of the stand-in");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fitting(rules: &serde_json::Value, call: &[&str]) -> Option<u8> {
        let rules: Rules = serde_json::from_value(rules.clone()).unwrap();
        let call: Vec<String> = call.iter().map(|word| (*word).to_owned()).collect();
        rules
            .rules
            .iter()
            .find(|rule| rule.fits(&call))
            .map(|rule| rule.code)
    }

    /// Fails if a rule fits a call that is shorter, longer or differs in one
    /// word, or if a later rule answers before an earlier one.
    #[test]
    fn the_first_rule_with_the_words_of_the_call_answers() {
        let rules = json!({"rules": [
            {"args": ["workspace", "close", "..."], "code": 1},
            {"args": ["pane", "*", "p1"], "code": 2},
            {"args": ["pane", "..."], "code": 3},
            {"args": ["--version"], "code": 4},
        ]});
        let calls: [(&[&str], Option<u8>); 9] = [
            (&["workspace", "close", "w1"], Some(1)),
            (&["workspace", "close"], Some(1)),
            (&["workspace"], None),
            (&["workspace", "list"], None),
            (&["pane", "read", "p1"], Some(2)),
            (&["pane", "read", "p1", "--ansi"], Some(3)),
            (&["--version"], Some(4)),
            (&["--version", "more"], None),
            (&[], None),
        ];
        for (call, code) in calls {
            assert_eq!(fitting(&rules, call), code, "{call:?}");
        }
    }

    /// Fails if a condition that does not hold is ignored, or if a misspelled
    /// key passes as a rule without it.
    #[test]
    fn a_rule_with_a_condition_fits_only_while_it_holds() {
        let here = env::current_exe().unwrap();
        for (condition, code) in [
            (json!({"if_file": here, "code": 1}), 1),
            (json!({"if_file": here.join("missing"), "code": 1}), 2),
            (json!({"if_env": "PATH", "code": 1}), 1),
            (json!({"if_env": "MV_FAKE_HERDR_NOT_SET", "code": 1}), 2),
        ] {
            let rules = json!({"rules": [condition, {"code": 2}]});
            assert_eq!(fitting(&rules, &["any"]), Some(code), "{rules}");
        }
        let misspelled = json!({"rules": [{"if_flie": "x"}]});
        assert!(serde_json::from_value::<Rules>(misspelled).is_err());
    }

    /// A copied file survives its original, and argv is kept without joining
    /// words or treating shell metacharacters as syntax.
    #[test]
    fn a_rule_keeps_exact_arguments_and_the_file_given_to_it() {
        let dir = env::temp_dir().join(format!("mv-fake-herdr-capture-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let original = dir.join("file & percent% caret^ space.html");
        let copy = dir.join("copy.html");
        let noted = dir.join("args.json");
        fs::write(&original, b"private link\n").unwrap();
        let args = vec![
            "url.dll,FileProtocolHandler".to_owned(),
            original.to_str().unwrap().to_owned(),
        ];
        let rule: Rule = serde_json::from_value(json!({
            "capture_file": {"args": noted, "file": copy}
        }))
        .unwrap();
        rule.capture(&args);
        fs::remove_file(original).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"private link\n");
        assert_eq!(
            serde_json::from_slice::<Vec<String>>(&fs::read(&noted).unwrap()).unwrap(),
            args
        );
        fs::remove_file(copy).unwrap();
        fs::remove_file(noted).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    /// Fails if the input is dropped, comes before the text of `append`, or
    /// takes the place of an earlier call, or if a rule without the key reads
    /// its input.
    #[test]
    fn a_rule_keeps_the_input_of_each_call_after_its_own_text() {
        let file = env::temp_dir().join(format!("mv-fake-herdr-stdin-{}", std::process::id()));
        let append_text = json!({"path": file, "text": "request\n"});
        let rule = |value: serde_json::Value| serde_json::from_value::<Rule>(value).unwrap();
        let keeps = rule(json!({"append": append_text, "append_stdin": file}));
        for input in ["one\n", "two\n"] {
            keeps.write_down(&mut input.as_bytes());
        }
        let mut unread = "three\n".as_bytes();
        rule(json!({"append": append_text})).write_down(&mut unread);
        let kept = fs::read_to_string(&file).unwrap();
        fs::remove_file(&file).unwrap();
        assert_eq!(kept, "request\none\nrequest\ntwo\nrequest\n");
        assert_eq!(unread, "three\n".as_bytes());
    }
}
