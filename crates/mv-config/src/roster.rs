//! The two-tier `roster.toml` model: it replaces per-role chains, it
//! does not merge with them.
//!
//! `<project>/.multiverse/roster.toml` lives inside the project's own
//! repository and may name two tables, `[chains]` and `[lane_setup]`
//! (whose one key, `regenerable`, lists the gitignored paths the
//! project's `lane_setup` regenerates — the `worktrees --merge` gate
//! treats them like `target/`, never as unrescued work). Loading it
//! is stricter than loading the global config in two ways that matter:
//! an unknown top-level table is a **hard error**, not a warning
//! (spec-config.md §B, "unlike the global config's warn-only policy"),
//! and a role named here **replaces** that role's global chain
//! entirely rather than merging with it (spec-config.md §K, Q18).

use std::fs;
use std::path::Path;

use toml::Value;

use crate::error::ConfigError;
use crate::load::{self, Config};
use crate::roles::Role;

/// A project-local chain override. Every role named here replaces that
/// role's chain from the global config; a role not named here keeps
/// whatever the global config configured for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RosterOverride {
    pub chains: std::collections::BTreeMap<Role, Vec<String>>,
    /// `[lane_setup] regenerable`: gitignored paths this project's
    /// `lane_setup` regenerates (e.g. `prisma/generated/`), in the order
    /// written. Gitignore-shaped: a trailing `/` names a directory, a
    /// pattern with an inner or leading `/` is anchored at the repository
    /// root, one without matches at any depth, and `*`/`?` glob within a
    /// single path component. Empty when the table or key is absent.
    pub lane_setup_regenerable: Vec<String>,
}

/// Why one project is blocked while the rest of the fleet loads: its
/// roster still names a role by a retired key, so its real chains are
/// unknown until the file is migrated. Every other roster error still
/// refuses the whole config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedRoster {
    /// The first retired key found in the roster's `[chains]`.
    pub key: String,
    /// The full refusal, naming the roster file, the key and the migrator.
    pub error: ConfigError,
}

/// One project's roster as the config load sees it.
pub(crate) enum ProjectRoster {
    Absent,
    Loaded(RosterOverride),
    Blocked(BlockedRoster),
}

/// [`load_roster`] for the fleet config load: a retired role key blocks
/// the roster's own project instead of failing the load. The rest of the
/// file is still validated; an independent error (unknown table or role,
/// empty chain, unknown account, malformed TOML) still refuses the fleet.
pub(crate) fn load_project_roster(
    path: &Path,
    config: &Config,
    project_name: &str,
) -> Result<ProjectRoster, ConfigError> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(ProjectRoster::Absent),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProjectRoster::Absent),
        Err(e) => Err(ConfigError::at(
            path,
            format!("could not read roster.toml: {e}"),
        )),
        Ok(content) => {
            let parsed = parse_roster_content(&content, path)?;
            if let Some(key) = parsed.first_retired_key {
                validate_roster(config, project_name, &parsed.roster)?;
                Ok(ProjectRoster::Blocked(BlockedRoster {
                    key: key.clone(),
                    error: retired_key_error(path, &key),
                }))
            } else {
                Ok(ProjectRoster::Loaded(parsed.roster))
            }
        }
    }
}

/// A parsed roster plus the first retired `[chains]` key, if any. Other
/// errors have already been refused; the retired key is recorded so the
/// fleet load can downgrade it to a per-project block.
struct ParsedRoster {
    roster: RosterOverride,
    first_retired_key: Option<String>,
}

fn retired_key_error(path: &Path, key: &str) -> ConfigError {
    ConfigError::at(
        path,
        format!(
            "chains: {key:?} is a retired role key; run the config migrator \
             (`multiverse config migrate`) before adding new chains"
        ),
    )
}

/// Loads `<project>/.multiverse/roster.toml`, or `Ok(None)` if the
/// project has no local override at all — distinct from a present but
/// empty `[chains]` table, which parses to `Some` with an empty map.
///
/// A roster this process may not read is also `Ok(None)`: it cannot be
/// applied anyway, and a sandboxed Codex lane is denied every other
/// project's `.multiverse` while each config load reads every configured
/// project's roster (card `20261122-b-9b2612`). The cost is that a
/// mis-permissioned roster is ignored silently, for the Nexus too.
pub fn load_roster(path: &Path) -> Result<Option<RosterOverride>, ConfigError> {
    parse_readable_roster(fs::read_to_string(path), path)
}

