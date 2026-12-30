//! The lane guard: wrappers for the service manager and `ssh`, the host rules they
//! enforce, the lane's Herdr proxy, and the shell startup hooks that put them on
//! `PATH`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mv_config::load::LaneRemote;
use mv_herdr::argv;
use mv_state::heavy_store::{self, ResolvedBuildHost};

use super::platform::{is_single_name, launch_state_dir, project_state_dirs, quote};
use super::{PreparedLaunch, RunnerError};

/// The lane guard directory's name below fleet state (card
/// `20261220-b-b69dd6`).
pub const LANE_GUARD_DIR: &str = "guard-bin";

/// Read-only Herdr forwarding wrapper, outside the lane's writable tree.
pub(super) const LANE_HERDR_FILE: &str = "herdr-proxy";

/// Exit status of every refused guard call: "found but not executable",
/// so a script can tell a refusal from a missing command (127).
pub const LANE_GUARD_REFUSED_EXIT: i32 = 126;

/// The real `launchctl` a guard wrapper hands read-only calls to.
pub const LAUNCHCTL_PATH: &str = "/bin/launchctl";

/// The default real `systemctl`; [`LaneGuardBinaries::for_host`] searches
/// further when it is absent.
pub const SYSTEMCTL_PATH: &str = "/usr/bin/systemctl";

/// `launchctl` subcommands a lane may still run: queries only.
pub const LAUNCHCTL_READ_ONLY: &[&str] = &[
    "print",
    "list",
    "print-disabled",
    "print-cache",
    "blame",
    "version",
    "help",
    "procinfo",
    "hostinfo",
];

/// `systemctl` verbs a lane may still run: queries only.
pub const SYSTEMCTL_READ_ONLY: &[&str] = &[
    "show",
    "status",
    "is-active",
    "is-enabled",
    "is-failed",
    "cat",
    "list-units",
    "list-unit-files",
    "list-timers",
    "help",
];

/// `systemctl` options that never take a separate value. systemctl's
/// option parser permutes, so a value-taking option given as two words
/// (`-p status stop x`) would hide the real verb from the wrapper; any
/// other option must be spelled `--name=value` or it is refused.
const SYSTEMCTL_GUARD_FLAGS: &[&str] = &[
    "--user",
    "--system",
    "--global",
    "--no-pager",
    "--no-legend",
    "--no-ask-password",
    "--quiet",
    "-q",
    "--all",
    "-a",
    "--full",
    "-l",
    "--plain",
    "--failed",
    "--value",
    "--recursive",
    "-r",
    "--show-types",
    "--reverse",
    "--after",
    "--before",
    "--with-dependencies",
];

/// The real binaries a lane guard's wrappers exec for allowed calls.
/// Written into each generated wrapper as an absolute path by the
/// generator, never read from a variable the lane controls; tests pass a
/// fake recorder here instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGuardBinaries {
    pub launchctl: PathBuf,
    pub systemctl: PathBuf,
}

impl LaneGuardBinaries {
    /// This host's binaries: [`LAUNCHCTL_PATH`], and the first executable
    /// `systemctl` among [`SYSTEMCTL_PATH`], `/bin/systemctl`, then the
    /// absolute `PATH` entries that are not a lane guard directory.
    /// Falls back to [`SYSTEMCTL_PATH`] so an allowed call on a host
    /// without systemd fails as "not found" rather than recursing.
    pub fn for_host(guard_dir: &Path) -> Self {
        Self {
            launchctl: PathBuf::from(LAUNCHCTL_PATH),
            systemctl: find_systemctl(guard_dir, std::env::var_os("PATH").as_deref()),
        }
    }
}

/// Every name a lane guard directory may wrap, with or without a build host.
const LANE_GUARD_WRAPPED: &[&str] = &["launchctl", "systemctl", "launchd", "ssh", "scp", "sftp"];

/// What the shell startup hooks compare with, fixed when they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGuardHooks {
    /// `PATH` entries that hold real programs: the guard goes directly in
    /// front of the first one, and behind whatever the caller put before it.
    pub program_dirs: Vec<PathBuf>,
    /// The Herdr that the lane's proxy starts, by each name it is known by.
    /// The hooks replace no other `HERDR_BIN_PATH`.
    pub herdr: Vec<PathBuf>,
}

impl LaneGuardHooks {
    /// The system directories and every absolute entry of `path` in which
    /// one of `LANE_GUARD_WRAPPED` is a real program, and `herdr` with the
    /// file a bare command name stands for in `path`.
    pub fn resolve(guard_dir: &Path, herdr: PathBuf, path: Option<&std::ffi::OsStr>) -> Self {
        let mut program_dirs: Vec<PathBuf> = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
            .map(PathBuf::from)
            .into();
        for name in LANE_GUARD_WRAPPED {
            for candidate in outside_lane_guards(guard_dir, path, name) {
                let Some(dir) = candidate.parent().filter(|_| is_real_program(&candidate)) else {
                    continue;
                };
                if !program_dirs.iter().any(|known| known == dir) {
                    program_dirs.push(dir.to_path_buf());
                }
            }
        }
        let found = herdr
            .to_str()
            .filter(|name| !name.contains('/'))
            .and_then(|name| {
                outside_lane_guards(guard_dir, path, name)
                    .find(|candidate| is_real_program(candidate))
            });
        Self {
            program_dirs,
            herdr: std::iter::once(herdr).chain(found).collect(),
        }
    }
}

fn is_lane_guard_dir(dir: &Path) -> bool {
    dir.file_name() == Some(LANE_GUARD_DIR.as_ref())
        && dir
            .components()
            .any(|c| c.as_os_str() == ".multiverse" || c.as_os_str() == "lane-guard")
}

fn find_systemctl(guard_dir: &Path, path: Option<&std::ffi::OsStr>) -> PathBuf {
    let fixed = [
        PathBuf::from(SYSTEMCTL_PATH),
        PathBuf::from("/bin/systemctl"),
    ];
    fixed
        .into_iter()
        .chain(outside_lane_guards(guard_dir, path, "systemctl"))
        .find(|candidate| is_real_program(candidate))
        .unwrap_or_else(|| PathBuf::from(SYSTEMCTL_PATH))
}

/// `name` in each absolute `path` entry that is not a lane guard directory.
fn outside_lane_guards<'a>(
    guard_dir: &'a Path,
    path: Option<&'a std::ffi::OsStr>,
    name: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(move |dir| dir.is_absolute() && dir != guard_dir && !is_lane_guard_dir(dir))
        .map(move |dir| dir.join(name))
}

/// Whether `candidate` is an executable file and not a lane guard's wrapper.
/// Windows files have no mode that says so: there any file counts.
fn is_real_program(candidate: &Path) -> bool {
    let executable = fs::metadata(candidate).is_ok_and(|meta| {
        #[cfg(unix)]
        let runs = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
        #[cfg(windows)]
        let runs = true;
        meta.is_file() && runs
    });
    let guarded = fs::canonicalize(candidate)
        .ok()
        .and_then(|real| real.parent().map(is_lane_guard_dir))
        .unwrap_or(true);
    executable && !guarded
}

/// Shared head of every guard wrapper: shebang, provenance, and the
/// `refuse` function that exits [`LANE_GUARD_REFUSED_EXIT`] without
/// running anything.
fn lane_guard_head(tool: &str, real: Option<&Path>) -> String {
    let real = real
        .map(|path| format!("real={}\n", quote(&path.to_string_lossy())))
        .unwrap_or_default();
    format!(
        "#!/bin/sh\n\
         # Generated by multiverse dispatch (lane guard); rewritten on every launch.\n\
         # A multiverse lane never changes the service manager: only read-only\n\
         # {tool} calls reach the real binary, and everything else exits \
         {LANE_GUARD_REFUSED_EXIT}.\n\
         {real}\
         refuse() {{\n\
         \x20 printf 'multiverse: %s refused in a multiverse lane (%s)\\n' \"{tool} $1\" \"$2\" >&2\n\
         \x20 exit {LANE_GUARD_REFUSED_EXIT}\n\
         }}\n\
         [ \"$#\" -gt 0 ] || refuse '' 'no subcommand'\n"
    )
}

/// The `launchctl` wrapper: [`LAUNCHCTL_READ_ONLY`] subcommands exec
/// `real` with argv intact. Anything else — a state-changing or unknown
/// subcommand, no subcommand, an empty argument, or an argument ending in
/// `/` (a domain-only target such as `gui/501/` from an empty variable) —
/// is refused.
pub fn launchctl_guard_script(real: &Path) -> String {
    format!(
        "{head}sub=$1\n\
         for arg in \"$@\"; do\n\
         \x20 case $arg in\n\
         \x20   '') refuse \"$sub\" 'empty argument' ;;\n\
         \x20   */) refuse \"$sub\" \"domain-only target $arg\" ;;\n\
         \x20 esac\n\
         done\n\
         case $sub in\n\
         \x20 {allowed}) exec \"$real\" \"$@\" ;;\n\
         esac\n\
         refuse \"$sub\" 'not a read-only subcommand'\n",
        head = lane_guard_head("launchctl", Some(real)),
        allowed = LAUNCHCTL_READ_ONLY.join("|"),
    )
}

/// The `systemctl` wrapper: the verb is the first non-option argument,
/// and only [`SYSTEMCTL_READ_ONLY`] verbs exec `real`. Refused like
/// [`launchctl_guard_script`], plus any option that is neither a known
/// no-value flag nor spelled `--name=value`.
pub fn systemctl_guard_script(real: &Path) -> String {
    format!(
        "{head}verb=\n\
         for arg in \"$@\"; do\n\
         \x20 case $arg in\n\
         \x20   '') refuse \"$verb\" 'empty argument' ;;\n\
         \x20   */) refuse \"$verb\" \"domain-only target $arg\" ;;\n\
         \x20   --*=*) ;;\n\
         \x20   {flags}) ;;\n\
         \x20   -*) refuse \"$verb\" \"option $arg is not read-only; spell a value as --name=value\" ;;\n\
         \x20   *) [ -n \"$verb\" ] || verb=$arg ;;\n\
         \x20 esac\n\
         done\n\
         [ -n \"$verb\" ] || refuse '' 'no subcommand'\n\
         case $verb in\n\
         \x20 {allowed}) exec \"$real\" \"$@\" ;;\n\
         esac\n\
         refuse \"$verb\" 'not a read-only subcommand'\n",
        head = lane_guard_head("systemctl", Some(real)),
        flags = SYSTEMCTL_GUARD_FLAGS.join("|"),
        allowed = SYSTEMCTL_READ_ONLY.join("|"),
    )
}

/// The `launchd` wrapper: `/sbin/launchd` is the one other launchd tool
/// reachable by name, and a lane has no reason to run it at all.
pub fn launchd_guard_script() -> String {
    format!(
        "{}refuse \"$1\" 'launchd is never run from a lane'\n",
        lane_guard_head("launchd", None)
    )
}

/// Every wrapper a lane guard directory holds, by file name.
pub fn lane_guard_scripts(binaries: &LaneGuardBinaries) -> [(&'static str, String); 3] {
    [
        ("launchctl", launchctl_guard_script(&binaries.launchctl)),
        ("systemctl", systemctl_guard_script(&binaries.systemctl)),
        ("launchd", launchd_guard_script()),
    ]
}

/// Write files into the guard directory through no-follow directory
/// descriptors, creating the directory. On Windows nothing is written: the
/// guard is POSIX shell, and an empty one would guard nothing.
pub(super) fn write_guard_files(
    dir: &Path,
    files: &[(&str, &[u8], u32)],
) -> Result<(), RunnerError> {
    #[cfg(unix)]
    {
        mv_core::atomic::write_atomic_files_nofollow(dir, files)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = (dir, files);
        Err(RunnerError::Refused(
            "the lane guard is POSIX shell and not supported on Windows yet (card \
             20261229-b-ca0f0b); nothing was written"
                .into(),
        ))
    }
}

/// (Re)writes the fleet-state guard directory (`0700`), `0755` wrappers,
/// and `0600` startup files through no-follow directory descriptors. Refuses symlinked or
/// replaced components rather than redirecting dispatch's writes.
pub fn write_lane_guard(
    dir: &Path,
    binaries: &LaneGuardBinaries,
    hooks: &LaneGuardHooks,
) -> Result<(), RunnerError> {
    let mut scripts: Vec<_> = lane_guard_scripts(binaries)
        .into_iter()
        .map(|(name, script)| (name, script, 0o755))
        .collect();
    scripts.extend(lane_guard_startup_scripts(dir, hooks));
    let files: Vec<_> = scripts
        .iter()
        .map(|(name, script, mode)| (*name, script.as_bytes(), *mode))
        .collect();
    write_guard_files(dir, &files)
}

/// Exit status of a refused connection to the build host or a production host.
pub const BUILD_HOST_REFUSED_EXIT: i32 = 2;

/// How long one launch waits for each local `ssh -G <host>`.
const BUILD_HOST_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// `[heavy] build_host` and the `lane_remote` setting of the lane's project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHostRule {
    pub alias: String,
    pub policy: LaneRemote,
}

/// The build host as the `ssh` wrapper compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHostGuard {
    pub rule: BuildHostRule,
    /// What `ssh -G <alias>` printed.
    pub resolved: ResolvedBuildHost,
}

/// The `production_hosts` of every configured project, and the ones that
/// this lane was dispatched with `--allow-production-host` for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductionHostRule {
    pub hosts: Vec<String>,
    pub allowed: Vec<String>,
}

/// A production host as the `ssh` wrapper compares it, on every port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductionHost {
    /// As listed, and as the refusal names it.
    pub name: String,
    /// What `ssh -G <name>` printed, unless an allowed host has that one too.
    pub hostname: Option<String>,
}

/// Everything the `ssh`, `scp` and `sftp` wrappers need, fixed when the guard
/// is written: a wrapper never searches `PATH` and never reads the
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshGuard {
    pub build_host: Option<BuildHostGuard>,
    pub production: Vec<ProductionHost>,
    pub ssh: PathBuf,
    pub scp: PathBuf,
    pub sftp: PathBuf,
}

