//! Every `multiverse ...` command an agent is shown in `prompts/**` must
//! parse under the current CLI — a prompt teaching a flag the parser rejects
//! is a cutover bug exactly like a CLI regression, just discovered from the
//! other direction. `templates/**` names no command, so only `prompts/**`
//! is read.
//!
//! The commands are found in the prompt files, never listed by hand. A code
//! span or a line of a fenced block that holds the word `multiverse` with
//! something after it shows a command, from that word to its end
//! ([`shown_commands`]). Each is parsed as written: `<task>`, `SEQ` and
//! `"..."` are ordinary words to the parser. One that cannot be parsed as
//! written needs an entry in [`EXCEPTIONS`], which is keyed by its text, not
//! by file or line. A command outside backticks and fences is not seen.
//!
//! Parsing only: [`rejection`] stops the binary before any command runs.
//!
//! Run with `cargo test -p mv-cli --test prompt_commands --locked`.

// This test only needs `Sandbox::new`/`command`/`snapshot`; `support`'s other
// helpers (`herdr`, `dispatch`, `task_dirs`, `seed_task`) exist for
// `cli_workflows.rs`'s own coverage and would otherwise warn as unused in
// this binary's own compilation unit (each integration test compiles
// `mod support` fresh).
#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;

use support::Sandbox;

/// A text in the prompts and the argument lists to parse for it.
struct StandIn {
    shown: &'static str,
    /// Empty: `shown` is not a command.
    parse: &'static [&'static [&'static str]],
}

/// Commands that do not parse as the prompts write them. `shown` is the whole
/// command with its line breaks folded; an entry no prompt shows any more
/// fails the test.
const EXCEPTIONS: &[StandIn] = &[
    // Named in prose, with the arguments left to the reader or `--help`.
    StandIn {
        shown: "multiverse backlog annotate",
        parse: &[&["backlog", "annotate", "CARD", "--note", "text"]],
    },
    StandIn {
        shown: "multiverse backlog ask",
        parse: &[&[
            "backlog",
            "ask",
            "Question?",
            "--option",
            "A",
            "--option",
            "B",
            "--recommend",
            "1",
            "--ordinary",
        ]],
    },
    StandIn {
        shown: "multiverse heavy run",
        parse: &[&["heavy", "run", "--", "true"]],
    },
    StandIn {
        shown: "multiverse tasks --acknowledge",
        parse: &[&["tasks", "--acknowledge", "TASK"]],
    },
    StandIn {
        shown: "multiverse tasks --supersede",
        parse: &[&["tasks", "--supersede", "TASK"]],
    },
    // Optional parts and alternatives, each spelled out.
    StandIn {
        shown: "multiverse dispatch <path> --from-revise <task-id> [--dry-run|--yes]",
        parse: &[
            &["dispatch", "PATH", "--from-revise", "TASK"],
            &["dispatch", "PATH", "--from-revise", "TASK", "--dry-run"],
            &["dispatch", "PATH", "--from-revise", "TASK", "--yes"],
        ],
    },
    StandIn {
        shown: "multiverse heavy run [--pool …] -- <command>",
        parse: &[
            &["heavy", "run", "--", "true"],
            &["heavy", "run", "--pool", "remote", "--", "true"],
        ],
    },
    StandIn {
        shown: "multiverse scratch open|read|close",
        parse: &[
            &["scratch", "open"],
            &["scratch", "read"],
            &["scratch", "close"],
        ],
    },
    // The placeholder stands for a number.
    StandIn {
        shown: "multiverse activity inbox --replay-last N",
        parse: &[&["activity", "inbox", "--replay-last", "5"]],
    },
    // `rejection` passes its own `--config`.
    StandIn {
        shown: "multiverse --config … heavy suite",
        parse: &[&["heavy", "suite"]],
    },
    // Not commands: how the inbox shows a sender, a mail permission, the tail
    // of `activity send multiverse "..." --ask`, and the CLI in general.
    StandIn {
        shown: "multiverse (verified)",
        parse: &[],
    },
    StandIn {
        shown: "multiverse -> PROJECT",
        parse: &[],
    },
    StandIn {
        shown: "multiverse \"...\" --ask",
        parse: &[],
    },
    StandIn {
        shown: "multiverse ...",
        parse: &[],
    },
];

/// Parts the prose names beside a command instead of inside it, so no shown
/// command holds them. Not found automatically; stale entries fail as above.
const SPELLED_APART: &[StandIn] = &[
    StandIn {
        shown: "`--role`",
        parse: &[&[
            "backlog", "add", "Title", "--why", "text", "--role", "scout",
        ]],
    },
    StandIn {
        shown: "`--replay-since SEQ`",
        parse: &[&["activity", "inbox", "--replay-since", "42"]],
    },
    StandIn {
        shown: "`multiverse activity show SEQ` (or `PROJECT#SEQ`)",
        parse: &[&["activity", "show", "PROJECT#42"]],
    },
];

/// Every `prompts/**/*.md` file as its `prompts/...` path and text.
fn prompt_files() -> BTreeMap<String, String> {
    let root = support::manifest_dir().join("../..");
    let mut folders = vec![root.join("prompts")];
    let mut files = BTreeMap::new();
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", folder.display()))
        {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                // With `/` on every system, as the tests write it.
                let name = path
                    .strip_prefix(&root)
                    .unwrap()
                    .display()
                    .to_string()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                let text =
                    fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {name}: {e}"));
                files.insert(name, text);
            }
        }
    }
    files
}