/// [`parse_read_roster`], with a permission refusal also read as absent.
fn parse_readable_roster(
    read: std::io::Result<String>,
    path: &Path,
) -> Result<Option<RosterOverride>, ConfigError> {
    match read {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(None),
        read => parse_read_roster(read, path),
    }
}

/// Parses the outcome of reading `path`: only a missing file is `Ok(None)`.
fn parse_read_roster(
    read: std::io::Result<String>,
    path: &Path,
) -> Result<Option<RosterOverride>, ConfigError> {
    match read {
        Ok(content) => load_roster_str(&content, path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ConfigError::at(
            path,
            format!("could not read roster.toml: {e}"),
        )),
    }
}

/// `load_roster`'s parse core, given the file's contents directly.
pub fn load_roster_str(content: &str, path: &Path) -> Result<RosterOverride, ConfigError> {
    let parsed = parse_roster_content(content, path)?;
    if let Some(key) = parsed.first_retired_key {
        return Err(retired_key_error(path, &key));
    }
    Ok(parsed.roster)
}

/// Parses `content` and validates every current-role chain, unknown
/// table, and `[lane_setup]` entry. Retired keys are skipped rather than
/// returned immediately, so they cannot hide an independent error.
fn parse_roster_content(content: &str, path: &Path) -> Result<ParsedRoster, ConfigError> {
    let root: toml::value::Table = content
        .parse()
        .map_err(|e| ConfigError::at(path, format!("malformed TOML: {e}")))?;

    for key in root.keys() {
        if key != "chains" && key != "lane_setup" {
            return Err(ConfigError::at(
                path,
                format!(
                    "{key:?} is not permitted in roster.toml — only [chains] and [lane_setup] are"
                ),
            ));
        }
    }

    let mut chains = std::collections::BTreeMap::new();
    let mut first_retired_key = None;
    if let Some(chains_value) = root.get("chains") {
        let chains_table = chains_value
            .as_table()
            .ok_or_else(|| ConfigError::at(path, "chains must be a table"))?;
        for (key, list_value) in chains_table {
            if load::is_retired_role_key(key) {
                if first_retired_key.is_none() {
                    first_retired_key = Some(key.clone());
                }
                continue;
            }
            let role = Role::from_config_key(key)
                .map_err(|e| ConfigError::at(path, format!("chains: {e}")))?;
            let accounts = match list_value {
                Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            Value::String(s) => out.push(s.clone()),
                            other => {
                                return Err(ConfigError::at(
                                    path,
                                    format!(
                                    "chains.{key}: must be a list of strings, got {other:?} in it"
                                ),
                                ))
                            }
                        }
                    }
                    out
                }
                other => {
                    return Err(ConfigError::at(
                        path,
                        format!("chains.{key}: must be a list of strings, got {other:?}"),
                    ))
                }
            };
            if accounts.is_empty() {
                return Err(ConfigError::at(
                    path,
                    format!("chains.{key}: must not be an empty chain"),
                ));
            }
            chains.insert(role, accounts);
        }
    }

    let lane_setup_regenerable = match root.get("lane_setup") {
        Some(value) => parse_lane_setup(value, path)?,
        None => Vec::new(),
    };

    Ok(ParsedRoster {
        roster: RosterOverride {
            chains,
            lane_setup_regenerable,
        },
        first_retired_key,
    })
}