impl SshGuard {
    /// Find the real programs in `path` outside every lane guard, falling
    /// back to `/usr/bin`, and resolve each host with one local `ssh -G`,
    /// which never connects. If that fails, the wrappers compare with the
    /// name itself, a build host on port 22, and a warning says why.
    pub fn resolve(
        guard_dir: &Path,
        build_host: Option<BuildHostRule>,
        production: &ProductionHostRule,
        path: Option<&std::ffi::OsStr>,
    ) -> (Self, Vec<String>) {
        let find = |name: &str| {
            let default = Path::new("/usr/bin").join(name);
            outside_lane_guards(guard_dir, path, name)
                .find(|candidate| is_real_program(candidate))
                .unwrap_or(default)
        };
        let ssh = find("ssh");
        let mut warnings = Vec::new();
        let mut resolve = |setting: &str, name: &str| {
            resolve_build_host(&ssh, name).unwrap_or_else(|error| {
                warnings.push(format!(
                    "could not resolve {setting} {name:?}: {error}; this lane's ssh wrapper \
                     knows the host only by that name"
                ));
                ResolvedBuildHost {
                    hostname: name.to_ascii_lowercase(),
                    port: 22,
                }
            })
        };
        let build_host = build_host.map(|rule| BuildHostGuard {
            resolved: resolve("[heavy] build_host", &rule.alias),
            rule,
        });
        let resolved = production
            .hosts
            .iter()
            .map(|name| (name, resolve("production host", name).hostname))
            .collect();
        let guard = Self {
            build_host,
            production: refused_production_hosts(resolved, &production.allowed),
            scp: find("scp"),
            sftp: find("sftp"),
            ssh,
        };
        (guard, warnings)
    }
}

/// The hosts a lane may not reach. An allowed host is reachable by its name
/// and its address, also when the address is listed as well; another name
/// for it stays refused as a name, because it was not the one allowed.
fn refused_production_hosts(
    resolved: Vec<(&String, String)>,
    allowed: &[String],
) -> Vec<ProductionHost> {
    let open: Vec<String> = resolved
        .iter()
        .filter(|(name, _)| allowed.contains(name))
        .map(|(_, hostname)| hostname.clone())
        .collect();
    let is_open = |host: &str| open.iter().any(|known| known.eq_ignore_ascii_case(host));
    resolved
        .into_iter()
        .filter(|(name, _)| !allowed.contains(name) && !is_open(name))
        .map(|(name, hostname)| ProductionHost {
            name: name.clone(),
            hostname: (!is_open(&hostname)).then_some(hostname),
        })
        .collect()
}

fn resolve_build_host(ssh: &Path, alias: &str) -> Result<ResolvedBuildHost, String> {
    let output = mv_core::proc::run_bounded(
        std::process::Command::new(ssh).args(["-G", alias]),
        None,
        mv_core::proc::Limits::within(BUILD_HOST_RESOLVE_TIMEOUT),
    )
    .map_err(|error| format!("{}: {error}", ssh.display()))?;
    match output.status {
        None => Err("ssh -G timed out".into()),
        Some(status) if !status.success() => Err(format!("ssh -G: {status}")),
        Some(_) => heavy_store::parse_ssh_g(&String::from_utf8_lossy(&output.stdout)),
    }
}

/// Shared head of the `ssh`, `scp` and `sftp` wrappers. The variables carry a
/// prefix because assigning to a name the lane exported would change what the
/// real program inherits.
fn ssh_guard_head(real: &Path) -> String {
    format!(
        r#"#!/bin/sh
# Generated by multiverse dispatch (lane guard); rewritten on every launch.
# Refuses production_hosts and applies [heavy] lane_remote to connections to
# the build host. This stops accidents; it is not a security boundary.
mv_real={}
if [ ! -f "$mv_real" ] || [ ! -x "$mv_real" ]; then
  printf 'multiverse: the real program is missing: %s\n' "$mv_real" >&2
  exit 127
fi
"#,
        quote(&real.to_string_lossy())
    )
}

/// The `ssh` wrapper's look at where the call goes. It execs the real `ssh`
/// for a call that connects to nothing.
///
/// `ssh` accepts options after the host too, so the search for the caller's
/// own `-G` reads them twice, as `ssh` does. `-V` and `-Q` need no search:
/// with them, the added `-G` prints no `hostname`.
const SSH_GUARD_LOOK: &str = r#"mv_nl='
'
# -G prints the settings ssh would use and never connects.
mv_found=$("$mv_real" -G "$@" </dev/null 2>/dev/null) || exec "$mv_real" "$@"
mv_found=$mv_nl$mv_found$mv_nl
case $mv_found in *"${mv_nl}hostname "*) ;; *) exec "$mv_real" "$@" ;; esac
mv_has() {
  case $mv_found in *"$mv_nl$1$mv_nl"*) return 0 ;; esac
  return 1
}
# Whether "$1" accepts one of the hosts on the way. -G lists them as written.
mv_jumps_through() {
  case $mv_found in *"${mv_nl}proxyjump "*) ;; *) return 1 ;; esac
  mv_jumps=${mv_found#*"${mv_nl}proxyjump "}
  mv_jumps=${mv_jumps%%"$mv_nl"*},
  while [ -n "$mv_jumps" ]; do
    mv_jump=${mv_jumps%%,*}
    mv_jumps=${mv_jumps#*,}
    mv_jump=${mv_jump#ssh://}
    mv_jump=${mv_jump##*@}
    if "$1" "$mv_jump"; then return 0; fi
  done
  return 1
}
mv_options=:1246ab:c:e:fgi:kl:m:no:p:qstvxAB:CD:E:F:GI:J:KL:MNO:P:Q:R:S:TVw:W:XYy
mv_prints_config() {
  for _ in 1 2; do
    OPTIND=1
    while getopts "$mv_options" mv_option; do
      [ "$mv_option" != G ] || return 0
    done
    shift "$((OPTIND - 1))"
    [ "$#" -gt 0 ] || return 1
    shift
  done
  return 1
}
if mv_prints_config "$@"; then exec "$mv_real" "$@"; fi
"#;

/// The `ssh` wrapper's test for a production host: by the host name that `-G`
/// prints, by the destination as written, and by each jump, on every port. It
/// comes before the build host's and before what `heavy run` allowed.
const PRODUCTION_GUARD_BODY: &str = r#"mv_meets_production() {
  mv_line=${mv_found#*"${mv_nl}hostname "}
  if mv_is_production "${mv_line%%"$mv_nl"*}"; then return 0; fi
  if mv_jumps_through mv_is_production; then return 0; fi
  OPTIND=1
  while getopts "$mv_options" mv_option; do :; done
  shift "$((OPTIND - 1))"
  mv_is_production "${1-}"
}
"#;

const BUILD_HOST_GUARD_BODY: &str = r#"mv_is_build_jump() {
  case $1 in
    "$mv_alias" | "$mv_alias:$mv_port") return 0 ;;
    "$mv_host" | "$mv_host:$mv_port") return 0 ;;
    "[$mv_host]" | "[$mv_host]:$mv_port") return 0 ;;
  esac
  return 1
}
mv_is_build_host() {
  if mv_has "hostname $mv_host" && mv_has "port $mv_port"; then return 0; fi
  mv_jumps_through mv_is_build_jump
}
if ! mv_is_build_host; then exec "$mv_real" "$@"; fi
"#;

/// `multiverse heavy run` has already applied `lane_remote` to what it starts.
const HEAVY_RUN_PASSES: &str = "[ -z \"${MULTIVERSE_HEAVY_HOST-}\" ] || exec \"$mv_real\" \"$@\"\n";

/// A `case` pattern for `host` in any letter case, also with the dot that may
/// end a full name.
fn host_pattern(host: &str) -> String {
    let mut pattern = String::new();
    for c in host.strip_suffix('.').unwrap_or(host).chars() {
        if c.is_ascii_alphabetic() {
            let (lower, upper) = (c.to_ascii_lowercase(), c.to_ascii_uppercase());
            pattern.push_str(&format!("[{lower}{upper}]"));
        } else {
            pattern.push_str(&quote(&c.to_string()));
        }
    }
    format!("{pattern}|{pattern}.")
}