fn folded(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The command `code` shows: from its first word `multiverse` to the end.
/// The bare word is a name, not a command.
fn command_in(code: &str) -> Option<String> {
    let words: Vec<&str> = code.split_whitespace().collect();
    let start = words.iter().position(|word| *word == "multiverse")?;
    (start + 1 < words.len()).then(|| words[start..].join(" "))
}

/// The commands `text` shows, each with the line it starts on. A span may
/// wrap over lines but not leave its paragraph: a stray backtick would turn
/// code and prose around and hide what follows, so it panics.
fn shown_commands(file: &str, text: &str) -> Vec<(usize, String)> {
    let mut commands = Vec::new();
    let mut fenced = false;
    let mut span: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        let fence = line.starts_with("```");
        if let Some((start, code)) = &span {
            assert!(
                !fence && !line.is_empty(),
                "{file}:{start}: backtick without a partner before {code:?}"
            );
        }
        if fence {
            fenced = !fenced;
        } else if fenced {
            // A shell comment is not part of the command.
            let code = line.split(" #").next().unwrap_or(line);
            commands.extend(command_in(code).map(|command| (index + 1, command)));
        } else {
            for (part_index, part) in line.split('`').enumerate() {
                if part_index > 0 {
                    span = match span.take() {
                        Some((start, code)) => {
                            commands.extend(command_in(&code).map(|command| (start, command)));
                            None
                        }
                        None => Some((index + 1, String::new())),
                    };
                }
                if let Some((_, code)) = &mut span {
                    code.push_str(part);
                }
            }
            if let Some((_, code)) = &mut span {
                code.push(' ');
            }
        }
    }
    commands
}

/// The arguments of a shown command. Double quotes group words; nothing else
/// of the shell is understood.
fn arguments(command: &str) -> Vec<String> {
    command
        .split('"')
        .enumerate()
        .flat_map(|(index, part)| {
            if index % 2 == 1 {
                vec![part.to_owned()]
            } else {
                part.split_whitespace().map(str::to_owned).collect()
            }
        })
        .skip(1)
        .collect()
}

/// Clap's message for [`rejection`]'s own `--config` value.
const ACCEPTED: &str = "invalid UTF-8 was detected in one or more arguments";

/// An argument that is not Unicode, which no command takes.
#[cfg(unix)]
fn not_unicode() -> OsString {
    std::os::unix::ffi::OsStringExt::from_vec(b"\xff".to_vec())
}

