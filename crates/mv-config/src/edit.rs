//! `toml_edit`-based in-place edits: `add`/`new` append, never
//! rewrite, and preserve the user's comments.
//!
//! `cli.py:6429-6432`'s `add`/`new` commands append a new
//! `[accounts.<name>]` or `[projects.<name>]` block to the end of its
//! parent table without touching anything already there. `toml_edit`'s
//! `DocumentMut` is what makes that possible: unlike `toml::Value`, it
//! keeps every comment and the original formatting of everything it
//! does not touch, so round-tripping a hand-commented `config.toml`
//! through this module changes only the lines this module adds.

use toml_edit::{Array, DocumentMut, InlineTable, Item, Key, Table, Value};

use crate::error::ConfigError;

/// Restore the original document's LF or CRLF endings after a TOML edit.
/// Mixed LF/CRLF input is refused instead of silently normalizing it.
pub fn restore_line_endings(original: &str, rendered: String) -> Option<String> {
    let crlf = original.matches("\r\n").count();
    if crlf == 0 {
        return Some(rendered);
    }
    if crlf == original.matches('\n').count() {
        return Some(rendered.replace("\r\n", "\n").replace('\n', "\r\n"));
    }
    None
}

/// Appends a new `[accounts.<name>]` block with the given scalar
/// string fields, in document order, after everything already in the
/// `[accounts]` table. Refuses if an account by that name already
/// exists, or if the document's top-level `accounts` key is present
/// but is not itself a table.
pub fn append_account(
    doc: &mut DocumentMut,
    name: &str,
    fields: &[(&str, &str)],
) -> Result<(), ConfigError> {
    append_subtable(doc, "accounts", name, fields)
}

/// Appends a new `[projects.<name>]` block the same way
/// [`append_account`] appends an account block.
pub fn append_project(
    doc: &mut DocumentMut,
    name: &str,
    fields: &[(&str, &str)],
) -> Result<(), ConfigError> {
    append_subtable(doc, "projects", name, fields)
}

/// Shared implementation behind [`append_account`] and [`append_project`]:
/// create `parent_key`'s table if it does not already exist, refuse to
/// overwrite `child_key` if it is already present, and otherwise append a
/// new `[<parent_key>.<child_key>]` table holding `fields` in order.
fn append_subtable(
    doc: &mut DocumentMut,
    parent_key: &str,
    child_key: &str,
    fields: &[(&str, &str)],
) -> Result<(), ConfigError> {
    let root = doc.as_table_mut();
    let parent_item = root
        .entry(parent_key)
        .or_insert_with(|| Item::Table(Table::new()));
    let parent = parent_item
        .as_table_mut()
        .ok_or_else(|| ConfigError::new(format!("{parent_key} is not a table in this config")))?;

    if parent.contains_key(child_key) {
        return Err(ConfigError::new(format!(
            "{parent_key}.{child_key} already exists — append never overwrites"
        )));
    }

    let mut child = Table::new();
    // Explicit, not implicit: an implicit table has no header line of its
    // own in the rendered TOML, but a freshly appended block must print
    // its own `[parent_key.child_key]` header, the same shape as a
    // hand-written `[accounts.<name>]` block.
    child.set_implicit(false);
    for (key, value) in fields {
        child.insert(key, Item::Value(Value::from(*value)));
    }
    parent.insert(child_key, Item::Table(child));
    Ok(())
}