/// The production host part of the `ssh` wrapper: refuse, or fall through.
fn production_guard(hosts: &[ProductionHost]) -> String {
    let cases: String = hosts
        .iter()
        .map(|host| {
            let patterns: Vec<_> = std::iter::once(&host.name)
                .chain(&host.hostname)
                .map(|name| host_pattern(name))
                .collect();
            let (pattern, name) = (patterns.join("|"), quote(&host.name));
            format!("    {pattern}) mv_name={name} ;;\n")
        })
        .collect();
    format!(
        r#"# Sets mv_name when "$1", [ssh://][user@]host[:port], is a production host.
mv_is_production() {{
  mv_at=${{1#ssh://}}
  mv_at=${{mv_at##*@}}
  mv_at=${{mv_at%%/*}}
  case $mv_at in
    "["*)
      mv_at=${{mv_at#"["}}
      mv_at=${{mv_at%%"]"*}}
      ;;
    *:*:*) ;;
    *) mv_at=${{mv_at%%:*}} ;;
  esac
  case $mv_at in
{cases}    *) return 1 ;;
  esac
}}
{PRODUCTION_GUARD_BODY}if mv_meets_production "$@"; then
  printf 'multiverse: task "%s": production_hosts forbids ssh to the production host "%s" from a dispatched lane; only a dispatch with --allow-production-host %s allows it; nothing was sent\n' "${{MULTIVERSE_TASK_ID-}}" "$mv_name" "$mv_name" >&2
  exit {BUILD_HOST_REFUSED_EXIT}
fi
"#
    )
}

/// The build host part of the `ssh` wrapper: exec the real `ssh`, after one
/// warning if the call goes to the build host, or refuse. The user is not
/// compared, since `build_host` cannot name one.
fn build_host_guard(guard: &BuildHostGuard) -> String {
    let verdict = match guard.rule.policy {
        LaneRemote::Refuse => format!(
            r#"printf 'multiverse: task "%s": lane_remote = "refuse" forbids ssh to the build host from a dispatched lane; list the remote check as owed in result.md for the Nexus; nothing was sent\n' "${{MULTIVERSE_TASK_ID-}}" >&2
exit {BUILD_HOST_REFUSED_EXIT}
"#
        ),
        LaneRemote::Allow => r#"printf 'multiverse: warning: task "%s" is connecting to the build host with lane_remote = "allow"\n' "${MULTIVERSE_TASK_ID-}" >&2
exec "$mv_real" "$@"
"#
        .to_owned(),
    };
    format!(
        "mv_alias={alias}\nmv_host={host}\nmv_port={port}\n{BUILD_HOST_GUARD_BODY}{verdict}",
        alias = quote(&guard.rule.alias),
        host = quote(&guard.resolved.hostname),
        port = guard.resolved.port,
    )
}

/// The `ssh` wrapper: compares what the real `ssh -G` prints for the caller's
/// arguments with the resolved hosts. Everything it does not refuse execs the
/// real `ssh` with the caller's arguments.
fn ssh_guard_script(guard: &SshGuard) -> String {
    let mut script = ssh_guard_head(&guard.ssh);
    if guard.production.is_empty() {
        script.push_str(HEAVY_RUN_PASSES);
        script.push_str(SSH_GUARD_LOOK);
    } else {
        script.push_str(SSH_GUARD_LOOK);
        script.push_str(&production_guard(&guard.production));
        script.push_str(HEAVY_RUN_PASSES);
    }
    script.push_str(&match &guard.build_host {
        Some(build_host) => build_host_guard(build_host),
        None => "exec \"$mv_real\" \"$@\"\n".to_owned(),
    });
    script
}

/// The `scp` or `sftp` wrapper: both have `/usr/bin/ssh` built in, so name
/// the `ssh` wrapper instead. The last `-S` wins, so the caller's own one
/// still applies.
fn ssh_client_guard_script(real: &Path, ssh_wrapper: &Path) -> String {
    format!(
        "{}exec \"$mv_real\" -S {} \"$@\"\n",
        ssh_guard_head(real),
        quote(&ssh_wrapper.to_string_lossy())
    )
}

/// The `ssh`, `scp` and `sftp` wrappers of the guard directory `dir`.
pub fn ssh_guard_scripts(dir: &Path, guard: &SshGuard) -> [(&'static str, String); 3] {
    let ssh_wrapper = dir.join("ssh");
    [
        ("ssh", ssh_guard_script(guard)),
        ("scp", ssh_client_guard_script(&guard.scp, &ssh_wrapper)),
        ("sftp", ssh_client_guard_script(&guard.sftp, &ssh_wrapper)),
    ]
}

/// (Re)writes the `ssh`, `scp` and `sftp` wrappers into the guard directory
/// `dir`, `0555` and through the same no-follow writer as the lane's Herdr
/// proxy.
pub fn write_ssh_guard(dir: &Path, guard: &SshGuard) -> Result<(), RunnerError> {
    let scripts = ssh_guard_scripts(dir, guard);
    let files: Vec<_> = scripts
        .iter()
        .map(|(name, script)| (*name, script.as_bytes(), 0o555))
        .collect();
    write_guard_files(dir, &files)
}

/// Bind the guard to dispatch's resolved fleet state, never ambient config.
/// The project key is a stable encoding of the absolute root, split into
/// components so even long paths fit filesystem component limits.
pub(super) fn lane_guard_dir(launch: &PreparedLaunch) -> Result<PathBuf, RunnerError> {
    let state = launch_state_dir(launch)?;
    Ok(lane_guard_task_dir(&state, &launch.project_root, &launch.task_id)?.join(LANE_GUARD_DIR))
}

/// The task's fleet-state guard directory, shared by installation and cleanup.
/// Resolve only the trusted state prefix; guard components remain no-follow.
/// Project key components retain dispatch's stable hex encoding.
pub fn lane_guard_task_dir(state: &Path, project: &Path, task: &str) -> std::io::Result<PathBuf> {
    lane_guard_paths(state, project, task).map(|(_, dir)| dir)
}

/// Return the guard root and task directory from one canonical state lookup.
fn lane_guard_paths(
    state: &Path,
    project: &Path,
    task: &str,
) -> std::io::Result<(PathBuf, PathBuf)> {
    if !is_single_name(task) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid lane guard path",
        ));
    }
    let (root, tasks) = project_state_dirs("lane guard", state, project)?;
    Ok((root, tasks.join(task)))
}

/// Remove only a removed lane's task guard and its empty project parents.
/// Missing guards are harmless; symlinks at or below the guard root are refused.
pub fn remove_lane_guard(state: &Path, project: &Path, task: &str) -> std::io::Result<bool> {
    let (root, dir) = lane_guard_paths(state, project, task)?;
    mv_core::atomic::remove_dir_tree_nofollow(&dir, &root)
}

/// Install accidental-call protection outside the lane worktree. Both launch
/// routes prepend this directory to the environment supplied to the vendor.
pub(super) fn install_lane_guard(launch: &PreparedLaunch) -> Result<PathBuf, RunnerError> {
    let dir = lane_guard_dir(launch)?;
    let path = std::env::var_os("PATH");
    let hooks = LaneGuardHooks::resolve(&dir, lane_herdr_binary(launch)?, path.as_deref());
    write_lane_guard(&dir, &LaneGuardBinaries::for_host(&dir), &hooks)?;
    Ok(dir)
}

/// The Herdr command the lane's proxy starts.
fn lane_herdr_binary(launch: &PreparedLaunch) -> std::io::Result<PathBuf> {
    let binary = launch
        .environment
        .iter()
        .find(|(key, _)| key == "HERDR_BIN_PATH")
        .map(|(_, value)| value.clone())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(argv::herdr_binary);
    // A relative executable path was relative to dispatch's cwd, not the
    // lane's. Bare command names keep the usual PATH lookup; the proxy has
    // a different name, so prepending the guard cannot recurse into it.
    if !Path::new(&binary).is_absolute() && binary.contains('/') {
        Ok(std::env::current_dir()?.join(binary))
    } else {
        Ok(PathBuf::from(binary))
    }
}

/// Keep lane-side CLI calls working without exposing the original Herdr path
/// as a writable test-stub destination. The fleet-state guard is read-only in
/// the lane sandbox; mode 0555 also refuses an ordinary same-user redirect.
pub(super) fn write_lane_herdr_proxy(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    let guard = lane_guard_dir(launch)?;
    let cwd = fs::canonicalize(&launch.cwd)?;
    // A shared-checkout reader has no lane worktree. Its fleet state can
    // live below the project root without being inside a writable lane.
    if cwd != fs::canonicalize(&launch.project_root)? && guard.starts_with(&cwd) {
        return Err(RunnerError::Refused(
            "lane Herdr wrapper must be outside the worktree".into(),
        ));
    }
    let binary = lane_herdr_binary(launch)?;
    let script = format!(
        "#!/bin/sh\nexec {} \"$@\"\n",
        quote(&binary.to_string_lossy())
    );
    write_guard_files(&guard, &[(LANE_HERDR_FILE, script.as_bytes(), 0o555)])
}

/// The shell words that put `guard` first on `PATH` and export it, unless it
/// already is. An empty or unset `PATH` gains no trailing `:`, which would
/// otherwise add the current directory to the search.
pub fn lane_guard_path_line(guard: &Path) -> String {
    let guard = quote(&guard.to_string_lossy());
    format!(
        "case ${{PATH-}} in {guard}|{guard}:*) ;; *) PATH={guard}\"${{PATH:+:$PATH}}\" ;; esac; \
         export PATH"
    )
}

/// Move the guard directly in front of the first entry of `PATH` that holds
/// real programs. What stands before that entry keeps its place, so a fake
/// `ssh` that a test put first is still the one that runs. Without such an
/// entry `PATH` stays as it is: whoever set it chose it.
///
/// Every shell sources this, so it starts no program and no subshell, and
/// neither word splitting nor globbing touches an entry.
fn lane_guard_path_hook(guard: &Path, program_dirs: &[PathBuf]) -> String {
    let pattern = |dir: &Path| {
        let dir = dir.to_string_lossy();
        format!("{}|{}", quote(&dir), quote(&format!("{dir}/")))
    };
    let programs: Vec<_> = program_dirs.iter().map(|dir| pattern(dir)).collect();
    format!(
        r#"mv_lane_rest=${{PATH:+"${{PATH}}:"}}
mv_lane_path=
mv_lane_found=
while [ -n "$mv_lane_rest" ]; do
  mv_lane_dir=${{mv_lane_rest%%:*}}
  mv_lane_rest=${{mv_lane_rest#*:}}
  case $mv_lane_dir in
    {guard}) continue ;;
    {programs})
      if [ -z "$mv_lane_found" ]; then
        mv_lane_path=${{mv_lane_path}}{place}:
        mv_lane_found=1
      fi ;;
  esac
  mv_lane_path=${{mv_lane_path}}${{mv_lane_dir}}:
done
if [ -n "$mv_lane_found" ]; then
  PATH=${{mv_lane_path%:}}
  export PATH
fi
unset mv_lane_rest mv_lane_path mv_lane_found mv_lane_dir
"#,
        guard = pattern(guard),
        programs = programs.join("|"),
        place = quote(&guard.to_string_lossy()),
    )
}

/// Bind `HERDR_BIN_PATH` to the lane's proxy when it is unset or empty, or
/// when a user's startup file exported the real Herdr again. Any other value
/// is somebody's own choice, such as a test's fake.
fn lane_guard_herdr_hook(proxy: &str, herdr: &[PathBuf]) -> String {
    let mut test = "[ -z \"${HERDR_BIN_PATH-}\" ]".to_owned();
    for binary in herdr {
        let quoted = quote(&binary.to_string_lossy());
        test.push_str(&format!(" || [ \"$HERDR_BIN_PATH\" = {quoted} ]"));
        if binary.is_absolute() {
            test.push_str(&format!(" || [ \"$HERDR_BIN_PATH\" -ef {quoted} ]"));
        }
    }
    format!("if {test}; then\n{proxy}\nfi\n")
}

/// Source one short setup path on both launch routes, keeping the native
/// pane line below Herdr's terminal limit even for long fleet-state paths.
pub(super) fn lane_guard_setup_line(guard: &Path) -> String {
    format!(". {}", quote(&guard.join("lane-env.sh").to_string_lossy()))
}

/// Reapply PATH after system and user startup files. Keep the user's original
/// startup directory/hook for chaining, including when setup is sourced again.
/// Noninteractive sh ignores ENV, and interactive bash ignores BASH_ENV.
///
/// `MULTIVERSE_LANE_ZDOTDIR` stays unset while the user has no `ZDOTDIR`, and
/// unexported while theirs is: a child then reads its own `HOME`, which a
/// test may have replaced. `eval` hides zsh's `${(t)...}` from other shells.
fn lane_guard_startup_scripts(
    guard: &Path,
    hooks: &LaneGuardHooks,
) -> Vec<(&'static str, String, u32)> {
    let directory = quote(&guard.to_string_lossy());
    let bash_env = quote(&guard.join("bash-env.sh").to_string_lossy());
    let proxy = format!(
        "HERDR_BIN_PATH={}\nexport HERDR_BIN_PATH",
        quote(&guard.join(LANE_HERDR_FILE).to_string_lossy())
    );
    let first = lane_guard_path_line(guard);
    let herdr = lane_guard_herdr_hook(&proxy, &hooks.herdr);
    let path = lane_guard_path_hook(guard, &hooks.program_dirs);
    let mut scripts = vec![
        (
            "lane-env.sh",
            format!(
                r#"if [ "${{ZDOTDIR-}}" != {directory} ]; then
  unset MULTIVERSE_LANE_ZDOTDIR
  if [ -n "${{ZDOTDIR+set}}" ]; then
    MULTIVERSE_LANE_ZDOTDIR=$ZDOTDIR
    export MULTIVERSE_LANE_ZDOTDIR
    if [ -n "${{ZSH_VERSION-}}" ]; then
      eval 'case ${{(t)ZDOTDIR}} in *export*) ;; *) unset MULTIVERSE_LANE_ZDOTDIR ;; esac'
    fi
  fi
fi
if [ "${{BASH_ENV-}}" != {bash_env} ]; then
  MULTIVERSE_LANE_BASH_ENV=${{BASH_ENV-}}
fi
ZDOTDIR={directory}
BASH_ENV={bash_env}
export MULTIVERSE_LANE_BASH_ENV ZDOTDIR BASH_ENV
{proxy}
{first}
"#
            ),
            0o600,
        ),
        (
            "bash-env.sh",
            format!(
                r#"if [ -n "${{MULTIVERSE_LANE_BASH_ENV-}}" ] &&
  [ "$MULTIVERSE_LANE_BASH_ENV" != {bash_env} ] &&
  [ -r "$MULTIVERSE_LANE_BASH_ENV" ]; then
  . "$MULTIVERSE_LANE_BASH_ENV" || :
fi
BASH_ENV={bash_env}
export BASH_ENV
{herdr}{path}"#
            ),
            0o600,
        ),
    ];
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        // macOS /etc/zshrc chooses history while ZDOTDIR still names the guard.
        // Its earlier .zkbd lookup also sees the guard, but only reads a rare cache.
        let history = if name == ".zshrc" {
            format!(
                r#"if [ "${{HISTFILE-}}" = {directory}/.zsh_history ]; then
  HISTFILE=${{ZDOTDIR-$HOME}}/.zsh_history
fi
"#
            )
        } else {
            String::new()
        };
        scripts.push((
            name,
            format!(
                r#"unset ZDOTDIR
if [ -n "${{MULTIVERSE_LANE_ZDOTDIR+set}}" ]; then
  ZDOTDIR=$MULTIVERSE_LANE_ZDOTDIR
  eval 'case ${{(t)MULTIVERSE_LANE_ZDOTDIR}} in *export*) export ZDOTDIR ;; esac'
fi
{history}if [ "${{ZDOTDIR-$HOME}}" != {directory} ] && [ -r "${{ZDOTDIR-$HOME}}/{name}" ]; then
  . "${{ZDOTDIR-$HOME}}/{name}" || :
fi
unset MULTIVERSE_LANE_ZDOTDIR
if [ -n "${{ZDOTDIR+set}}" ]; then
  MULTIVERSE_LANE_ZDOTDIR=$ZDOTDIR
  eval 'case ${{(t)ZDOTDIR}} in *export*) export MULTIVERSE_LANE_ZDOTDIR ;; esac'
fi
ZDOTDIR={directory}
export ZDOTDIR
{herdr}{path}"#
            ),
            0o600,
        ));
    }
    scripts
}

// Unix only: the lane guard is POSIX shell. See `windows_tests` for the refusal.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::orchestration::dispatch;
    use crate::runner::platform::{command_launch_line, task_dir};
    use crate::runner::test_support::{fixture, guarded_launch_script, timing};
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::process::Command;

    /// A fake "real binary" that appends its argv to `<name>.log`, each
    /// word bracketed, and exits 0. Guard tests point the generator at
    /// these, so the real `launchctl`/`systemctl` never run.
    fn guard_recorders(dir: &Path) -> (LaneGuardBinaries, PathBuf, PathBuf) {
        let mut paths = Vec::new();
        for name in ["launchctl", "systemctl"] {
            let log = dir.join(format!("{name}.log"));
            let fake = dir.join(format!("fake-{name}"));
            crate::usage::test_scripts::write_script(
                &fake,
                format!(
                    "#!/bin/sh\nfor a in \"$@\"; do printf '[%s]' \"$a\"; done >> {log}\n\
                     printf '\\n' >> {log}\n",
                    log = quote(&log.to_string_lossy())
                ),
                0o755,
            );
            paths.push((fake, log));
        }
        let (systemctl, systemctl_log) = paths.pop().unwrap();
        let (launchctl, launchctl_log) = paths.pop().unwrap();
        (
            LaneGuardBinaries {
                launchctl,
                systemctl,
            },
            launchctl_log,
            systemctl_log,
        )
    }

    /// The startup hooks' inputs without a `PATH`, for tests of other parts.
    fn no_hooks() -> LaneGuardHooks {
        LaneGuardHooks::resolve(Path::new("/none"), PathBuf::from("/none/herdr"), None)
    }

    /// Runs one generated wrapper by its own shebang with `PATH` holding
    /// only the guard directory, so nothing can reach a real binary.
    fn run_guard(guard: &Path, name: &str, args: &[&str]) -> std::process::Output {
        // These wrappers come from the production generator; retry their
        // direct exec without changing the bytes under test.
        crate::usage::test_scripts::retry_etxtbsy(|| {
            std::process::Command::new(guard.join(name))
                .args(args)
                .env_clear()
                .env("PATH", guard)
                .output()
        })
        .unwrap()
    }

    /// The brief's own state-changing list, for both tools: every entry
    /// is refused by whichever wrapper it reaches.
    const BRIEF_REFUSED: &[&str] = &[
        "bootout",
        "bootstrap",
        "remove",
        "unload",
        "load",
        "submit",
        "kill",
        "kickstart",
        "enable",
        "disable",
        "start",
        "stop",
        "restart",
        "mask",
        "unmask",
        "edit",
        "set-environment",
        "daemon-reload",
        "frobnicate",
    ];

    /// Card `20261220-b-b69dd6`: every refused call exits 126 with the
    /// lane message and never runs the "real" binary — including the
    /// incident's empty-variable forms. Falsifier: drop the `*/)` or
    /// `'')` case from the wrapper and `bootout gui/501/` or
    /// `bootout ""` reaches the recorder.
    #[test]
    fn lane_guard_refuses_state_changing_calls_without_running_the_real_binary() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, launchctl_log, systemctl_log) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();

        let mut launchctl: Vec<Vec<&str>> = BRIEF_REFUSED
            .iter()
            .chain(crate::trust::LAUNCHCTL_STATE_CHANGING)
            .map(|sub| vec![*sub, "gui/501/com.example.job"])
            .collect();
        launchctl.extend([
            vec!["bootout", ""],
            vec!["bootout", "gui/501/"],
            vec!["bootout"],
            vec![""],
            vec![],
            vec!["print", "gui/501/"],
            vec!["print", ""],
            vec!["list", "", "x"],
        ]);
        let mut systemctl: Vec<Vec<&str>> = BRIEF_REFUSED
            .iter()
            .chain(crate::trust::SYSTEMCTL_STATE_CHANGING)
            .map(|verb| vec![*verb, "example.service"])
            .collect();
        systemctl.extend([
            vec!["--user", "stop", "example.service"],
            vec!["-p", "status", "stop", "example.service"],
            vec!["--property", "status", "stop", "example.service"],
            vec!["--", "stop", "example.service"],
            vec!["-qa", "status"],
            vec!["status", ""],
            vec!["status", "/run/example/"],
            vec!["--user"],
            vec![""],
            vec![],
        ]);
        for (name, cases) in [("launchctl", launchctl), ("systemctl", systemctl)] {
            for args in cases {
                let output = run_guard(&guard, name, &args);
                assert_eq!(
                    output.status.code(),
                    Some(LANE_GUARD_REFUSED_EXIT),
                    "{name} {args:?}"
                );
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains("refused in a multiverse lane"),
                    "{name} {args:?}: {stderr}"
                );
            }
        }
        for args in [vec![], vec!["-h"], vec!["--version"]] {
            let output = run_guard(&guard, "launchd", &args);
            assert_eq!(output.status.code(), Some(LANE_GUARD_REFUSED_EXIT));
        }
        assert!(!launchctl_log.exists(), "fake launchctl was called");
        assert!(!systemctl_log.exists(), "fake systemctl was called");
    }

    /// Card `20261220-b-b69dd6`: every read-only call reaches the real
    /// binary with its argv intact, quoting and spaces included.
    #[test]
    fn lane_guard_passes_read_only_calls_through_with_argv_intact() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, launchctl_log, systemctl_log) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();

        let mut expected = String::new();
        for sub in LAUNCHCTL_READ_ONLY {
            let args = [*sub, "gui/501/com.example.job", "two words", "it's"];
            let output = run_guard(&guard, "launchctl", &args);
            assert!(output.status.success(), "launchctl {args:?}: {output:?}");
            expected.push_str(&format!(
                "[{sub}][gui/501/com.example.job][two words][it's]\n"
            ));
        }
        assert_eq!(fs::read_to_string(&launchctl_log).unwrap(), expected);

        let mut expected = String::new();
        for verb in SYSTEMCTL_READ_ONLY {
            let args = [
                "--user",
                "--no-pager",
                *verb,
                "example.service",
                "--lines=5",
                "-q",
            ];
            let output = run_guard(&guard, "systemctl", &args);
            assert!(output.status.success(), "systemctl {args:?}: {output:?}");
            expected.push_str(&format!(
                "[--user][--no-pager][{verb}][example.service][--lines=5][-q]\n"
            ));
        }
        // Card 20261220-b-9597a6: keep the explicit system scope in argv too.
        let args = ["--system", "show", "example.service"];
        let output = run_guard(&guard, "systemctl", &args);
        assert!(output.status.success(), "systemctl {args:?}: {output:?}");
        expected.push_str("[--system][show][example.service]\n");
        assert_eq!(fs::read_to_string(&systemctl_log).unwrap(), expected);
    }

    /// The generator, not the lane, names the real binary: it is written
    /// into each wrapper as an absolute path and no variable is read.
    #[test]
    fn lane_guard_wrappers_embed_the_real_binary_and_stay_posix() {
        let binaries = LaneGuardBinaries {
            launchctl: PathBuf::from("/bin/launchctl"),
            systemctl: PathBuf::from("/home/op/odd 'bin'/systemctl"),
        };
        for (name, script) in lane_guard_scripts(&binaries) {
            assert!(script.starts_with("#!/bin/sh\n"), "{name}");
            assert!(!script.contains("${"), "{name} reads a variable: {script}");
            assert!(!script.contains("[["), "{name} is not POSIX: {script}");
            assert!(!script.contains("local "), "{name} is not POSIX: {script}");
        }
        let [launchctl, systemctl, launchd] = lane_guard_scripts(&binaries);
        assert!(launchctl.1.contains("real='/bin/launchctl'\n"));
        assert!(systemctl
            .1
            .contains("real='/home/op/odd '\"'\"'bin'\"'\"'/systemctl'\n"));
        assert!(!launchd.1.contains("real="), "{}", launchd.1);
    }

    /// Regeneration restores a tampered wrapper in place, keeps the modes,
    /// and refuses a symlink where the directory should be.
    #[test]
    fn lane_guard_regenerates_in_place_and_refuses_a_symlinked_dir() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, _, _) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        fs::write(guard.join("launchctl"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        assert_eq!(
            fs::read_to_string(guard.join("launchctl")).unwrap(),
            launchctl_guard_script(&binaries.launchctl)
        );
        assert_eq!(
            fs::metadata(&guard).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let target = sandbox.path().join("elsewhere");
        fs::create_dir(&target).unwrap();
        let linked = sandbox.path().canonicalize().unwrap().join("linked");
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        let error = write_lane_guard(&linked, &binaries, &no_hooks()).unwrap_err();
        assert!(
            error.to_string().contains("not a real directory"),
            "{error}"
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }

    /// The PATH words put the guard first, and an empty PATH gains no
    /// trailing `:` (the current directory). Uses `command -v`, which
    /// resolves a name without running it.
    #[test]
    fn lane_guard_path_line_puts_the_guard_first_on_path() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, _, _) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        let line = lane_guard_path_line(&guard);
        let resolved = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "{line} && command -v launchctl && command -v systemctl"
            ))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .output()
            .unwrap();
        assert!(resolved.status.success(), "{resolved:?}");
        assert_eq!(
            String::from_utf8_lossy(&resolved.stdout),
            format!(
                "{}\n{}\n",
                guard.join("launchctl").display(),
                guard.join("systemctl").display()
            )
        );
        let empty = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{line} && printf '%s' \"$PATH\""))
            .env_clear()
            .env("PATH", "")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&empty.stdout),
            guard.display().to_string()
        );
    }

    /// Resolve names only, with isolated HOME and deliberately reordered PATH.
    /// Removing a hook fails its shell/mode combination; .zlogin also checks
    /// priority before it can hide a missing .zprofile PATH restoration.
    /// User files run once, including logout, and repeated setup cannot recurse.
    #[test]
    fn lane_guard_survives_login_shell_startup_and_chains_user_files() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let home = root.join("home");
        let user_zdotdir = root.join("user zsh's files");
        let guard = root.join("guard's directory").join(LANE_GUARD_DIR);
        fs::create_dir(&home).unwrap();
        fs::create_dir(&user_zdotdir).unwrap();
        for (name, marker) in [
            (".zshenv", "e"),
            (".zprofile", "p"),
            (".zshrc", "r"),
            (".zlogin", "l"),
            (".zlogout", "o"),
        ] {
            let before = if name == ".zlogin" {
                format!(
                    "[ \"$(command -v launchctl)\" = {} ] || exit 97\n",
                    quote(&guard.join("launchctl").to_string_lossy())
                )
            } else {
                String::new()
            };
            let after = if name == ".zlogout" {
                "printf '%s\\n' \"$TRACE\"\n"
            } else {
                ""
            };
            fs::write(
                user_zdotdir.join(name),
                format!(
                    "{before}export TRACE=\"${{TRACE-}}{marker}\"\nPATH=/usr/bin:/bin\n{after}"
                ),
            )
            .unwrap();
        }
        fs::write(home.join(".bash_profile"), "PATH=/usr/bin:/bin\n").unwrap();
        let user_bash_env = root.join("user bash's hook");
        fs::write(
            &user_bash_env,
            "export TRACE=\"${TRACE-}b\"\nPATH=/usr/bin:/bin\n",
        )
        .unwrap();
        let (binaries, launch_log, system_log) = guard_recorders(&root);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        for (shell, flags, trace) in [
            ("/bin/zsh", "-c", "e"),
            ("/bin/zsh", "-lc", "epl"),
            ("/bin/zsh", "-ic", "er"),
            ("/bin/zsh", "-lic", "eprl"),
            ("/bin/bash", "-c", "b"),
            ("/bin/bash", "-lc", "b"),
        ] {
            if !Path::new(shell).exists() {
                eprintln!("skipping unavailable shell {shell}");
                continue;
            }
            let setup = lane_guard_setup_line(&guard);
            // Exercise logout hooks with an explicit exit from interactive login zsh.
            let probe =
                "command -v launchctl; command -v systemctl; printf '%s\\n' \"$TRACE\"; exit";
            let output = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "{setup} && {setup} && exec {shell} {flags} {}",
                        quote(probe)
                    ),
                ])
                .env_clear()
                .env("HOME", &home)
                .env("ZDOTDIR", &user_zdotdir)
                .env("BASH_ENV", &user_bash_env)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .output()
                .unwrap();
            assert!(output.status.success(), "{shell} {flags}: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let logout = if shell == "/bin/zsh" && flags.contains('l') && flags.contains('i') {
                format!("{trace}o\n")
            } else {
                String::new()
            };
            assert_eq!(
                stdout,
                format!(
                    "{}\n{}\n{trace}\n{logout}",
                    guard.join("launchctl").display(),
                    guard.join("systemctl").display(),
                ),
                "{shell} {flags}: {output:?}"
            );
            println!("{shell} {flags}:\n{stdout}");
        }
        if Path::new("/bin/zsh").exists() {
            let setup = lane_guard_setup_line(&guard);
            // Seed the macOS /etc/zshrc default so other zsh hosts test it too.
            let output = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "{setup} && exec /bin/zsh -ic {}",
                        quote("print -r -- $HISTFILE")
                    ),
                ])
                .env_clear()
                .env("HOME", &home)
                .env("ZDOTDIR", &user_zdotdir)
                .env("HISTFILE", guard.join(".zsh_history"))
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .output()
                .unwrap();
            assert!(output.status.success(), "history: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{}\n", user_zdotdir.join(".zsh_history").display()),
                "history: {output:?}"
            );
        }
        assert!(!launch_log.exists());
        assert!(!system_log.exists());
        for name in [
            "lane-env.sh",
            "bash-env.sh",
            ".zshenv",
            ".zprofile",
            ".zshrc",
            ".zlogin",
            ".zlogout",
        ] {
            assert_eq!(
                fs::metadata(guard.join(name)).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(std::process::Command::new("/bin/sh")
                .arg("-n")
                .arg(guard.join(name))
                .status()
                .unwrap()
                .success());
        }
    }

    /// A lane guard with hooks, and three folders of recorders: `real` is
    /// what the wrappers start and counts as a folder of real programs,
    /// `fake` is a test's own. No trial that calls a wrapped name has a
    /// system folder on `PATH` without a recorder or a wrapper before it, so
    /// a broken hook cannot reach the host's `ssh` either.
    struct HookFixture {
        _sandbox: tempfile::TempDir,
        root: PathBuf,
        guard: String,
        fake: String,
        real: String,
    }

    const SYSTEM_DIRS: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

    impl HookFixture {
        fn new() -> Self {
            let sandbox = mv_core::test_support::private_tempdir();
            let root = sandbox.path().canonicalize().unwrap();
            let guard = root.join("lane-guard/x's").join(LANE_GUARD_DIR);
            let fake = root.join("fake 'bin' \"q\" *");
            let real = root.join("real bin");
            for dir in [&fake, &real, &root.join("home")] {
                DirBuilder::new().mode(0o700).create(dir).unwrap();
            }
            for name in ["ssh", "scp", "sftp", "launchctl", "systemctl", "herdr"] {
                for (kind, dir) in [("fake", &fake), ("real", &real)] {
                    let script = format!("#!/bin/sh\necho {kind}-{name}\n");
                    crate::usage::test_scripts::write_script(&dir.join(name), script, 0o700);
                }
            }
            let path = std::env::join_paths([&real]).unwrap();
            let hooks = LaneGuardHooks::resolve(&guard, real.join("herdr"), Some(&path));
            assert_eq!(hooks.program_dirs.last(), Some(&real));
            let binaries = LaneGuardBinaries {
                launchctl: real.join("launchctl"),
                systemctl: real.join("systemctl"),
            };
            write_lane_guard(&guard, &binaries, &hooks).unwrap();
            let ssh_guard = SshGuard {
                build_host: Some(BuildHostGuard {
                    rule: BuildHostRule {
                        alias: "build-alias".into(),
                        policy: LaneRemote::Refuse,
                    },
                    resolved: ResolvedBuildHost {
                        hostname: "192.0.2.7".into(),
                        port: 22,
                    },
                }),
                production: Vec::new(),
                ssh: real.join("ssh"),
                scp: real.join("scp"),
                sftp: real.join("sftp"),
            };
            write_ssh_guard(&guard, &ssh_guard).unwrap();
            // A shell that starts a wrapper cannot retry ETXTBSY.
            for name in ["ssh", "launchctl", "systemctl"] {
                crate::usage::test_scripts::retry_etxtbsy(|| {
                    Command::new(guard.join(name)).env_clear().output()
                })
                .unwrap();
            }
            let text = |path: PathBuf| path.to_str().unwrap().to_owned();
            Self {
                _sandbox: sandbox,
                root,
                guard: text(guard),
                fake: text(fake),
                real: text(real),
            }
        }

        /// `args` run as a lane's child: the hooks are exported and nothing
        /// else is, except `path`.
        fn child(&self, args: &[&str], path: &str) -> Command {
            let mut command = Command::new(args[0]);
            command
                .args(&args[1..])
                .env_clear()
                .env("HOME", self.root.join("home"))
                .env("PATH", path)
                .env("BASH_ENV", format!("{}/bash-env.sh", self.guard))
                .env("ZDOTDIR", &self.guard)
                .stdin(std::process::Stdio::null())
                .current_dir(&self.root);
            command
        }

        /// What `args` printed; nothing may appear on stderr.
        fn prints(&self, args: &[&str], path: &str) -> String {
            printed(&mut self.child(args, path))
        }

        /// `command` in `shell` after two times `lane-env.sh`, as at launch.
        fn launched(&self, shell: &str, command: &str) -> Command {
            let setup = lane_guard_setup_line(Path::new(&self.guard));
            let line = format!("{setup} && {setup} && {command}");
            let mut args = vec![shell];
            if shell.ends_with("zsh") {
                args.push("-f");
            }
            args.extend(["-c", line.as_str()]);
            let mut launched = self.child(&args, &format!("{}:{SYSTEM_DIRS}", self.fake));
            launched.env_remove("BASH_ENV").env_remove("ZDOTDIR");
            launched
        }
    }

    fn printed(command: &mut Command) -> String {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{command:?}: {output:?}");
        assert_eq!(output.stderr, b"", "{command:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn shells(wanted: &[&'static str]) -> Vec<&'static str> {
        let (found, missing): (Vec<_>, Vec<_>) = wanted
            .iter()
            .copied()
            .partition(|shell| Path::new(shell).exists());
        if !missing.is_empty() {
            eprintln!("skipping unavailable shells {missing:?}");
        }
        found
    }

    /// Card `20261230-b-d766f6`: a hook put the guard in front of a test's
    /// fake `ssh`, and the test reached a production host. Fails if a hook
    /// moves the guard ahead of what the caller put first, adds it to a
    /// `PATH` without real programs, leaves it behind one after
    /// `path_helper`, keeps a second copy, or loses, splits or expands an
    /// entry. An empty entry means the current folder and must stay one.
    #[test]
    fn lane_guard_hooks_put_the_guard_before_real_programs_and_behind_fakes() {
        let fixture = HookFixture::new();
        let HookFixture {
            guard: g,
            fake: f,
            real: r,
            ..
        } = &fixture;
        let sys = SYSTEM_DIRS;
        let cases = [
            (format!("{f}:{g}:{sys}"), format!("{f}:{g}:{sys}")),
            (format!("{g}:{f}:{sys}"), format!("{f}:{g}:{sys}")),
            (format!("{f}:{sys}"), format!("{f}:{g}:{sys}")),
            (f.clone(), f.clone()),
            (g.clone(), g.clone()),
            (format!("/none:{sys}:{g}"), format!("/none:{g}:{sys}")),
            (format!("{r}:{sys}:{g}"), format!("{g}:{r}:{sys}")),
            (format!("{g}:{g}:{f}:/bin:{g}"), format!("{f}:{g}:/bin")),
            (format!("{g}/:{f}:/bin/"), format!("{f}:{g}:/bin/")),
            (format!(":{f}::{g}:/bin:"), format!(":{f}::{g}:/bin:")),
            ("::/bin::".into(), format!("::{g}:/bin::")),
            (
                "/*:/u?r:~:$HOME:/bin".into(),
                format!("/*:/u?r:~:$HOME:{g}:/bin"),
            ),
        ];
        for shell in shells(&["/bin/bash", "/bin/zsh"]) {
            for (path, expected) in &cases {
                let found = fixture.prints(&[shell, "-c", "printf %s \"$PATH\""], path);
                assert_eq!(&found, expected, "{shell} {path}");
            }
        }
        // Debian's /etc/zsh/zshenv fills in an empty PATH itself.
        for bash in shells(&["/bin/bash"]) {
            assert_eq!(fixture.prints(&[bash, "-c", "printf %s \"$PATH\""], ""), "");
        }
    }

    /// The same as calls: fails if a child or grandchild of either shell gets
    /// a wrapper instead of the test's fake, or a real program instead of
    /// the wrapper. The wrappers' "real" programs are recorders.
    #[test]
    fn lane_guard_hooks_let_a_fake_run_in_children_and_grandchildren() {
        let fixture = HookFixture::new();
        let HookFixture {
            guard, fake, real, ..
        } = &fixture;
        let shells = shells(&["/bin/bash", "/bin/zsh"]);
        for name in ["ssh", "launchctl", "systemctl"] {
            for shell in &shells {
                for inner in &shells {
                    let nested = format!("{name}; {inner} -c '{name}; :'");
                    for path in [
                        format!("{guard}:{fake}:{SYSTEM_DIRS}"),
                        format!("{fake}:{SYSTEM_DIRS}"),
                        fake.clone(),
                    ] {
                        assert_eq!(
                            fixture.prints(&[shell, "-c", &nested], &path),
                            format!("fake-{name}\nfake-{name}\n"),
                            "{shell} {inner} {path}"
                        );
                    }
                }
                let line = format!("command -v {name}");
                assert_eq!(
                    fixture.prints(&[shell, "-c", &line], &format!("{real}:{guard}")),
                    format!("{guard}/{name}\n"),
                    "{shell}"
                );
            }
        }
    }

    /// Fails if a hook stops under `set -e` or `set -u`, needs word splitting
    /// or globbing, changes an option or `IFS`, or leaves a helper behind.
    /// The user's own file sets a few of them, and ends with a false test.
    #[test]
    fn lane_guard_hooks_survive_and_keep_the_shells_options() {
        let fixture = HookFixture::new();
        let HookFixture { guard, fake, .. } = &fixture;
        let path = format!("{guard}:{fake}:{SYSTEM_DIRS}");
        let expected = format!("{fake}:{guard}:{SYSTEM_DIRS}");
        let user = fixture.root.join("user's file");
        let options = "IFS=/:x\nset -eu\nset -o noglob\n[ -n '' ] && echo no\n";
        let probe = "printf '%s %s\\n' \"$PATH\" \"$-\"";
        for shell in shells(&["/bin/bash", "/bin/zsh"]) {
            for option in ["errexit", "nounset", "noglob", "allexport"] {
                let args = [shell, "-o", option, "-c", probe];
                let plain = printed(
                    fixture
                        .child(&args, &expected)
                        .env_remove("BASH_ENV")
                        .env("ZDOTDIR", "/none"),
                );
                assert_eq!(fixture.prints(&args, &path), plain, "{shell} {option}");
            }
            let left = fixture.prints(&[shell, "-c", "set"], &path);
            // `_` is the last word of the last command, whatever ran it.
            let leftover = left
                .lines()
                .find(|line| line.contains("mv_lane_") && !line.starts_with("_="));
            assert_eq!(leftover, None, "{shell}");

            fs::write(&user, options).unwrap();
            fs::write(fixture.root.join("home/.zshenv"), options).unwrap();
            let state = "printf '%s[%s]' \"$PATH\" \"$IFS\"; set -o";
            let mut command = fixture.child(&[shell, "-e", "-c", state], &path);
            let found = printed(command.env("MULTIVERSE_LANE_BASH_ENV", &user));
            assert!(
                found.starts_with(&format!("{expected}[/:x]")),
                "{shell}: {found}"
            );
            for option in ["errexit", "noglob"] {
                assert!(
                    found.lines().any(|line| {
                        line.split_whitespace().collect::<Vec<_>>() == [option, "on"]
                    }),
                    "{shell} {option}: {found}"
                );
            }
            fs::remove_file(fixture.root.join("home/.zshenv")).unwrap();
        }
        for option in [
            "ksh_arrays",
            "sh_word_split",
            "glob_subst",
            "warn_create_global",
        ] {
            for zsh in shells(&["/bin/zsh"]) {
                let args = [zsh, "-o", option, "-c", "printf %s \"$PATH\""];
                assert_eq!(fixture.prints(&args, &path), expected, "{option}");
            }
        }
    }

    /// Fails if a hook replaces a test's fake Herdr, or leaves a lane with
    /// none, or with the real one that a user's startup file exported,
    /// directly or through a link.
    #[test]
    fn lane_guard_hooks_replace_only_an_empty_or_the_real_herdr_path() {
        let fixture = HookFixture::new();
        let proxy = format!("{}/{LANE_HERDR_FILE}", fixture.guard);
        let link = fixture.root.join("herdr-link");
        std::os::unix::fs::symlink(format!("{}/herdr", fixture.real), &link).unwrap();
        let link = link.to_str().unwrap();
        let real = format!("{}/herdr", fixture.real);
        let fake = format!("{}/herdr", fixture.fake);
        for shell in shells(&["/bin/bash", "/bin/zsh"]) {
            for (value, expected) in [
                (None, &proxy),
                (Some(""), &proxy),
                (Some(proxy.as_str()), &proxy),
                (Some(real.as_str()), &proxy),
                (Some(link), &proxy),
                (Some(fake.as_str()), &fake),
            ] {
                // The grandchild shows that the value is exported.
                let line = format!("{shell} -c 'printf %s \"$HERDR_BIN_PATH\"; :'");
                let mut command = fixture.child(&[shell, "-u", "-c", &line], SYSTEM_DIRS);
                if let Some(value) = value {
                    command.env("HERDR_BIN_PATH", value);
                }
                assert_eq!(&printed(&mut command), expected, "{shell} {value:?}");
            }
        }
    }

    /// Fails if a child reads another startup file than it would outside a
    /// lane when a test sets its own `BASH_ENV`, `ZDOTDIR` or `HOME`, if the
    /// user's own files are lost, or if a second `lane-env.sh` changes
    /// anything. `HOME` counts because zsh reads it without a `ZDOTDIR`.
    #[test]
    fn lane_guard_hooks_read_the_startup_files_a_test_chose() {
        let fixture = HookFixture::new();
        let root = &fixture.root;
        for (dir, mark) in [("home", "user"), ("test home", "test"), ("zsh's", "zdot")] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(".zshenv"), format!("MARK={mark}\n")).unwrap();
        }
        fs::write(root.join("bash's"), "MARK=bash\n").unwrap();
        fs::write(root.join("mark"), "printf %s \"$MARK\"\n").unwrap();
        fs::write(root.join("nested"), "HOME=$TEST_HOME zsh ./mark\n").unwrap();
        for shell in shells(&["/bin/sh", "/bin/bash", "/bin/zsh", "/bin/dash"]) {
            let path = printed(&mut fixture.launched(shell, "printf %s \"$PATH\""));
            assert_eq!(
                path,
                format!("{}:{}:{SYSTEM_DIRS}", fixture.guard, fixture.fake),
                "{shell}"
            );
            let run = |command: &str, vars: &[(&str, &str)]| {
                let mut launched = fixture.launched(shell, command);
                launched.env("TEST_HOME", root.join("test home"));
                for (name, file) in vars {
                    launched.env(name, root.join(file));
                }
                printed(&mut launched)
            };
            for bash in shells(&["/bin/bash"]) {
                let own = format!("BASH_ENV=\"$HOME/../bash's\" {bash} ./mark");
                assert_eq!(run(&own, &[]), "bash", "{shell}");
                let chained = run(&format!("{bash} ./mark"), &[("BASH_ENV", "bash's")]);
                assert_eq!(chained, "bash", "{shell}");
            }
            if shells(&["/bin/zsh"]).is_empty() {
                continue;
            }
            assert_eq!(run("zsh ./mark", &[]), "user", "{shell}");
            assert_eq!(run("HOME=$TEST_HOME zsh ./mark", &[]), "test", "{shell}");
            assert_eq!(run("zsh ./nested", &[]), "test", "{shell}");
            let zdotdir = [("ZDOTDIR", "zsh's")];
            assert_eq!(run("zsh ./mark", &zdotdir), "zdot", "{shell}");
            assert_eq!(run("zsh ./nested", &zdotdir), "zdot", "{shell}");
            assert_eq!(
                run("ZDOTDIR=$TEST_HOME zsh ./mark", &zdotdir),
                "test",
                "{shell}"
            );
        }
    }

    /// Fails if the list misses a folder of dispatch's own `PATH` that holds
    /// a wrapped name, takes a relative entry, a guard or a file that cannot
    /// run, or if a bare Herdr name is not also known by its file.
    #[test]
    fn lane_guard_hooks_list_the_folders_that_hold_wrapped_programs() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let own = root.join("own").join(LANE_GUARD_DIR);
        let other = root.join("lane-guard/x").join(LANE_GUARD_DIR);
        let [bin, plain, dead] = ["bin", "plain", "dead"].map(|name| root.join(name));
        for (dir, name, mode) in [
            (&own, "ssh", 0o755),
            (&other, "ssh", 0o755),
            (&plain, "make", 0o755),
            (&dead, "ssh", 0o644),
            (&bin, "sftp", 0o755),
            (&bin, "herdr", 0o755),
        ] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(name), "#!/bin/sh\n").unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths(
            [
                &PathBuf::from("relative"),
                &own,
                &other,
                &plain,
                &dead,
                &bin,
            ]
            .map(PathBuf::as_path),
        )
        .unwrap();
        let hooks = LaneGuardHooks::resolve(&own, PathBuf::from("herdr"), Some(&path));
        let system = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from);
        assert_eq!(hooks.program_dirs[..4], system);
        assert_eq!(hooks.program_dirs[4..], *std::slice::from_ref(&bin));
        assert_eq!(hooks.herdr, [PathBuf::from("herdr"), bin.join("herdr")]);
    }

    /// The host search never picks a lane guard's own wrapper or a
    /// relative `PATH` entry.
    #[test]
    fn find_systemctl_skips_lane_guard_dirs_and_relative_entries() {
        let sandbox = tempfile::tempdir().unwrap();
        let other_guard = sandbox
            .path()
            .join(".multiverse/tasks/other/")
            .join(LANE_GUARD_DIR);
        let bin = sandbox.path().join("bin");
        for dir in [&other_guard, &bin] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("systemctl"), "#!/bin/sh\n").unwrap();
            fs::set_permissions(dir.join("systemctl"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let own_guard = sandbox.path().join("own").join(LANE_GUARD_DIR);
        let path = std::env::join_paths([
            PathBuf::from("relative"),
            other_guard.clone(),
            own_guard.clone(),
            bin.clone(),
        ])
        .unwrap();
        let found = find_systemctl(&own_guard, Some(&path));
        assert!(!found.starts_with(&other_guard), "{}", found.display());
        if !Path::new(SYSTEMCTL_PATH).exists() && !Path::new("/bin/systemctl").exists() {
            assert_eq!(found, bin.join("systemctl"));
            let none = find_systemctl(&own_guard, Some(other_guard.as_os_str()));
            assert_eq!(none, PathBuf::from(SYSTEMCTL_PATH));
        }
    }

    /// The fake real `ssh`: answers `-G` from a small table without any SSH
    /// configuration, and otherwise logs its arguments, copies stdin to
    /// stdout and exits 23. `build-alias` and `second-alias` are
    /// 192.0.2.7:2222, `db-prod` and `db-alias` are 192.0.2.5. For
    /// `git.example` it runs the requested `git-upload-pack`, and for
    /// `term.example` it dies of SIGTERM. An rsync server ends at once.
    const FAKE_SSH: &str = r#"#!/bin/sh
here=${0%/*}
if [ "$1" = -G ]; then
  shift
  user=me port= name= jump= host=
  while :; do
    OPTIND=1
    while getopts :Gl:p:J:o:vVQ:i: opt; do
      case $opt in
        l) user=$OPTARG ;;
        p) port=$OPTARG ;;
        J) jump=$OPTARG ;;
        o) case $OPTARG in HostName=*) name=${OPTARG#*=} ;; esac ;;
        V | Q) exit 0 ;;
      esac
    done
    shift "$((OPTIND - 1))"
    if [ -n "$host" ] || [ "$#" -eq 0 ]; then break; fi
    host=$1
    shift
  done
  [ -n "$host" ] || exit 255
  case $host in
    ssh://*)
      host=${host#ssh://}
      case $host in *:*) port=${host##*:} host=${host%:*} ;; esac
      ;;
  esac
  case $host in *@*) user=${host%@*} host=${host##*@} ;; esac
  case $host in
    build-alias | second-alias) : "${name:=192.0.2.7}" "${port:=2222}" ;;
    db-prod | db-alias) : "${name:=192.0.2.5}" ;;
    broken) exit 255 ;;
  esac
  printf 'user %s\nhostname %s\nport %s\n' "$user" "${name:-$host}" "${port:-22}"
  [ -z "$jump" ] || printf 'proxyjump %s\n' "$jump"
  exit 0
fi
for a in "$@"; do printf '[%s]' "$a" >> "$here/ssh.log"; done
printf '\n' >> "$here/ssh.log"
# Linux's rsync takes its own words back as an answer and then waits forever.
case " $* " in *" rsync --server "*) exit 23 ;; esac
for a in "$@"; do
  case $a in
    "git-upload-pack "*) eval "$a"; exit ;;
    term.example) kill -TERM $$ ;;
  esac
done
cat
exit 23
"#;

    /// A guard directory whose wrappers stand before [`FAKE_SSH`], with a
    /// space and a quote in the fakes' path.
    struct BuildHostFixture {
        _sandbox: tempfile::TempDir,
        root: PathBuf,
        dir: PathBuf,
        guard: SshGuard,
    }

    impl BuildHostFixture {
        fn new(policy: LaneRemote) -> Self {
            Self::with(Some(policy), &[])
        }

        /// The wrappers for a build host with `policy`, if any, and for
        /// `production` hosts given by name and resolved host name.
        fn with(policy: Option<LaneRemote>, production: &[(&str, &str)]) -> Self {
            let sandbox = mv_core::test_support::private_tempdir();
            let root = sandbox.path().canonicalize().unwrap();
            let bin = root.join("real 'bin'");
            DirBuilder::new().mode(0o700).create(&bin).unwrap();
            crate::usage::test_scripts::write_script(&bin.join("ssh"), FAKE_SSH, 0o700);
            for name in ["scp", "sftp"] {
                // Like the real ones: `-S` names the program, and the last
                // one wins.
                crate::usage::test_scripts::write_script(
                    &bin.join(name),
                    "#!/bin/sh\nprogram=/usr/bin/false\nwhile [ \"$1\" = -S ]; do program=$2; \
                     shift 2; done\nexec \"$program\" -x -- \"$@\"\n",
                    0o700,
                );
            }
            let dir = root.join(LANE_GUARD_DIR);
            let guard = SshGuard {
                build_host: policy.map(|policy| BuildHostGuard {
                    rule: BuildHostRule {
                        alias: "build-alias".into(),
                        policy,
                    },
                    resolved: ResolvedBuildHost {
                        hostname: "192.0.2.7".into(),
                        port: 2222,
                    },
                }),
                production: production
                    .iter()
                    .map(|(name, hostname)| ProductionHost {
                        name: (*name).into(),
                        hostname: Some((*hostname).into()),
                    })
                    .collect(),
                ssh: bin.join("ssh"),
                scp: bin.join("scp"),
                sftp: bin.join("sftp"),
            };
            write_ssh_guard(&dir, &guard).unwrap();
            let fixture = Self {
                _sandbox: sandbox,
                root,
                dir,
                guard,
            };
            // A tool that finds a wrapper through PATH cannot retry ETXTBSY,
            // so exec each one until that has passed. `ssh` first: the other
            // two start it.
            for name in ["ssh", "scp", "sftp"] {
                crate::usage::test_scripts::retry_etxtbsy(|| {
                    fixture
                        .command(name)
                        .arg("-V")
                        .stdin(std::process::Stdio::null())
                        .output()
                })
                .unwrap();
            }
            fixture.calls();
            fixture
        }

        /// The wrapper `name`, `git` or `rsync`, without a real HOME or SSH
        /// configuration. `PATH` starts with the guard and then the fakes, so
        /// a missing wrapper cannot lead to the host's own `ssh`.
        fn command(&self, name: &str) -> Command {
            let mut command = match name {
                "git" | "/usr/bin/rsync" => Command::new(name),
                _ => Command::new(self.dir.join(name)),
            };
            command
                .env_clear()
                .env("HOME", &self.root)
                .env(
                    "PATH",
                    format!(
                        "{}:{}:/usr/bin:/bin",
                        self.dir.display(),
                        self.guard.ssh.parent().unwrap().display()
                    ),
                )
                .env("MULTIVERSE_TASK_ID", "20261230-builder-abcdef");
            command
        }

        fn run(&self, name: &str, args: &[&str]) -> std::process::Output {
            let input = self.root.join("stdin");
            fs::write(&input, "input\n").unwrap();
            self.command(name)
                .args(args)
                .stdin(File::open(&input).unwrap())
                .output()
                .unwrap()
        }

        /// The fake `ssh`'s calls since the last look.
        fn calls(&self) -> String {
            let log = self.guard.ssh.with_file_name("ssh.log");
            let calls = fs::read_to_string(&log).unwrap_or_default();
            fs::write(&log, "").unwrap();
            calls
        }
    }

    fn bracketed(args: &[&str]) -> String {
        let words: String = args.iter().map(|arg| format!("[{arg}]")).collect();
        format!("{words}\n")
    }

    /// Fails if a spelling of the build host is missed, if `refuse` reaches
    /// the real `ssh` or prints more than its one line, or if `allow` changes
    /// an argument, stdin, stdout or the exit code or does not warn once.
    #[test]
    fn build_host_guard_applies_lane_remote_to_every_spelling_of_the_host() {
        let cases: &[&[&str]] = &[
            &["build-alias"],
            &["second-alias", "ls"],
            &["root@build-alias", "ls", "-G"],
            &["-l", "root", "build-alias"],
            &["-p", "2222", "192.0.2.7"],
            &["me@192.0.2.7", "-p", "2222", "ls"],
            &["ssh://build-alias"],
            &["ssh://me@192.0.2.7:2222", "ls"],
            &["-o", "HostName=192.0.2.7", "-p", "2222", "git.example"],
            &["-J", "jump.example", "build-alias"],
            &["-J", "build-alias", "other.example"],
            &["-J", "a@b.example,ssh://me@192.0.2.7:2222", "other.example"],
            &[
                "build-alias",
                "two  words",
                "it's",
                "",
                "a\nb",
                "$(false); *",
            ],
        ];
        for policy in [LaneRemote::Refuse, LaneRemote::Allow] {
            let fixture = BuildHostFixture::new(policy);
            for args in cases {
                let output = fixture.run("ssh", args);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(stderr.lines().count(), 1, "{policy:?} {args:?}: {stderr}");
                assert!(stderr.contains("20261230-builder-abcdef"), "{stderr}");
                if policy == LaneRemote::Refuse {
                    assert_eq!(output.status.code(), Some(BUILD_HOST_REFUSED_EXIT));
                    assert!(stderr.contains("lane_remote = \"refuse\""), "{stderr}");
                    assert!(stderr.contains("owed in result.md"), "{stderr}");
                    assert_eq!(output.stdout, b"", "{args:?}");
                    assert_eq!(fixture.calls(), "", "{args:?}");
                } else {
                    assert_eq!(output.status.code(), Some(23), "{args:?}");
                    assert!(stderr.contains("lane_remote = \"allow\""), "{stderr}");
                    assert_eq!(output.stdout, b"input\n", "{args:?}");
                    assert_eq!(fixture.calls(), bracketed(args));
                }
            }
        }
    }

    /// Fails if the guard touches another host or port, a call that connects
    /// to nothing (`-G`, `-V`, `-Q`), a call whose `-G` fails, or one that
    /// `heavy run` already allowed; or if it changes their arguments. The
    /// `-vG` case fails if only a leading `-G` is recognised.
    #[test]
    fn build_host_guard_leaves_everything_else_alone_in_both_modes() {
        let cases: &[&[&str]] = &[
            &[
                "other.example",
                "two  words",
                "it's",
                "",
                "a\nb",
                "$(false); *",
            ],
            &["other.example", "ssh", "build-alias"],
            &["192.0.2.7"],
            &["-p", "22", "build-alias"],
            &["-J", "jump.example", "other.example"],
            &["broken"],
            &[],
            &["-V"],
            &["-V", "build-alias"],
            &["-Q", "cipher"],
            &["-vG", "build-alias"],
            &["build-alias", "-v", "-G"],
        ];
        for policy in [LaneRemote::Refuse, LaneRemote::Allow] {
            let fixture = BuildHostFixture::new(policy);
            for args in cases {
                let output = fixture.run("ssh", args);
                assert_eq!(output.stderr, b"", "{policy:?} {args:?}");
                assert_eq!(output.status.code(), Some(23), "{policy:?} {args:?}");
                assert_eq!(output.stdout, b"input\n", "{args:?}");
                assert_eq!(fixture.calls(), bracketed(args));
            }
            let printed = fixture.run("ssh", &["-G", "build-alias"]);
            assert!(printed.status.success());
            assert_eq!(
                String::from_utf8_lossy(&printed.stdout),
                "user me\nhostname 192.0.2.7\nport 2222\n"
            );
            let heavy = fixture
                .command("ssh")
                .args(["build-alias", "ls"])
                .env("MULTIVERSE_HEAVY_HOST", "build-alias")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(heavy.status.code(), Some(23));
            assert_eq!(heavy.stderr, b"");
            assert_eq!(fixture.calls(), "[build-alias][ls]\n");
        }
    }

    /// Fails if `scp` or `sftp` starts its built-in `ssh` instead of the
    /// wrapper, loses an argument, or overrides the caller's own `-S`.
    #[test]
    fn build_host_guard_covers_scp_and_sftp_through_the_ssh_wrapper() {
        for name in ["scp", "sftp"] {
            let refuse = BuildHostFixture::new(LaneRemote::Refuse);
            let output = refuse.run(name, &["build-alias", "it's"]);
            assert_eq!(output.status.code(), Some(BUILD_HOST_REFUSED_EXIT));
            assert_eq!(refuse.calls(), "", "{name}");
            let output = refuse.run(name, &["other.example", "it's"]);
            assert_eq!(output.stderr, b"", "{name}");
            assert_eq!(refuse.calls(), "[-x][--][other.example][it's]\n");

            let allow = BuildHostFixture::new(LaneRemote::Allow);
            let output = allow.run(name, &["build-alias", "a b"]);
            assert_eq!(output.status.code(), Some(23), "{name}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
            assert_eq!(allow.calls(), "[-x][--][build-alias][a b]\n");

            let own = refuse.run(name, &["-S", "/bin/echo", "build-alias"]);
            assert_eq!(own.stdout, b"-x -- build-alias\n", "{name}");
        }
    }

    /// `git` finds `ssh` through PATH. Fails if the wrapper breaks the
    /// protocol stream of another host or alters the quoted remote command.
    #[test]
    fn build_host_guard_keeps_git_over_ssh_working() {
        let fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let repo = fixture.root.join("repo");
        let git = |args: &[&str]| {
            let output = fixture
                .command("git")
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let path = repo.to_str().unwrap();
        git(&["init", "-q", path]);
        git(&[
            "-C",
            path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let head = git(&["-C", path, "rev-parse", "HEAD"]);
        let refs = git(&["ls-remote", &format!("ssh://git@git.example{path}"), "HEAD"]);
        assert_eq!(refs, format!("{}\tHEAD\n", head.trim()));
        assert!(fixture.calls().contains("git@git.example"));
    }

    /// Fails if a wrapper stays between the caller and the real `ssh`
    /// (it would turn the signal into exit code 143), looks a missing one up
    /// on PATH, where it would find itself, or needs a program from PATH.
    #[test]
    fn build_host_guard_execs_the_recorded_program_and_never_searches_path() {
        use std::os::unix::process::ExitStatusExt;
        let mut fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let run = |fixture: &BuildHostFixture, name: &str, host: &str| {
            crate::usage::test_scripts::retry_etxtbsy(|| {
                Command::new(fixture.dir.join(name))
                    .arg(host)
                    .env_clear()
                    .env("PATH", &fixture.dir)
                    .stdin(std::process::Stdio::null())
                    .output()
            })
            .unwrap()
        };
        let killed = run(&fixture, "ssh", "term.example");
        assert_eq!(killed.status.signal(), Some(15), "{killed:?}");

        let missing = fixture.root.join("missing");
        fixture.guard.ssh = missing.join("ssh");
        fixture.guard.scp = missing.join("scp");
        fixture.guard.sftp = missing.join("sftp");
        write_ssh_guard(&fixture.dir, &fixture.guard).unwrap();
        for name in ["ssh", "scp", "sftp"] {
            let output = run(&fixture, name, "other.example");
            assert_eq!(output.status.code(), Some(127), "{name}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let real = missing.join(name);
            assert!(
                stderr.contains("the real program is missing")
                    && stderr.contains(real.to_str().unwrap()),
                "{stderr}"
            );
        }
    }

    /// Fails if the search records a lane guard's wrapper (this lane's or
    /// another's), if the alias is not resolved, or if a failed `ssh -G`
    /// leaves the alias itself uncovered or goes unreported.
    #[test]
    fn build_host_guard_resolves_the_alias_and_skips_guard_directories() {
        let fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let own = fixture.root.join("own").join(LANE_GUARD_DIR);
        let other = fixture.root.join("lane-guard/x").join(LANE_GUARD_DIR);
        for dir in [&own, &other] {
            write_ssh_guard(dir, &fixture.guard).unwrap();
        }
        let path = std::env::join_paths([
            own.as_path(),
            other.as_path(),
            fixture.guard.ssh.parent().unwrap(),
        ])
        .unwrap();
        let rule = |alias: &str| BuildHostRule {
            alias: alias.into(),
            policy: LaneRemote::Refuse,
        };
        let none = ProductionHostRule::default();
        let resolve = |rule| SshGuard::resolve(&own, Some(rule), &none, Some(&path));
        let (found, warnings) = resolve(rule("build-alias"));
        assert_eq!(found, fixture.guard);
        assert!(warnings.is_empty(), "{warnings:?}");

        let (found, warnings) = resolve(rule("broken"));
        let resolved = found.build_host.unwrap().resolved;
        assert_eq!(resolved.hostname, "broken");
        assert_eq!(resolved.port, 22);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("could not resolve [heavy] build_host"));
    }

    const PRODUCTION: &[(&str, &str)] = &[
        ("web-prod.example.invalid", "web-prod.example.invalid"),
        ("db-prod", "192.0.2.5"),
        ("2001:db8::5", "2001:db8::5"),
    ];

    fn assert_production_refusal(output: &std::process::Output, name: &str, case: &str) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        for part in [
            "20261230-builder-abcdef",
            "production_hosts",
            format!("\"{name}\"").as_str(),
            format!("--allow-production-host {name} ").as_str(),
            "nothing was sent",
        ] {
            assert!(stderr.contains(part), "{case}: {part}: {stderr}");
        }
        assert_eq!(output.stdout, b"", "{case}");
    }

    /// Fails if a spelling of a production host is missed, by name, by what
    /// it resolves to, on another port or through a jump; if the build host's
    /// `allow` or a `heavy run` lifts the rule; or if the real `ssh` runs.
    #[test]
    fn production_hosts_are_refused_in_every_spelling_whatever_lane_remote_says() {
        let cases: &[(&str, &[&str])] = &[
            ("db-prod", &["db-prod"]),
            ("db-prod", &["DB-Prod", "ls"]),
            ("db-prod", &["db-alias", "ls", "-G"]),
            ("db-prod", &["-l", "root", "-p", "2222", "192.0.2.5"]),
            ("db-prod", &["root@192.0.2.5", "-p", "2222", "ls"]),
            ("db-prod", &["ssh://me@db-alias:2222"]),
            ("db-prod", &["-o", "HostName=192.0.2.5", "other.example"]),
            // The name counts even when it now stands for another address.
            ("db-prod", &["-o", "HostName=192.0.2.99", "db-prod"]),
            ("db-prod", &["-J", "db-prod", "other.example"]),
            (
                "db-prod",
                &["-J", "a@b.example,ssh://me@192.0.2.5:2222", "c"],
            ),
            (
                "web-prod.example.invalid",
                &["me@Web-Prod.Example.INVALID.", "two  words", "it's", ""],
            ),
            ("2001:db8::5", &["2001:DB8::5"]),
            (
                "2001:db8::5",
                &["-J", "me@[2001:db8::5]:2222", "other.example"],
            ),
        ];
        for policy in [None, Some(LaneRemote::Allow), Some(LaneRemote::Refuse)] {
            let fixture = BuildHostFixture::with(policy, PRODUCTION);
            for (name, args) in cases {
                for heavy in [None, Some("build-alias")] {
                    let mut command = fixture.command("ssh");
                    if let Some(host) = heavy {
                        command.env("MULTIVERSE_HEAVY_HOST", host);
                    }
                    let output = command.args(*args).output().unwrap();
                    let case = format!("{policy:?} {heavy:?} {args:?}");
                    assert_eq!(
                        output.status.code(),
                        Some(BUILD_HOST_REFUSED_EXIT),
                        "{case}"
                    );
                    assert_production_refusal(&output, name, &case);
                    assert_eq!(fixture.calls(), "", "{case}");
                }
            }
        }
    }

    /// Fails if the rule touches another host, a call that only prints, or
    /// what `lane_remote` decides about the build host.
    #[test]
    fn production_hosts_leave_every_other_call_alone() {
        let passes: &[&[&str]] = &[
            &["other.example", "two  words", "it's", "", "$(false); *"],
            &["other.example", "ssh", "db-prod"],
            &["my-db-prod"],
            &["db-prod.example"],
            &["192.0.2.55"],
            &["-J", "jump.example", "other.example"],
            &["-V", "db-prod"],
            &["-vG", "db-prod"],
            &["db-prod", "-v", "-G"],
            &["broken"],
            &[],
        ];
        for policy in [None, Some(LaneRemote::Allow), Some(LaneRemote::Refuse)] {
            let fixture = BuildHostFixture::with(policy, PRODUCTION);
            for args in passes {
                let output = fixture.run("ssh", args);
                assert_eq!(output.stderr, b"", "{policy:?} {args:?}");
                assert_eq!(output.status.code(), Some(23), "{policy:?} {args:?}");
                assert_eq!(output.stdout, b"input\n", "{args:?}");
                assert_eq!(fixture.calls(), bracketed(args));
            }
            let printed = fixture.run("ssh", &["-G", "db-prod"]);
            assert!(printed.status.success());
            assert_eq!(
                String::from_utf8_lossy(&printed.stdout),
                "user me\nhostname 192.0.2.5\nport 22\n"
            );
            let output = fixture.run("ssh", &["build-alias"]);
            let (code, text) = match policy {
                None => (23, ""),
                Some(LaneRemote::Allow) => (23, "lane_remote = \"allow\""),
                Some(LaneRemote::Refuse) => (2, "lane_remote = \"refuse\""),
            };
            assert_eq!(output.status.code(), Some(code), "{policy:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(text), "{policy:?}: {stderr}");
            assert_eq!(stderr.is_empty(), policy.is_none(), "{stderr}");
        }
    }

    /// Fails if a program that starts `ssh` itself gets past the wrapper:
    /// `scp` and `sftp` have a path built in, `git` and `rsync` look it up.
    #[test]
    fn production_hosts_are_refused_to_scp_sftp_git_and_rsync() {
        let fixture = BuildHostFixture::with(None, PRODUCTION);
        for name in ["scp", "sftp"] {
            let output = fixture.run(name, &["db-alias", "it's"]);
            assert_production_refusal(&output, "db-prod", name);
            assert_eq!(fixture.calls(), "", "{name}");
            let output = fixture.run(name, &["other.example", "it's"]);
            assert_eq!(output.stderr, b"", "{name}");
            assert_eq!(fixture.calls(), "[-x][--][other.example][it's]\n");
        }
        for (program, args) in [
            ("git", ["ls-remote", "ssh://git@db-prod/none"]),
            ("/usr/bin/rsync", ["root@192.0.2.5:/none", "copy"]),
        ] {
            if program.starts_with('/') && !Path::new(program).exists() {
                eprintln!("skipping unavailable {program}");
                continue;
            }
            for (host, refused) in [("", true), ("other.example", false)] {
                let args = args.map(|arg| match host {
                    "" => arg.to_owned(),
                    host => arg.replace("db-prod", host).replace("192.0.2.5", host),
                });
                let output = fixture
                    .command(program)
                    .args(&args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .current_dir(&fixture.root)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                assert!(!output.status.success(), "{program} {args:?}");
                if refused {
                    assert_production_refusal(&output, "db-prod", program);
                    assert_eq!(fixture.calls(), "", "{program}");
                } else {
                    let calls = fixture.calls();
                    assert!(calls.contains("other.example"), "{program}: {output:?}");
                }
            }
        }
    }

    /// Fails if a name that cannot be resolved is dropped or goes unreported,
    /// if an allowed host stays refused, or if allowing one opens another:
    /// `db-alias` is a second listed name for `db-prod`'s address.
    #[test]
    fn production_hosts_resolve_at_dispatch_and_only_the_named_one_is_allowed() {
        let fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let path = fixture.guard.ssh.parent().unwrap().as_os_str().to_owned();
        let own = fixture.root.join("own").join(LANE_GUARD_DIR);
        let hosts = ["db-prod", "db-alias", "192.0.2.5", "broken", "Web.invalid"];
        let resolve = |allowed: &[&str]| {
            let rule = ProductionHostRule {
                hosts: hosts.map(String::from).to_vec(),
                allowed: allowed.iter().map(|name| name.to_string()).collect(),
            };
            let (guard, warnings) = SshGuard::resolve(&own, None, &rule, Some(&path));
            assert_eq!(guard.build_host, None);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("could not resolve production host \"broken\""));
            guard
        };
        let host = |name: &str, hostname: Option<&str>| ProductionHost {
            name: name.into(),
            hostname: hostname.map(String::from),
        };
        let others = [
            host("broken", Some("broken")),
            host("Web.invalid", Some("Web.invalid")),
        ];
        let guard = resolve(&[]);
        assert_eq!(guard.ssh, fixture.guard.ssh);
        assert_eq!(
            guard.production[..3],
            ["db-prod", "db-alias", "192.0.2.5"].map(|name| host(name, Some("192.0.2.5")))
        );
        assert_eq!(guard.production[3..], others);

        let guard = resolve(&["db-prod"]);
        assert_eq!(guard.production[0], host("db-alias", None));
        assert_eq!(guard.production[1..], others);
        write_ssh_guard(&fixture.dir, &guard).unwrap();
        for args in [["db-prod", "ls"], ["192.0.2.5", "ls"]] {
            assert_eq!(fixture.run("ssh", &args).status.code(), Some(23));
            assert_eq!(fixture.calls(), bracketed(&args));
        }
        for (args, name) in [
            (["db-alias", "ls"], "db-alias"),
            (["web.invalid", "ls"], "Web.invalid"),
        ] {
            assert_production_refusal(&fixture.run("ssh", &args), name, name);
            assert_eq!(fixture.calls(), "", "{name}");
        }
    }

    /// Fails if a lane starts although its wrappers could not be written: a
    /// folder stands where `ssh` belongs.
    #[test]
    fn dispatch_starts_no_agent_when_the_ssh_wrappers_cannot_be_written() {
        for command_route in [false, true] {
            let (_sandbox, mut store, mut fake) = fixture();
            let production = BuildHostFixture::with(None, PRODUCTION);
            store.ssh_guard = Some(production.guard.clone());
            if command_route {
                store.launch.kind = "claude".into();
                store.launch.command = Some("wrapper".into());
                fake.command_route = true;
            }
            let guard = lane_guard_dir(&store.launch).unwrap();
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(guard.join("ssh/in-the-way"))
                .unwrap();
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("cannot write the lane's ssh wrappers"),
                "{error}"
            );
            assert!(fake.called("agent", "start").is_empty());
            assert!(fake.called("pane", "run").is_empty());
        }
    }

    /// Both launch routes write the wrappers beside the service-manager ones,
    /// `0555`, and without a build host neither writes any. Fails if a route
    /// skips the write, or if a lane without a build host gets an `ssh`.
    #[test]
    fn dispatch_installs_the_build_host_guard_only_with_a_build_host() {
        for command_route in [false, true] {
            for configured in [false, true] {
                let (_sandbox, mut store, mut fake) = fixture();
                let host = BuildHostFixture::new(LaneRemote::Allow);
                store.ssh_guard = configured.then(|| host.guard.clone());
                if command_route {
                    store.launch.kind = "claude".into();
                    store.launch.command = Some("wrapper".into());
                    fake.command_route = true;
                }
                let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
                let guard = lane_guard_dir(&task.launch).unwrap();
                assert!(guard.join("launchctl").exists());
                for (name, script) in ssh_guard_scripts(&guard, &host.guard) {
                    let path = guard.join(name);
                    assert_eq!(path.exists(), configured, "{name}");
                    if configured {
                        assert_eq!(fs::read_to_string(&path).unwrap(), script);
                        let mode = fs::metadata(&path).unwrap().permissions().mode();
                        assert_eq!(mode & 0o777, 0o555, "{name}");
                    }
                }
            }
        }
    }

    /// The accidental stub write must fail before any byte of the fake
    /// target changes; the wrapper must preserve argv and the exit code.
    #[test]
    fn lane_herdr_proxy_is_read_only_and_forwards_arguments_and_status() {
        let (sandbox, mut store, _fake) = fixture();
        fs::create_dir_all(&store.launch.cwd).unwrap();
        let binary = sandbox.0.join("fake herdr's binary");
        let source = "#!/bin/sh\nfor arg in \"$@\"; do printf '<%s>\\n' \"$arg\"; done\nexit 23\n";
        crate::usage::test_scripts::write_script(&binary, source, 0o700);
        let original_binary = fs::read(&binary).unwrap();
        store
            .launch
            .environment
            .retain(|(key, _)| key != "HERDR_BIN_PATH");
        store.launch.environment.push((
            "HERDR_BIN_PATH".into(),
            binary.to_string_lossy().into_owned(),
        ));
        write_lane_herdr_proxy(&store.launch).unwrap();
        let guard = install_lane_guard(&store.launch).unwrap();
        let wrapper = guard.join(LANE_HERDR_FILE);
        assert!(!wrapper.starts_with(&store.launch.cwd));
        assert_eq!(
            fs::symlink_metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o555
        );
        let original = fs::read(&wrapper).unwrap();
        // Root bypasses Unix mode bits. The mode assertion above still
        // applies when the build host runs tests as root.
        if mv_core::proc::current_uid() != 0 {
            let error = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&wrapper)
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        }
        assert_eq!(fs::read(&wrapper).unwrap(), original);
        let output = Command::new(&wrapper)
            .args(["agent", "list", "two words", "it's", "", "$(false); *"])
            .env_clear()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(
            output.stdout,
            b"<agent>\n<list>\n<two words>\n<it's>\n<>\n<$(false); *>\n"
        );
        assert_eq!(fs::read(&binary).unwrap(), original_binary);
        // A bare Herdr token keeps PATH lookup with the guard prepended.
        let bin = sandbox.0.join("path-bin");
        fs::create_dir(&bin).unwrap();
        crate::usage::test_scripts::write_script(&bin.join("herdr"), source, 0o700);
        store
            .launch
            .environment
            .retain(|(key, _)| key != "HERDR_BIN_PATH");
        store
            .launch
            .environment
            .push(("HERDR_BIN_PATH".into(), "herdr".into()));
        write_lane_herdr_proxy(&store.launch).unwrap();
        let output = Command::new(&wrapper)
            .arg("from-PATH")
            .env_clear()
            .env("PATH", std::env::join_paths([&guard, &bin]).unwrap())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(output.stdout, b"<from-PATH>\n");
    }

    #[test]
    fn dispatch_binds_the_herdr_proxy_in_both_launch_routes() {
        for command_route in [false, true] {
            let (sandbox, mut store, mut fake) = fixture();
            let binary = sandbox.0.join("isolated-herdr");
            if command_route {
                store.launch.command = Some("wrapper".into());
                fake.command_route = true;
                fake.composer_kind = Some("codex");
            }
            let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            let guard = lane_guard_dir(&task.launch).unwrap();
            let wrapper = guard.join(LANE_HERDR_FILE);
            let binding = format!("HERDR_BIN_PATH={}", wrapper.display());
            assert_eq!(
                task.launch.environment,
                store
                    .launch
                    .environment
                    .iter()
                    .cloned()
                    .chain([
                        ("MULTIVERSE_TASK_ID".into(), task.launch.task_id.clone()),
                        ("MULTIVERSE_PROJECT".into(), "sandbox".into()),
                    ])
                    .collect::<Vec<_>>()
            );
            let profile: toml_edit::DocumentMut = task
                .launch
                .native_args
                .iter()
                .find(|arg| arg.starts_with("permissions.fleet.filesystem="))
                .unwrap()
                .parse()
                .unwrap();
            let state = sandbox.0.join("runtime");
            assert!(guard.starts_with(&state));
            assert_eq!(
                profile["permissions"]["fleet"]["filesystem"][state.to_str().unwrap()].as_str(),
                Some("read")
            );
            // `writer's lane` cannot sit in a deny glob, so the profile lists
            // the lane's existing siblings, the original binary included.
            assert_eq!(
                profile["permissions"]["fleet"]["filesystem"][binary.to_str().unwrap()].as_str(),
                Some("deny")
            );
            let splits = fake.called("pane", "split");
            assert!(splits[0].argv.contains(&binding));
            assert!(!splits[0]
                .argv
                .iter()
                .any(|arg| arg.contains(binary.to_str().unwrap())));
            if command_route {
                let line =
                    command_launch_line(&task.launch.cwd, "wrapper", &task.launch.native_args)
                        .unwrap();
                let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
                assert_eq!(script, guarded_launch_script(&task.launch, &line));
                // Only that deny may name the binary: the same script without
                // the profile argument never does, and nothing binds it.
                let other_args: Vec<String> = task
                    .launch
                    .native_args
                    .iter()
                    .filter(|arg| !arg.starts_with("permissions.fleet.filesystem="))
                    .cloned()
                    .collect();
                let other_line =
                    command_launch_line(&task.launch.cwd, "wrapper", &other_args).unwrap();
                assert!(!guarded_launch_script(&task.launch, &other_line)
                    .contains(binary.to_str().unwrap()));
                assert!(!script.split("HERDR_BIN_PATH=").skip(1).any(|value| value
                    .trim_start_matches(['\'', '"'])
                    .starts_with(binary.to_str().unwrap())));
            }
            // Restore the wrapper even when pane/user startup inherited
            // the original path. No fake or real Herdr is executed here.
            let output = Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "{} && printf '%s' \"$HERDR_BIN_PATH\"",
                        lane_guard_setup_line(&guard)
                    ),
                ])
                .env_clear()
                .env("HOME", &sandbox.0)
                .env("HERDR_BIN_PATH", &binary)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, wrapper.to_string_lossy().as_bytes());
            let hooks = LaneGuardHooks::resolve(&guard, binary.clone(), None);
            for (name, script, _) in lane_guard_startup_scripts(&guard, &hooks) {
                assert!(
                    script.contains(&format!(
                        "HERDR_BIN_PATH={}\n",
                        quote(&wrapper.to_string_lossy())
                    )),
                    "{name}"
                );
                // The hooks name the original only to recognise it.
                let quoted = quote(&binary.to_string_lossy());
                assert_eq!(script.contains(&quoted), name != "lane-env.sh", "{name}");
                assert!(
                    !script.contains(&format!("HERDR_BIN_PATH={quoted}")),
                    "{name}"
                );
            }
            // Reinstalling startup guards on a retry leaves the proxy's
            // read-only mode and original target intact. Prune removes it.
            let original = fs::read(&wrapper).unwrap();
            install_lane_guard(&task.launch).unwrap();
            assert_eq!(fs::read(&wrapper).unwrap(), original);
            assert_eq!(
                fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
                0o555
            );
            assert!(remove_lane_guard(
                &sandbox.0.join("runtime"),
                &task.launch.project_root,
                &task.launch.task_id
            )
            .unwrap());
            assert!(!wrapper.exists());
        }
    }

    /// Card `20261220-b-b69dd6`: both launch routes write the guard
    /// (`0700` directory, `0755` wrappers naming `/bin/launchctl`) in
    /// isolated fleet state, and `launch.sh`'s first line puts it
    /// first on `PATH`. Falsifier: skip `install_lane_guard` in either
    /// route and its half fails.
    #[test]
    fn dispatch_installs_the_lane_guard_on_both_routes() {
        let check_guard = |launch: &PreparedLaunch| {
            let guard = lane_guard_dir(launch).unwrap();
            assert!(!guard.starts_with(&launch.cwd));
            assert!(guard.starts_with(
                launch
                    .environment
                    .iter()
                    .find(|(key, _)| key == "MULTIVERSE_STATE_DIR")
                    .unwrap()
                    .1
                    .as_str()
            ));
            assert!(!task_dir(launch).join(LANE_GUARD_DIR).exists());
            let meta = fs::symlink_metadata(&guard).unwrap();
            assert!(meta.is_dir());
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
            for name in ["launchctl", "systemctl", "launchd"] {
                let mode = fs::metadata(guard.join(name)).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o755, "{name} mode {mode:o}");
            }
            assert!(fs::read_to_string(guard.join("launchctl"))
                .unwrap()
                .contains("real='/bin/launchctl'\n"));
            guard
        };

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper".into());
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let guard = check_guard(&task.launch);
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert_eq!(
            script.lines().next().unwrap(),
            lane_guard_setup_line(&guard)
        );

        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let guard = check_guard(&task.launch);
        let runs = fake.called("pane", "run");
        assert!(
            runs[0].argv[4].ends_with(&format!(" && {}", lane_guard_setup_line(&guard))),
            "{}",
            runs[0].argv[4]
        );
    }

    #[test]
    fn lane_guard_missing_or_relative_launch_state_refuses_both_routes() {
        for command_route in [false, true] {
            for state in [None, Some("relative-state")] {
                let (_sandbox, mut store, mut fake) = fixture();
                store
                    .launch
                    .environment
                    .retain(|(key, _)| key != "MULTIVERSE_STATE_DIR");
                if let Some(value) = state {
                    store
                        .launch
                        .environment
                        .push(("MULTIVERSE_STATE_DIR".into(), value.into()));
                }
                if command_route {
                    store.launch.command = Some("wrapper".into());
                    fake.command_route = true;
                }
                let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("lane guard requires an absolute MULTIVERSE_STATE_DIR"),
                    "{error}"
                );
                assert!(fake.called("agent", "start").is_empty());
                assert!(fake.called("pane", "run").is_empty());
                assert!(!task_dir(&store.launch).join(LANE_GUARD_DIR).exists());
            }
        }
    }

    #[test]
    fn lane_guard_installs_and_removes_through_a_symlinked_state_ancestor() {
        let (sandbox, mut store, _fake) = fixture();
        let real = sandbox.0.join("real");
        let link = sandbox.0.join("link");
        fs::create_dir_all(real.join("state")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let state = link.join("state");
        store.launch.environment = vec![(
            "MULTIVERSE_STATE_DIR".into(),
            state.to_string_lossy().into_owned(),
        )];

        let guard = install_lane_guard(&store.launch).unwrap();
        assert!(guard.starts_with(real.join("state/lane-guard")));
        assert_eq!(guard.canonicalize().unwrap(), guard);
        assert!(guard.join("launchctl").is_file());
        assert!(
            remove_lane_guard(&state, &store.launch.project_root, &store.launch.task_id).unwrap()
        );
        assert!(!guard.exists());
        assert!(real.join("state").is_dir());
        assert!(
            !remove_lane_guard(&state, &store.launch.project_root, &store.launch.task_id).unwrap()
        );
    }

    #[test]
    fn lane_guard_install_and_removal_refuse_symlinks_at_or_below_guard_root() {
        for depth in [0, 1, 2] {
            let (sandbox, mut store, _fake) = fixture();
            let state = sandbox.0.join("runtime");
            let root = state.join("lane-guard");
            let guard = lane_guard_dir(&store.launch).unwrap();
            let linked = match depth {
                0 => root.clone(),
                1 => root.join(
                    guard
                        .strip_prefix(&root)
                        .unwrap()
                        .components()
                        .next()
                        .unwrap(),
                ),
                _ => guard.clone(),
            };
            let target = sandbox.0.join("target");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("launchctl"), "unchanged").unwrap();
            fs::create_dir_all(linked.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &linked).unwrap();
            // Reach the trusted state through a symlink as well. Only this
            // prefix may be resolved; resolving the whole guard would escape.
            let state_link = sandbox.0.join("state-link");
            std::os::unix::fs::symlink(&state, &state_link).unwrap();
            store.launch.environment = vec![(
                "MULTIVERSE_STATE_DIR".into(),
                state_link.to_string_lossy().into_owned(),
            )];

            let error = install_lane_guard(&store.launch).unwrap_err();
            assert!(
                error.to_string().contains("not a real directory"),
                "{error}"
            );
            assert!(remove_lane_guard(
                &state_link,
                &store.launch.project_root,
                &store.launch.task_id
            )
            .is_err());
            assert!(fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                fs::read_to_string(target.join("launchctl")).unwrap(),
                "unchanged"
            );
            assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        }
    }

    #[test]
    fn lane_guard_install_and_removal_refuse_unresolvable_state() {
        let (sandbox, mut store, _fake) = fixture();
        let state = sandbox.0.join("missing-state");
        store.launch.environment = vec![(
            "MULTIVERSE_STATE_DIR".into(),
            state.to_string_lossy().into_owned(),
        )];
        let error = install_lane_guard(&store.launch).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot canonicalize lane guard state directory"),
            "{error}"
        );
        let error = remove_lane_guard(&state, &store.launch.project_root, &store.launch.task_id)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot canonicalize lane guard state directory"),
            "{error}"
        );
        assert!(!state.exists());
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;
    use crate::runner::test_support::fixture;

    #[test]
    fn lane_herdr_proxy_refuses_a_guard_inside_the_worktree() {
        let (_sandbox, mut store, _fake) = fixture();
        let state = store.launch.cwd.join("state");
        fs::create_dir_all(&state).unwrap();
        store
            .launch
            .environment
            .retain(|(key, _)| key != "MULTIVERSE_STATE_DIR");
        store.launch.environment.push((
            "MULTIVERSE_STATE_DIR".into(),
            state.to_string_lossy().into_owned(),
        ));
        let error = write_lane_herdr_proxy(&store.launch).unwrap_err();
        assert!(
            error.to_string().contains("outside the worktree"),
            "{error}"
        );
        assert!(!state.join("lane-guard").exists());
    }

    #[test]
    fn lane_guard_namespaces_projects_with_the_same_task_id() {
        let (_sandbox, store, _fake) = fixture();
        let first = lane_guard_dir(&store.launch).unwrap();
        let mut second = store.launch.clone();
        second.project_root = second.project_root.join("other-project");
        assert_ne!(first, lane_guard_dir(&second).unwrap());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::runner::platform::{task_dir, write_launch_script};
    use crate::runner::test_support::fixture;

    /// An empty guard would pass for a guard, so nothing at all may appear.
    #[test]
    fn windows_refuses_every_guard_writer_and_creates_nothing() {
        let (sandbox, store, _fake) = fixture();
        let launch = &store.launch;
        fs::create_dir_all(&launch.cwd).unwrap();
        let dir = lane_guard_dir(launch).unwrap();
        let hooks = LaneGuardHooks::resolve(&dir, PathBuf::from("herdr"), None);
        let ssh = SshGuard {
            build_host: None,
            production: Vec::new(),
            ssh: PathBuf::from("ssh"),
            scp: PathBuf::from("scp"),
            sftp: PathBuf::from("sftp"),
        };
        for refused in [
            install_lane_guard(launch).map(|_| ()),
            write_lane_guard(&dir, &LaneGuardBinaries::for_host(&dir), &hooks),
            write_ssh_guard(&dir, &ssh),
            write_lane_herdr_proxy(launch),
            write_launch_script(launch, "agent").map(|_| ()),
        ] {
            let error = refused.unwrap_err().to_string();
            assert!(error.contains("not supported on Windows yet"), "{error}");
        }
        let state = sandbox.0.join("runtime");
        assert!(!state.join("lane-guard").exists());
        assert!(!task_dir(launch).exists());
        // Cleanup still works, and says that there was nothing to remove.
        assert!(!remove_lane_guard(&state, &launch.project_root, &launch.task_id).unwrap());
    }
}