/// `[lane_setup]`'s one key, `regenerable` — a list of non-empty path
/// patterns, none with a `..` component or a control character. Any other
/// key in the table is a hard error, the same strictness as the file's
/// own top level.
fn parse_lane_setup(value: &Value, path: &Path) -> Result<Vec<String>, ConfigError> {
    let table = value
        .as_table()
        .ok_or_else(|| ConfigError::at(path, "lane_setup must be a table"))?;
    for key in table.keys() {
        if key != "regenerable" {
            return Err(ConfigError::at(
                path,
                format!("lane_setup: {key:?} is not permitted — only regenerable is"),
            ));
        }
    }
    let Some(list) = table.get("regenerable") else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = list else {
        return Err(ConfigError::at(
            path,
            format!("lane_setup.regenerable: must be a list of strings, got {list:?}"),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(pattern) = item else {
            return Err(ConfigError::at(
                path,
                format!("lane_setup.regenerable: must be a list of strings, got {item:?} in it"),
            ));
        };
        let bad = pattern.trim_matches('/').is_empty()
            || pattern.chars().any(char::is_control)
            || pattern.split('/').any(|component| component == "..");
        if bad {
            return Err(ConfigError::at(
                path,
                format!(
                    "lane_setup.regenerable: {pattern:?} must be a non-empty path pattern with \
                     no \"..\" component or control character"
                ),
            ));
        }
        out.push(pattern.clone());
    }
    Ok(out)
}

/// `<project_root>/.multiverse/roster.toml`'s `[lane_setup] regenerable`
/// list, or empty when the project has no roster file or the file names
/// no such list. A malformed or unreadable roster is an error, unlike
/// [`load_roster`]'s permission case: the merge gate must not silently
/// fall back to the defaults when the operator's own declaration failed
/// to load.
pub fn lane_setup_regenerable(project_root: &Path) -> Result<Vec<String>, ConfigError> {
    let path = project_root.join(".multiverse").join("roster.toml");
    Ok(parse_read_roster(fs::read_to_string(&path), &path)?
        .map(|roster| roster.lane_setup_regenerable)
        .unwrap_or_default())
}

/// Re-applies every chain rule that the global config enforces (known
/// account, account serves the role's kind, interactive-seat
/// restriction) to a loaded override, against `config`'s accounts and
/// roles.
pub fn validate_roster(
    config: &Config,
    project_name: &str,
    roster: &RosterOverride,
) -> Result<(), ConfigError> {
    for (role, accounts) in &roster.chains {
        let scope = format!(
            "{project_name}/.multiverse/roster.toml: chains.{}",
            role.config_key()
        );
        load::validate_chain_entry(config, &scope, *role, accounts)?;
    }
    Ok(())
}

/// The chain that actually applies to `role` in `project_name`: the
/// roster override if it names this role, otherwise the global
/// config's chain for the same role. `is_locally_overridden` tells a
/// caller (e.g. `multiverse check`) which one it got, so a human
/// debugging routing does not read only the global file and believe
/// it is the whole story.
pub fn effective_chain<'a>(
    config: &'a Config,
    project_name: &str,
    role: Role,
    roster: Option<&'a RosterOverride>,
) -> Option<&'a [String]> {
    if let Some(chain) = roster.and_then(|r| r.chains.get(&role)) {
        return Some(chain.as_slice());
    }
    config
        .projects
        .get(project_name)
        .and_then(|p| p.chains.get(&role))
        .map(Vec::as_slice)
}

/// Whether `role`'s chain for this project comes from the local
/// roster override rather than the global config.
pub fn is_locally_overridden(roster: Option<&RosterOverride>, role: Role) -> bool {
    roster.is_some_and(|r| r.chains.contains_key(&role))
}

/// A vendor that a project's `roster.toml` puts in a role's chain and the
/// `config.toml` chain it replaces has no seat of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorOutsideFleetChain {
    pub project: String,
    pub role: Role,
    /// The seats' `kind`. An account's own `vendor` defaults to its pool's
    /// prefix, and so to its name, which would tell two seats of one vendor
    /// apart.
    pub vendor: String,
    /// The roster chain's seats of that vendor, in chain order.
    pub seats: Vec<String>,
}