/// Rename a configured project `old` to `new` in `doc`, preserving every
/// comment, sibling declaration order, and untouched formatting.
///
/// Updates:
/// - `[projects.<old>]` (and any nested tables such as `[projects.<old>.chains]`)
///   renamed in place to `[projects.<new>]`
/// - `previous_names` on `[projects.<new>]` (adds `old`; drops `new` if the
///   project is being renamed back to a prior alias)
/// - `path` on `[projects.<new>]` when `new_path` is `Some`
/// - `[activity.pairs]` and `[mail.pairs]` keys and recipient arrays, whether
///   `pairs` is a table or an inline table
/// - the `[heavy.suites.<old>]` key, in either form
/// - `[board].dashboard_tab` when written as a project-name array
///
/// Every other key moves with the table unchanged, including the
/// single-seat placement keys (`seat`, `queue`, `max_lanes`, `seat_caps`,
/// `borrow_critic`): they name seats, never the project, so a renamed
/// project keeps exactly the placement it had.
///
/// Returns human-readable descriptions of each edit applied.
pub fn rename_project(
    doc: &mut DocumentMut,
    old: &str,
    new: &str,
    new_path: Option<&str>,
) -> Result<Vec<String>, ConfigError> {
    if old == new {
        return Err(ConfigError::new(format!(
            "projects.{old}: new name matches current name"
        )));
    }
    let mut changes = Vec::new();

    // 1. Rename `[projects.<old>]` -> `[projects.<new>]` in place.
    let projects = doc
        .get_mut("projects")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| ConfigError::new("projects table is missing or not a table"))?;
    if !projects.contains_key(old) {
        return Err(ConfigError::new(format!(
            "projects.{old} does not exist in config"
        )));
    }
    if projects.contains_key(new) {
        return Err(ConfigError::new(format!(
            "projects.{new} already exists in config"
        )));
    }
    rename_table_key_in_place(projects, old, new);
    changes.push(format!("config.toml: [projects.{old}] -> [projects.{new}]"));

    let project_table = projects
        .get_mut(new)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| ConfigError::new(format!("projects.{new} is not a table")))?;

    // 2. Update `path` if `--path` was requested.
    if let Some(path_str) = new_path {
        if let Some(existing) = project_table.get_mut("path").and_then(Item::as_value_mut) {
            let decor = existing.decor().clone();
            let mut replacement = Value::from(path_str);
            *replacement.decor_mut() = decor;
            *existing = replacement;
        } else {
            project_table.insert("path", Item::Value(Value::from(path_str)));
        }
        changes.push(format!("config.toml: projects.{new}.path = {path_str:?}"));
    }

    // 3. Record `old` in `previous_names` (removing `new` on rename-back).
    let mut prev_list: Vec<String> = match project_table.get("previous_names") {
        Some(item) => {
            let array = item.as_array().ok_or_else(|| {
                ConfigError::new(format!(
                    "projects.{new}.previous_names must be an array of strings"
                ))
            })?;
            let mut out = Vec::with_capacity(array.len());
            for elem in array.iter() {
                let s = elem.as_str().ok_or_else(|| {
                    ConfigError::new(format!(
                        "projects.{new}.previous_names must contain only strings"
                    ))
                })?;
                if s != new && !out.iter().any(|x| x == s) {
                    out.push(s.to_string());
                }
            }
            out
        }
        None => Vec::new(),
    };
    if !prev_list.iter().any(|x| x == old) {
        prev_list.push(old.to_string());
    }
    let mut array = Array::new();
    for name in &prev_list {
        array.push(name.as_str());
    }
    if let Some(existing) = project_table
        .get_mut("previous_names")
        .and_then(Item::as_value_mut)
    {
        let decor = existing.decor().clone();
        let mut replacement = Value::Array(array);
        *replacement.decor_mut() = decor;
        *existing = replacement;
    } else {
        project_table.insert("previous_names", Item::Value(Value::Array(array)));
    }
    changes.push(format!(
        "config.toml: projects.{new}.previous_names = {prev_list:?}"
    ));

    // 4. Update `[activity.pairs]` and `[mail.pairs]`.
    for section in ["activity", "mail"] {
        if let Some(pairs_item) = doc
            .get_mut(section)
            .and_then(Item::as_table_like_mut)
            .and_then(|t| t.get_mut("pairs"))
        {
            if rename_key_in_place(pairs_item, old, new) {
                changes.push(format!("config.toml: [{section}.pairs] key {old} -> {new}"));
            }
            let Some(pairs) = pairs_item.as_table_like_mut() else {
                continue;
            };
            let senders: Vec<String> = pairs.iter().map(|(k, _)| k.to_string()).collect();
            for sender in senders {
                if let Some(recipients) = pairs.get_mut(&sender).and_then(Item::as_array_mut) {
                    if replace_in_array(recipients, old, new) {
                        changes.push(format!(
                            "config.toml: [{section}.pairs].{sender} recipient {old} -> {new}"
                        ));
                    }
                }
            }
        }
    }

    // 5. Rename `[heavy.suites.<old>]`, which must name a configured project.
    if let Some(suites) = doc
        .get_mut("heavy")
        .and_then(Item::as_table_like_mut)
        .and_then(|t| t.get_mut("suites"))
    {
        if rename_key_in_place(suites, old, new) {
            changes.push(format!(
                "config.toml: [heavy.suites.{old}] -> [heavy.suites.{new}]"
            ));
        }
    }

    // 6. Update `[board].dashboard_tab` when configured as an array.
    if let Some(tabs) = doc
        .get_mut("board")
        .and_then(Item::as_table_mut)
        .and_then(|t| t.get_mut("dashboard_tab"))
        .and_then(Item::as_array_mut)
    {
        if replace_in_array(tabs, old, new) {
            changes.push(format!(
                "config.toml: [board].dashboard_tab entry {old} -> {new}"
            ));
        }
    }

    Ok(changes)
}