/// Half of a surrogate pair.
#[cfg(windows)]
fn not_unicode() -> OsString {
    std::os::windows::ffi::OsStringExt::from_wide(&[0xd800])
}

/// Why the CLI's parser rejects `args`, or `None` when it accepts them. No
/// command runs either way. The binary gets `--config` with a value that is
/// not UTF-8, which the parser always refuses. It looks at that value only
/// after it has parsed and validated the whole subcommand, so an error in
/// `args` is reported instead of it.
/// `the_parser_check_sees_errors_and_runs_nothing` holds clap to that order.
fn rejection<S: AsRef<str>>(sandbox: &Sandbox, args: &[S]) -> Option<String> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    // An option here would make the parser look at `--config` too early.
    if args.first().is_none_or(|first| first.starts_with('-')) {
        return Some("does not start with a subcommand".to_owned());
    }
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .arg("--config")
        .arg(not_unicode())
        .args(&args)
        .output()
        .expect("run built multiverse binary");
    let error = support::stderr(&output);
    // Clap answers `--help` itself, with exit 0 and before it looks further.
    let accepted = match output.status.code() {
        Some(0) => args.contains(&"--help"),
        Some(2) => error.contains(ACCEPTED),
        _ => false,
    };
    (!accepted).then(|| format!("{args:?}: {:?}: {error}", output.status))
}

#[test]
fn every_command_the_prompts_show_parses() {
    let sandbox = Sandbox::new();
    let mut places: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (file, text) in prompt_files() {
        for (line, command) in shown_commands(&file, &text) {
            places
                .entry(command)
                .or_default()
                .push(format!("{file}:{line}"));
        }
    }
    assert!(!places.is_empty(), "no command found in prompts/");

    let mut problems = Vec::new();
    for (command, places) in &places {
        let exception = EXCEPTIONS.iter().find(|entry| entry.shown == command);
        let errors: Vec<String> = match exception {
            Some(entry) => entry
                .parse
                .iter()
                .filter_map(|args| rejection(&sandbox, args))
                .collect(),
            None => rejection(&sandbox, &arguments(command))
                .into_iter()
                .collect(),
        };
        for error in errors {
            problems.push(format!("{}: `{command}`\n{error}", places.join(", ")));
        }
    }
    for entry in EXCEPTIONS {
        if !places.contains_key(entry.shown) {
            problems.push(format!("no prompt shows `{}`: drop its entry", entry.shown));
        }
    }
    assert!(
        problems.is_empty(),
        "correct the prompt, or add the command to EXCEPTIONS if it is only a mention or a \
         placeholder cannot be parsed:\n\n{}",
        problems.join("\n")
    );
}

#[test]
fn every_part_the_prose_spells_apart_parses() {
    let sandbox = Sandbox::new();
    let prompts: Vec<String> = prompt_files().values().map(|text| folded(text)).collect();
    for entry in SPELLED_APART {
        assert!(
            prompts.iter().any(|text| text.contains(entry.shown)),
            "no prompt says {}: drop its entry",
            entry.shown
        );
        for args in entry.parse {
            assert_eq!(rejection(&sandbox, args), None, "{}", entry.shown);
        }
    }
}

/// Without this, a parser that looked at `--config` first would accept every
/// command above.
#[test]
fn the_parser_check_sees_errors_and_runs_nothing() {
    let sandbox = Sandbox::new();
    let rejected: [(&[&str], &str); 7] = [
        (&["no-such-command"], "unrecognized subcommand"),
        (&["backlog", "list", "--bogus"], "unexpected argument"),
        (&["backlog", "annotate", "CARD"], "--note <TEXT>"),
        (&["tasks", "--supersede"], "a value is required"),
        (&["board", "--limit", "many"], "invalid value"),
        (
            &["pickers", "--focus", "1", "--decisions"],
            "cannot be used with",
        ),
        (&["--config", "x", "board"], "does not start with"),
    ];
    for (args, expected) in rejected {
        let error = rejection(&sandbox, args).unwrap_or_else(|| panic!("{args:?} was accepted"));
        assert!(error.contains(expected), "{args:?}: {error}");
    }

    let before = sandbox.snapshot();
    assert_eq!(rejection(&sandbox, &["halt", "on"]), None);
    assert!(sandbox.snapshot() == before, "`halt on` ran");
}

