//! `multiverse projects` aligns its path column by terminal cell width, not
//! `chars().count()` (card `20261207-b-e0129b`, spec-cli.md §7).
//!
//! Every run uses the repository's fake Herdr, a temporary config, state,
//! HOME and project — never the real fleet.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::PathBuf;

use mv_board::layout::cell_width;
use support::{assert_code, stdout, Sandbox};

/// A wide CJK name (6 chars, 12 cells) and a name ending in a combining
/// acute accent (5 chars, 4 cells), beside ASCII names.
const WIDE: &str = "データベース";
const COMBINING: &str = "cafe\u{301}";

/// Appends `alpha`, [`COMBINING`] and [`WIDE`] to the sandbox's own
/// `sandbox` and `recipient` projects, each at its own directory.
fn add_projects(sandbox: &Sandbox) -> Vec<(&'static str, PathBuf)> {
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    let mut added = Vec::new();
    for (name, dir) in [
        ("alpha", "p-alpha"),
        (COMBINING, "p-combining"),
        (WIDE, "p-wide"),
    ] {
        let path = sandbox.root.join(dir);
        fs::create_dir(&path).unwrap();
        config.push_str(&format!(
            "\n[projects.\"{name}\"]\npath = '{}'\n",
            path.display()
        ));
        added.push((name, path));
    }
    fs::write(&config_path, config).unwrap();
    mv_config::load::load_config(&config_path)
        .expect("display-width fixture must be valid under the real config schema");
    added
}

#[test]
fn projects_path_column_starts_at_same_cell_for_wide_and_combining_names() {
    let sandbox = Sandbox::new();
    let added = add_projects(&sandbox);
    let path_of = |name: &str| {
        added
            .iter()
            .find(|(added_name, _)| *added_name == name)
            .map(|(_, path)| path.display().to_string())
            .unwrap()
    };

    let output = sandbox.cli(&["projects"]);
    assert_code(&output, 0);
    let text = stdout(&output);

    // Golden: the widest name is WIDE at 12 cells, so every path starts at
    // cell 14 (12 + the two-space gutter).
    let expected = format!(
        "alpha{}  {}\n\
         {COMBINING}{}  {}\n\
         recipient{}  {}\n\
         sandbox{}  {}\n\
         {WIDE}  {}\n",
        " ".repeat(7),
        path_of("alpha"),
        " ".repeat(8),
        path_of(COMBINING),
        " ".repeat(3),
        sandbox.recipient.display(),
        " ".repeat(5),
        sandbox.project.display(),
        path_of(WIDE),
    );
    assert_eq!(text, expected);

    // Cell offsets, not byte offsets: the text before each row's path
    // occupies the same number of terminal cells on every row.
    let paths = [
        path_of("alpha"),
        path_of(COMBINING),
        sandbox.recipient.display().to_string(),
        sandbox.project.display().to_string(),
        path_of(WIDE),
    ];
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), paths.len(), "{text}");
    for (line, path) in lines.iter().zip(&paths) {
        let byte_offset = line.find(path.as_str()).expect("row carries its path");
        assert_eq!(
            cell_width(&line[..byte_offset]),
            14,
            "path column misaligned in row {line:?}"
        );
    }
}

#[test]
fn projects_ascii_listing_is_unchanged() {
    let sandbox = Sandbox::new();

    let output = sandbox.cli(&["projects"]);
    assert_code(&output, 0);
    assert_eq!(
        stdout(&output),
        format!(
            "recipient  {}\nsandbox    {}\n",
            sandbox.recipient.display(),
            sandbox.project.display()
        )
    );
}