/// Every [`VendorOutsideFleetChain`], by project, role, then chain order.
/// The selector never leaves a role's chain, so a vendor the operator took
/// out of `config.toml` keeps getting that role's work in a project whose
/// roster still names it. Nothing is reported for a role the roster does not
/// name, or one `config.toml` gives no seats.
pub fn vendors_outside_fleet_chain(config: &Config) -> Vec<VendorOutsideFleetChain> {
    let vendor_of = |seat: &String| config.accounts.get(seat).map(|a| a.kind.as_str());
    let mut found: Vec<VendorOutsideFleetChain> = Vec::new();
    for (project, replaced) in &config.replaced_chains {
        for (role, fleet) in replaced {
            let first = found.len();
            for seat in &config.projects[project].chains[role] {
                let Some(vendor) = vendor_of(seat) else {
                    continue;
                };
                if fleet.iter().any(|other| vendor_of(other) == Some(vendor)) {
                    continue;
                }
                match found[first..].iter_mut().find(|f| f.vendor == vendor) {
                    Some(known) => known.seats.push(seat.clone()),
                    None => found.push(VendorOutsideFleetChain {
                        project: project.clone(),
                        role: *role,
                        vendor: vendor.to_owned(),
                        seats: vec![seat.clone()],
                    }),
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::load_config_str;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn config_with_two_accounts(project_root: &Path) -> Config {
        let content = format!(
            r#"
[accounts.claude-work]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"

[accounts.grok-work]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[roles.critic]
[roles.critic.models]
claude = "<<PLACEHOLDER: x>>"
grok = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
critic = ["claude-work"]
"#,
            path = project_root.display()
        );
        load_config_str(&content, &PathBuf::from("/tmp/config.toml")).unwrap()
    }

    #[test]
    fn missing_roster_file_is_none_not_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        assert_eq!(load_roster(&path).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_roster_file_is_none_not_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        fs::write(&path, "[chains]\ncritic = [\"grok-work\"]\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_to_string(&path).is_ok() {
            // Running as root: mode 000 does not stop the read.
            return;
        }
        assert_eq!(load_roster(&path).unwrap(), None);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// Finding A21: the merge and prune gates must refuse rather than use the
    /// built-in regenerable list when the declaration exists but is unreadable.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_roster_is_an_error_for_the_regenerable_list() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        assert!(lane_setup_regenerable(dir.path()).unwrap().is_empty());
        fs::create_dir(dir.path().join(".multiverse")).unwrap();
        let path = dir.path().join(".multiverse/roster.toml");
        fs::write(&path, "[lane_setup]\nregenerable = [\"gen/\"]\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_to_string(&path).is_ok() {
            // Running as root: mode 000 does not stop the read.
            return;
        }
        let error = lane_setup_regenerable(dir.path()).unwrap_err();
        assert!(
            error.to_string().contains("could not read roster.toml"),
            "{error}"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(lane_setup_regenerable(dir.path()).unwrap(), ["gen/"]);
    }

    /// Only a refused permission reads as absent. A roster another program
    /// holds open exists and applies, so skipping it would drop its chains.
    /// Fails if a sharing violation is read as a missing roster.
    #[cfg(windows)]
    #[test]
    fn windows_a_roster_in_use_is_an_error_not_none() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        fs::write(&path, "[chains]\ncritic = ['grok-work']\n").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let error = load_roster(&path).unwrap_err();
        assert!(
            error.to_string().contains("could not read roster.toml"),
            "{error}"
        );
        drop(held);
        assert!(load_roster(&path).unwrap().is_some());
    }

    /// Windows has no mode 000 to deny the read with, so the refusal itself is
    /// given. Fails if a refused permission is no longer read as absent.
    #[test]
    fn a_refused_permission_reads_as_an_absent_roster() {
        let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            parse_readable_roster(Err(refused), Path::new("roster.toml")).unwrap(),
            None
        );
    }

    /// Fails if an unreadable declaration allows regenerable-list defaults.
    /// Sharing denial tests this without relying on UAC or bypassable modes.
    #[cfg(windows)]
    #[test]
    fn windows_an_unreadable_regenerable_list_is_an_error() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join(".multiverse")).unwrap();
        let path = dir.path().join(".multiverse/roster.toml");
        fs::write(&path, "[lane_setup]\nregenerable = ['gen/']\n").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(fs::read_to_string(&path).is_err());
        let error = lane_setup_regenerable(dir.path()).unwrap_err();
        assert!(error.to_string().contains("could not read roster.toml"));
        drop(held);
        assert_eq!(lane_setup_regenerable(dir.path()).unwrap(), ["gen/"]);
    }

    #[test]
    fn roster_rejects_any_table_but_chains() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        let err = load_roster_str("[accounts.sneaky]\nkind = \"claude\"\n", &path).unwrap_err();
        assert!(err.message().contains("accounts"));
    }

    #[test]
    fn roster_overrides_replace_the_global_chain_entirely() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config = config_with_two_accounts(&project_root);

        let roster = load_roster_str(
            "[chains]\ncritic = [\"grok-work\"]\n",
            &dir.path().join("roster.toml"),
        )
        .unwrap();
        validate_roster(&config, "example", &roster).unwrap();

        let chain = effective_chain(&config, "example", Role::Critic, Some(&roster)).unwrap();
        assert_eq!(chain, ["grok-work"]);
        assert!(is_locally_overridden(Some(&roster), Role::Critic));
    }

    #[test]
    fn a_role_not_named_in_the_roster_keeps_the_global_chain() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config = config_with_two_accounts(&project_root);

        let roster = load_roster_str("[chains]\n", &dir.path().join("roster.toml")).unwrap();
        let chain = effective_chain(&config, "example", Role::Critic, Some(&roster)).unwrap();
        assert_eq!(chain, ["claude-work"]);
        assert!(!is_locally_overridden(Some(&roster), Role::Critic));
    }

    #[test]
    fn roster_reads_lane_setup_regenerable_alongside_chains() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        let roster = load_roster_str(
            "[chains]\n\n[lane_setup]\nregenerable = [\"prisma/generated/\", \"*.egg-info/\"]\n",
            &path,
        )
        .unwrap();
        assert!(roster.chains.is_empty());
        assert_eq!(
            roster.lane_setup_regenerable,
            ["prisma/generated/", "*.egg-info/"]
        );
    }

    #[test]
    fn lane_setup_regenerable_reads_the_project_roster_and_defaults_empty() {
        let dir = tempdir().unwrap();
        assert!(lane_setup_regenerable(dir.path()).unwrap().is_empty());
        fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        fs::write(
            dir.path().join(".multiverse/roster.toml"),
            "[lane_setup]\nregenerable = [\"gen/\"]\n",
        )
        .unwrap();
        assert_eq!(lane_setup_regenerable(dir.path()).unwrap(), ["gen/"]);
    }

    #[test]
    fn roster_rejects_a_bad_lane_setup_table() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        for (content, needle) in [
            ("[lane_setup]\ncommand = \"make\"\n", "command"),
            ("[lane_setup]\nregenerable = \"gen/\"\n", "list of strings"),
            ("[lane_setup]\nregenerable = [1]\n", "list of strings"),
            ("[lane_setup]\nregenerable = [\"\"]\n", "non-empty"),
            ("[lane_setup]\nregenerable = [\"/\"]\n", "non-empty"),
            ("[lane_setup]\nregenerable = [\"../up/\"]\n", "\"..\""),
            ("lane_setup = \"make\"\n", "must be a table"),
        ] {
            let err = load_roster_str(content, &path).unwrap_err();
            assert!(
                err.message().contains(needle),
                "{content}: {}",
                err.message()
            );
        }
    }

    #[test]
    fn roster_rejects_an_empty_chain() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        let err = load_roster_str("[chains]\ncritic = []\n", &path).unwrap_err();
        assert!(err.message().contains("empty"));
    }

    #[test]
    fn roster_rejects_a_retired_role_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("roster.toml");
        let err = load_roster_str("[chains]\nreviewer = [\"a\"]\n", &path).unwrap_err();
        assert!(err.message().contains("reviewer"));
        assert!(err.message().contains("migrator"));
        assert!(err.message().contains("multiverse config migrate"));
    }

    #[test]
    fn validate_roster_still_enforces_the_interactive_seat_restriction() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[accounts.human]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
command = "claude-interactive"
interactive = true

[roles.critic]
[roles.critic.models]
claude = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
"#,
            path = project_root.display()
        );
        let config = load_config_str(&content, &PathBuf::from("/tmp/config.toml")).unwrap();

        let roster = load_roster_str(
            "[chains]\ncritic = [\"human\"]\n",
            &dir.path().join("roster.toml"),
        )
        .unwrap();
        let err = validate_roster(&config, "example", &roster).unwrap_err();
        assert!(err.message().contains("lend_interactive_to_workers"));
    }
}