#[test]
fn commands_are_found_in_spans_and_fenced_blocks() {
    let text = "\
Run `multiverse backlog
  done <item> --evidence \"...\"` or `multiverse`, not multiverse board.

```sh
LANG=C multiverse activity inbox   # until nothing is new
owner: multiverse
```
- `multiverse sweep` and `git status`
";
    let found = shown_commands("sample.md", text);
    let expected = [
        (1, "multiverse backlog done <item> --evidence \"...\""),
        (5, "multiverse activity inbox"),
        (8, "multiverse sweep"),
    ];
    assert_eq!(
        found
            .iter()
            .map(|(line, command)| (*line, command.as_str()))
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        arguments("multiverse backlog add \"<two words>\" --why \"...\""),
        ["backlog", "add", "<two words>", "--why", "..."]
    );
}

/// The Builder/Scout commands around the safety wording must stay in those
/// prompts, not only somewhere in `prompts/**`.
#[test]
fn builder_and_scout_prompts_show_their_commands() {
    let prompts = prompt_files();
    for (file, command) in [
        ("prompts/role-scout.md", "multiverse start"),
        ("prompts/role-builder.md", "multiverse start"),
        ("prompts/role-scout.md", "multiverse backlog add"),
        ("prompts/role-scout.md", "multiverse notify"),
        ("prompts/role-builder.md", "multiverse notify"),
        (
            "prompts/role-builder.md",
            "multiverse scratch open|read|close",
        ),
    ] {
        let with_arguments = format!("{command} ");
        assert!(
            shown_commands(file, &prompts[file])
                .iter()
                .any(|(_, shown)| shown == command || shown.starts_with(&with_arguments)),
            "{file} no longer shows `{command}`"
        );
    }
}

/// A prompt's text with its line wraps folded, so a phrase is found
/// wherever the paragraph happens to break.
fn unwrapped_prompt(name: &str) -> String {
    let path = support::manifest_dir().join("../../prompts").join(name);
    folded(
        &fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display())),
    )
}

/// Card `20261226-b-2a0b2f`: every role that files findings is told to look
/// first and to annotate a card that already covers the finding.
#[test]
fn every_filing_role_is_told_to_look_before_it_files() {
    for role in [
        "builder",
        "critic",
        "scout",
        "seer",
        "archivist",
        "artisan",
        "watcher",
    ] {
        let text = unwrapped_prompt(&format!("role-{role}.md"));
        for rule in [
            "run `multiverse backlog list` first",
            "already has the same root cause, or the finding is a follow-up of the card your lane \
             is on, add a note to that card instead of filing a new one: \
             `multiverse backlog annotate <card-id> --note",
            "Otherwise file one card per root cause",
            "Write \"not reproduced\" in the note or card when you only read it",
            "A severe or urgent finding still gets its own card.",
        ] {
            assert!(text.contains(rule), "role-{role}.md lost: {rule}");
        }
    }
}

/// A merge closes a card only with `--covers-card`; the Nexus prompt must
/// say when to pass it, and must not promise a close without it.
#[test]
fn the_nexus_prompt_says_when_to_pass_covers_card() {
    let text = unwrapped_prompt("role-nexus.md");
    for rule in [
        "Pass `--covers-card` when the lane finishes the whole card.",
        "Leave it off when the lane does only part of the card,",
        "A note added after the lane was linked keeps the card open, even with the flag.",
    ] {
        assert!(text.contains(rule), "role-nexus.md lost: {rule}");
    }
    assert!(
        !text.contains("closes the item only after the branch lands"),
        "role-nexus.md still says any named card closes"
    );
}