/// Rename key `old` to `new` in `item`, a table or an inline table. Returns
/// whether it did: not when `old` is absent or `new` is already taken.
fn rename_key_in_place(item: &mut Item, old: &str, new: &str) -> bool {
    match item {
        Item::Table(table) if table.contains_key(old) && !table.contains_key(new) => {
            rename_table_key_in_place(table, old, new);
            true
        }
        Item::Value(Value::InlineTable(table))
            if table.contains_key(old) && !table.contains_key(new) =>
        {
            rename_inline_key_in_place(table, old, new);
            true
        }
        _ => false,
    }
}

fn rename_inline_key_in_place(table: &mut InlineTable, old: &str, new: &str) {
    let entries: Vec<(Key, Value)> = table
        .iter()
        .map(|(k, value)| {
            let key = table.key(k).expect("key was just listed by iter()");
            (key.clone(), value.clone())
        })
        .collect();
    table.clear();
    for (old_key, value) in entries {
        if old_key.get() == old {
            let new_key = Key::new(new).with_leaf_decor(old_key.leaf_decor().clone());
            table.insert_formatted(&new_key, value);
        } else {
            table.insert_formatted(&old_key, value);
        }
    }
}

fn rename_table_key_in_place(table: &mut Table, old: &str, new: &str) {
    let order: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    let entries: Vec<(Key, Item)> = order
        .iter()
        .map(|k| {
            let (key, item) = table
                .get_key_value(k)
                .expect("key was just listed by iter()");
            (key.clone(), item.clone())
        })
        .collect();
    table.clear();
    for (old_key, item) in entries {
        if old_key.get() == old {
            let new_key = Key::new(new).with_leaf_decor(old_key.leaf_decor().clone());
            table.insert_formatted(&new_key, item);
        } else {
            table.insert_formatted(&old_key, item);
        }
    }
}

fn replace_in_array(array: &mut Array, old: &str, new: &str) -> bool {
    let mut changed = false;
    for i in 0..array.len() {
        if array.get(i).and_then(Value::as_str) == Some(old) {
            array.replace(i, new);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMENTED_CONFIG: &str = r#"# Herdr Multiverse — example configuration
max_concurrent = 3

[accounts.claude-personal]
# A seat-level comment that must survive untouched.
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: absolute path to the personal Claude config dir>>"
"#;

    #[test]
    fn append_account_preserves_every_existing_comment() {
        let mut doc: DocumentMut = COMMENTED_CONFIG.parse().unwrap();
        append_account(
            &mut doc,
            "claude-work",
            &[
                ("kind", "claude"),
                ("config_dir_var", "CLAUDE_CONFIG_DIR"),
                (
                    "config_dir",
                    "<<PLACEHOLDER: absolute path to the work Claude config dir>>",
                ),
            ],
        )
        .unwrap();

        let rendered = doc.to_string();
        assert!(rendered.contains("# Herdr Multiverse — example configuration"));
        assert!(rendered.contains("# A seat-level comment that must survive untouched."));
        assert!(rendered.contains("[accounts.claude-personal]"));
        assert!(rendered.contains("[accounts.claude-work]"));
        // The original block, byte for byte, is still a prefix-shaped
        // substring of the output: nothing about it was rewritten.
        assert!(rendered.contains(COMMENTED_CONFIG.trim_end()));
    }

    #[test]
    fn append_account_refuses_to_clobber_an_existing_one() {
        let mut doc: DocumentMut = COMMENTED_CONFIG.parse().unwrap();
        let err = append_account(&mut doc, "claude-personal", &[("kind", "claude")]).unwrap_err();
        assert!(err.message().contains("already exists"));
    }

    #[test]
    fn append_project_creates_the_parent_table_when_absent() {
        let mut doc: DocumentMut = "max_concurrent = 3\n".parse().unwrap();
        append_project(&mut doc, "example", &[("path", "/abs/path")]).unwrap();
        let rendered = doc.to_string();
        assert!(rendered.contains("[projects.example]"));
        assert!(rendered.contains("path = \"/abs/path\""));
    }

    #[test]
    fn rename_project_preserves_comments_order_and_updates_pairs_and_board() {
        let raw = r#"# Top comment
max_concurrent = 3

[board]
# Keep board comment
dashboard_tab = ["alpha", "gamma"]

[projects.alpha]
# Project alpha comment
path = "/tmp/alpha"
short = "al"

[projects.alpha.chains]
# Chain comment
builder = ["seat-a"]

[projects.gamma]
path = "/tmp/gamma"

[activity.pairs]
# Activity pair comment
alpha = ["gamma"]
gamma = ["alpha"]

[mail.pairs]
alpha = ["gamma"]
"#;
        let mut doc: DocumentMut = raw.parse().unwrap();
        let changes = rename_project(&mut doc, "alpha", "beta", Some("/tmp/beta")).unwrap();
        assert!(!changes.is_empty());
        let rendered = doc.to_string();
        assert!(rendered.contains("# Top comment"));
        assert!(rendered.contains("# Keep board comment"));
        assert!(rendered.contains("# Project alpha comment"));
        assert!(rendered.contains("# Chain comment"));
        assert!(rendered.contains("# Activity pair comment"));
        assert!(rendered.contains("[projects.beta]"));
        assert!(rendered.contains("[projects.beta.chains]"));
        assert!(!rendered.contains("[projects.alpha]"));
        assert!(rendered.contains("path = \"/tmp/beta\""));
        assert!(rendered.contains("previous_names = [\"alpha\"]"));
        assert!(rendered.contains("dashboard_tab = [\"beta\", \"gamma\"]"));
        assert!(rendered.contains("beta = [\"gamma\"]"));
        assert!(rendered.contains("gamma = [\"beta\"]"));
        // Declaration order preserved: beta still comes before gamma.
        assert!(
            rendered.find("[projects.beta]").unwrap() < rendered.find("[projects.gamma]").unwrap()
        );
    }

    #[test]
    fn rename_project_keeps_a_pinned_own_queue_placement_identical() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo-a");
        std::fs::create_dir_all(&repo).unwrap();
        let config_path = dir.path().join("config.toml");
        let raw = format!(
            r#"
[accounts.seat-one]
kind = "codex"
short = "s1"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[accounts.seat-two]
kind = "codex"
short = "s2"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: y>>"

[projects.alpha]
path = '{repo}'
seat = "seat-one"
queue = "own"
max_lanes = 3
seat_caps = {{ seat-one = 1, seat-two = 2 }}
borrow_critic = true
"#,
            repo = repo.display(),
        );
        let before = crate::load::load_config_str(&raw, &config_path).unwrap();
        let placement = before.placement("alpha");
        assert_eq!(placement.seat.as_deref(), Some("seat-one"));
        assert!(placement.is_own_queue());

        let mut doc: DocumentMut = raw.parse().unwrap();
        rename_project(&mut doc, "alpha", "beta", None).unwrap();
        let after = crate::load::load_config_str(&doc.to_string(), &config_path).unwrap();
        assert_eq!(after.placement("beta"), placement);
        // A lookup by the old name resolves through `previous_names`.
        assert_eq!(after.placement("alpha"), placement);
        assert!(after.has_seat_placement());
    }

    /// Load `raw`, rename `alpha` to `beta`, and require the edited config to
    /// load too — `projects rename` refuses the rename when it does not.
    fn rename_and_reload(raw: &str) -> (String, crate::load::Config) {
        let path = std::path::Path::new("config.toml");
        // Without a drive a path is not absolute on Windows.
        let raw = &if cfg!(windows) {
            raw.replace("\"/tmp/", "\"C:/tmp/")
        } else {
            raw.to_string()
        };
        crate::load::load_config_str(raw, path).unwrap();
        let mut doc: DocumentMut = raw.parse().unwrap();
        rename_project(&mut doc, "alpha", "beta", None).unwrap();
        let rendered = doc.to_string();
        let config = crate::load::load_config_str(&rendered, path)
            .unwrap_or_else(|error| panic!("{error}\n{rendered}"));
        (rendered, config)
    }

    /// Finding A16: a suite key naming the old project fails validation, so
    /// the rename was refused for every project with a heavy suite.
    #[test]
    fn rename_project_renames_the_heavy_suite_key_in_every_form() {
        let projects = "[projects.alpha]\npath = \"/tmp/alpha\"\n\n\
                        [projects.gamma]\npath = \"/tmp/gamma\"\n\n";
        for suites in [
            "[heavy.suites.alpha]\n# Suite comment\nscript = \"scripts/a.sh\"\n\n\
             [heavy.suites.gamma]\nscript = \"scripts/g.sh\"\n",
            "[heavy.suites]\n# Suite comment\nalpha = { script = \"scripts/a.sh\" }\n\
             gamma = { script = \"scripts/g.sh\" }\n",
            "[heavy]\n# Suite comment\nsuites = { alpha = { script = \"scripts/a.sh\" }, \
             gamma = { script = \"scripts/g.sh\" } }\n",
        ] {
            let (rendered, config) = rename_and_reload(&format!("{projects}{suites}"));
            assert!(rendered.contains("# Suite comment"), "{rendered}");
            assert_eq!(
                config.heavy.suites.keys().collect::<Vec<_>>(),
                ["beta", "gamma"],
                "{rendered}"
            );
            assert_eq!(
                config.heavy.suites["beta"],
                std::path::Path::new("scripts/a.sh")
            );
        }
    }

    /// Finding A16: `pairs` written inline was skipped, so the edited config
    /// named an unknown project and the rename was refused.
    #[test]
    fn rename_project_updates_pairs_written_as_an_inline_table() {
        let (rendered, config) = rename_and_reload(
            "[projects.alpha]\npath = \"/tmp/alpha\"\n\n\
             [projects.gamma]\npath = \"/tmp/gamma\"\n\n\
             [activity]\npairs = { alpha = [\"gamma\"], gamma = [\"alpha\"] }\n\n\
             [mail]\npairs = { gamma = [\"alpha\"] }\n",
        );
        assert!(
            rendered.contains("pairs = { beta = [\"gamma\"], gamma = [\"beta\"] }"),
            "{rendered}"
        );
        assert!(
            rendered.contains("pairs = { gamma = [\"beta\"] }"),
            "{rendered}"
        );
        assert_eq!(config.activity_pairs["beta"], ["gamma"]);
        assert_eq!(config.activity_pairs["gamma"], ["beta"]);
        assert_eq!(config.mail_pairs["gamma"], ["beta"]);
    }

    #[test]
    fn rename_project_back_to_previous_name_drops_self_alias() {
        let raw = r#"
[projects.beta]
path = "/tmp/beta"
previous_names = ["alpha", "alpha-v0"]
"#;
        let mut doc: DocumentMut = raw.parse().unwrap();
        rename_project(&mut doc, "beta", "alpha", None).unwrap();
        let rendered = doc.to_string();
        assert!(rendered.contains("[projects.alpha]"));
        assert!(rendered.contains("previous_names = [\"alpha-v0\", \"beta\"]"));
    }
}
