//! What a pane starts on Windows, as data in a private file.
//!
//! Herdr types a line into the shell of the pane, and each shell reads such a
//! line by rules of its own. So the line is a constant: it names two variables
//! and nothing else. The program, its arguments and its environment are in the
//! file that one of the variables names, and `multiverse lane-run` passes them
//! to Windows without a shell.
//!
//! The file can hold credentials, in the values of variables. No message here
//! repeats one.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use mv_core::proc::environment_name_eq;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The hidden subcommand that reads a launch file and starts its program.
pub const LANE_RUN: &str = "lane-run";
/// The variable that names the launch file.
pub const LANE_FILE_ENV: &str = "MV_LANE_FILE";
/// The variable that names our own program, for the line in the pane.
pub const LANE_PROGRAM_ENV: &str = "MV_LANE_PROGRAM";

/// Raise it with every change that an older `lane-run` would get wrong.
const SCHEMA: u64 = 1;
/// The longest variable, as `NAME=value` and a NUL, in UTF-16 units.
/// Microsoft: [Environment Variables](https://learn.microsoft.com/en-us/windows/win32/procthread/environment-variables).
const MAX_VARIABLE: usize = 32_767;

/// The line to type into a pane whose shell is PowerShell, 5.1 or later.
pub fn powershell_lane_line() -> String {
    format!("& $env:{LANE_PROGRAM_ENV} {LANE_RUN}")
}

/// The line to type into a pane whose shell is `cmd.exe`. It does not expand
/// the value of a variable a second time, so a `%` in it is only a `%`.
pub fn cmd_lane_line() -> String {
    format!("\"%{LANE_PROGRAM_ENV}%\" {LANE_RUN}")
}

/// Why a launch file or a process record was not written, read or used.
#[derive(Debug, thiserror::Error)]
pub enum LaneFileError {
    #[error("cannot read {}: {error}", .path.display())]
    Unreadable { path: PathBuf, error: io::Error },
    #[error("cannot write {}: {error}", .path.display())]
    Unwritable { path: PathBuf, error: io::Error },
    /// Others may have read or changed it.
    #[error("{} is not a private file: {error}", .path.display())]
    NotPrivate { path: PathBuf, error: io::Error },
    /// Only the place: the parser's own text can repeat a value.
    #[error("{} is damaged at line {line}, column {column}", .path.display())]
    Damaged {
        path: PathBuf,
        line: usize,
        column: usize,
    },
    #[error(
        "{} has version {found}, and this multiverse reads only version {known}",
        .path.display(),
        known = SCHEMA
    )]
    UnknownSchema { path: PathBuf, found: u64 },
    #[error("the program {} is not the full path of an .exe file", .0.display())]
    Program(PathBuf),
    #[error("the {what} {} is not a full path", .path.display())]
    NotAbsolute { what: &'static str, path: PathBuf },
    /// `PATH` separates folders by `;`, and not every program reads quotes.
    #[error("the guard folder {} cannot stand in PATH: it has a ';' or a '\"'", .0.display())]
    GuardName(PathBuf),
    /// Without it, the program would run unguarded.
    #[error("the guard folder {} is missing or cannot be looked at", .0.display())]
    GuardMissing(PathBuf),
    /// Cut at the `=` or NUL, since what follows may be a value.
    #[error("Windows cannot hold a variable with this name: it is empty, or has a '=' or a NUL after {0:?}")]
    VariableName(String),
    #[error("Windows cannot hold the value of the variable {0:?}: it has a NUL")]
    VariableValue(String),
    #[error("Windows cannot hold the variable {0:?}: it is longer than 32,767 characters")]
    VariableLength(String),
    #[error("the variable {0:?} is set twice; Windows ignores the case of a name")]
    VariableTwice(String),
}

/// One start of a program in a pane.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneLaunch {
    /// The full path of an `.exe` file.
    pub program: PathBuf,
    /// The arguments, without the program's name.
    pub args: Vec<String>,
    /// The folder the program starts in.
    pub cwd: PathBuf,
    /// Variables to set, over those the pane has. This comes after `remove`.
    pub set: Vec<(String, String)>,
    /// Variables of the pane that the program does not get.
    pub remove: Vec<String>,
    /// The folder that comes first in the program's `PATH`.
    pub guard: PathBuf,
    /// Where `lane-run` writes its [`LaneProcess`].
    pub record: PathBuf,
}

/// Leaves out the values of the variables. The arguments are shown.
impl fmt::Debug for LaneLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set: Vec<_> = self.set.iter().map(|(name, _)| shown(name)).collect();
        let remove: Vec<_> = self.remove.iter().map(|name| shown(name)).collect();
        f.debug_struct("LaneLaunch")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("set", &set)
            .field("remove", &remove)
            .field("guard", &self.guard)
            .field("record", &self.record)
            .finish()
    }
}

impl LaneLaunch {
    /// Write the launch to `path` as a private file, over what is there. The
    /// folder must exist. What [`Self::read`] would refuse is refused here,
    /// before anything is written.
    ///
    /// This is not atomic: after an error the file may be cut short, which
    /// `read` refuses. So tell nobody about the file before this returns.
    pub fn write(&self, path: &Path) -> Result<(), LaneFileError> {
        self.check()?;
        let unwritable = |error| LaneFileError::Unwritable {
            path: path.to_owned(),
            error,
        };
        let text = versioned(self).map_err(unwritable)?;
        let mut file = mv_core::private::open_file(path, false).map_err(unwritable)?;
        file.set_len(0)
            .and_then(|()| file.write_all(&text))
            .and_then(|()| file.sync_all())
            .map_err(unwritable)
    }

    /// Read a launch that [`Self::write`] wrote. Refused are a file that others
    /// may read or change, another version, a program that is not the full path
    /// of an `.exe` file, and variables that Windows cannot hold.
    ///
    /// Whether the program and the folders exist is not asked here.
    pub fn read(path: &Path) -> Result<Self, LaneFileError> {
        let launch: Self = read_versioned(path)?;
        launch.check()?;
        Ok(launch)
    }

    fn check(&self) -> Result<(), LaneFileError> {
        let is_exe = self
            .program
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
        if !is_exe || !self.program.is_absolute() {
            return Err(LaneFileError::Program(self.program.clone()));
        }
        for (what, path) in [
            ("working folder", &self.cwd),
            ("guard folder", &self.guard),
            ("process record", &self.record),
        ] {
            if !path.is_absolute() {
                let path = path.clone();
                return Err(LaneFileError::NotAbsolute { what, path });
            }
        }
        if self.guard.to_string_lossy().contains([';', '"']) {
            return Err(LaneFileError::GuardName(self.guard.clone()));
        }
        for name in self.set.iter().map(|(name, _)| name).chain(&self.remove) {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(LaneFileError::VariableName(shown(name).to_owned()));
            }
        }
        for (index, (name, value)) in self.set.iter().enumerate() {
            if value.contains('\0') {
                return Err(LaneFileError::VariableValue(name.clone()));
            }
            // The `=` and the NUL count too.
            if name.encode_utf16().count() + value.encode_utf16().count() + 2 > MAX_VARIABLE {
                return Err(LaneFileError::VariableLength(name.clone()));
            }
            if self.set[..index]
                .iter()
                .any(|(earlier, _)| environment_name_eq(earlier, name))
            {
                return Err(LaneFileError::VariableTwice(name.clone()));
            }
        }
        Ok(())
    }

    /// The program as a [`Command`] for [`mv_core::proc::lane::Lane::run`]. Its
    /// environment is that of this process with the changes of the launch, the
    /// guard folder first in `PATH`, and never [`LANE_FILE_ENV`] or
    /// [`LANE_PROGRAM_ENV`], even if the launch sets them.
    ///
    /// The guard folder must exist. What is in it is not checked.
    pub fn command(&self) -> Result<Command, LaneFileError> {
        if !self.guard.is_dir() {
            return Err(LaneFileError::GuardMissing(self.guard.clone()));
        }
        let mut command = Command::new(&self.program);
        command.args(&self.args).current_dir(&self.cwd);
        for name in &self.remove {
            command.env_remove(name);
        }
        for (name, value) in &self.set {
            command.env(name, value);
        }
        command
            .env("PATH", self.guarded_path())
            .env_remove(LANE_FILE_ENV)
            .env_remove(LANE_PROGRAM_ENV);
        Ok(command)
    }

    /// The guard folder and then the `PATH` that the program would have had.
    fn guarded_path(&self) -> OsString {
        let is_path = |name: &str| environment_name_eq(name, "PATH");
        let rest = match self.set.iter().find(|(name, _)| is_path(name)) {
            Some((_, value)) => Some(OsString::from(value)),
            None if self.remove.iter().any(|name| is_path(name)) => None,
            None => std::env::var_os("PATH"),
        };
        let mut path = self.guard.clone().into_os_string();
        // An empty entry would be the current folder to some programs.
        if let Some(rest) = rest.filter(|rest| !rest.is_empty()) {
            path.push(";");
            path.push(rest);
        }
        path
    }
}

/// Which process is the `lane-run` of a lane: whoever wants to end it compares
/// both values, since Windows gives the number to another process later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneProcess {
    pub pid: u32,
    /// When Windows created the process, in units of 100 nanoseconds since 1601
    /// (UTC). More digits than a JSON reader keeps that knows only floats.
    pub created: u64,
}

impl LaneProcess {
    /// This process itself.
    pub fn current() -> io::Result<Self> {
        let own = mv_core::proc::lane::own_process()?;
        Ok(Self {
            pid: own.id,
            created: own.created,
        })
    }

    /// Write the record to `path` as a private file, in one step: a reader sees
    /// the whole old one or the whole new one. The folder must exist.
    pub fn write(&self, path: &Path) -> Result<(), LaneFileError> {
        versioned(self)
            .and_then(|text| mv_core::atomic::write_atomic(path, &text))
            .map_err(|error| LaneFileError::Unwritable {
                path: path.to_owned(),
                error,
            })
    }

    /// Read the record at `path`. It says which process wrote it, not that this
    /// process still runs. A missing record is [`LaneFileError::Unreadable`]:
    /// it does not prove that nothing runs.
    pub fn read(path: &Path) -> Result<Self, LaneFileError> {
        read_versioned(path)
    }
}

/// The part of a file that every version has.
#[derive(Deserialize)]
struct Version {
    schema: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Versioned<T> {
    schema: u64,
    content: T,
}

fn versioned(content: &impl Serialize) -> io::Result<Vec<u8>> {
    let schema = SCHEMA;
    Ok(serde_json::to_vec(&Versioned { schema, content })?)
}

fn read_versioned<T: DeserializeOwned>(path: &Path) -> Result<T, LaneFileError> {
    let path_buf = || path.to_owned();
    let unreadable = |error: io::Error| {
        // Ours has no Windows code; "access denied" by Windows has one, and says
        // nothing about who else may read the file.
        let refused = matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
        );
        let path = path_buf();
        if refused && error.raw_os_error().is_none() {
            LaneFileError::NotPrivate { path, error }
        } else {
            LaneFileError::Unreadable { path, error }
        }
    };
    let mut text = Vec::new();
    mv_core::secure_open::open_private_regular(path)
        .and_then(|mut file| file.read_to_end(&mut text))
        .map_err(unreadable)?;
    let damaged = |error: serde_json::Error| LaneFileError::Damaged {
        path: path_buf(),
        line: error.line(),
        column: error.column(),
    };
    // Alone first: another version may have another content.
    let Version { schema } = serde_json::from_slice(&text).map_err(damaged)?;
    if schema != SCHEMA {
        return Err(LaneFileError::UnknownSchema {
            path: path_buf(),
            found: schema,
        });
    }
    let file: Versioned<T> = serde_json::from_slice(&text).map_err(damaged)?;
    Ok(file.content)
}

/// What a message may say of a name that can be a whole `NAME=value`.
fn shown(name: &str) -> &str {
    name.split(['=', '\0']).next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_core::atomic::create_owner_read_write_only;
    use mv_core::test_support::private_tempdir;
    use std::ffi::OsStr;
    use std::fs;

    const SECRET: &str = "s3cret-value";

    fn launch(dir: &Path) -> LaneLaunch {
        LaneLaunch {
            program: dir.join("vendor.exe"),
            args: vec!["--flag".into()],
            cwd: dir.to_owned(),
            set: vec![("TOKEN".into(), SECRET.into())],
            remove: vec!["OLD".into()],
            guard: dir.to_owned(),
            record: dir.join("record.json"),
        }
    }

    /// The refusal of a private file with this text.
    fn refusal(dir: &Path, name: &str, text: &str) -> LaneFileError {
        let path = dir.join(name);
        create_owner_read_write_only(&path, text.as_bytes()).unwrap();
        LaneLaunch::read(&path).unwrap_err()
    }

    /// Fails if a line has anything a shell would read in its own way, or names
    /// another variable than `lane-run` removes.
    #[test]
    fn the_typed_lines_are_constant() {
        assert_eq!(powershell_lane_line(), "& $env:MV_LANE_PROGRAM lane-run");
        assert_eq!(cmd_lane_line(), "\"%MV_LANE_PROGRAM%\" lane-run");
        assert_eq!(LANE_FILE_ENV, "MV_LANE_FILE");
    }

    /// Fails if text is changed on its way through the file, if a longer older
    /// file shows through, or if the file is not private.
    #[test]
    fn a_launch_is_read_as_it_was_written() {
        let dir = private_tempdir();
        let path = dir.path().join("launch.json");
        let mut written = launch(dir.path());
        written.args = vec!["x".repeat(5000)];
        written.write(&path).unwrap();
        written.args = [
            "",
            "two words",
            "\"",
            r"\",
            "%PATH% $env:X",
            "\u{2019}\u{201c}",
            "\u{1f980}\n",
        ]
        .map(String::from)
        .to_vec();
        written.set.push(("EMPTY".into(), String::new()));
        written.write(&path).unwrap();
        assert!(LaneLaunch::read(&path).unwrap() == written);
        mv_core::secure_open::open_private_regular(&path).unwrap();
    }

    /// Fails if a file is used that others could have written, or if a missing
    /// one is called the same.
    #[test]
    fn a_file_that_is_not_private_is_refused() {
        let dir = private_tempdir();
        let good = dir.path().join("good.json");
        launch(dir.path()).write(&good).unwrap();
        // An ordinary file in an ordinary folder gets the access list of that
        // folder, not one of its own.
        let loose_dir = tempfile::tempdir().unwrap();
        let loose = loose_dir.path().join("loose.json");
        fs::write(&loose, fs::read(&good).unwrap()).unwrap();
        let error = LaneLaunch::read(&loose).unwrap_err();
        assert!(matches!(error, LaneFileError::NotPrivate { .. }), "{error}");
        let error = LaneLaunch::read(&dir.path().join("missing")).unwrap_err();
        assert!(matches!(error, LaneFileError::Unreadable { .. }), "{error}");
    }

    /// Fails if a file of another version is read, or is called damaged because
    /// its content is not known here.
    #[test]
    fn an_unknown_version_is_refused_by_its_number() {
        let dir = private_tempdir();
        let error = refusal(dir.path(), "new", r#"{"schema":2,"other":[]}"#);
        assert!(
            matches!(error, LaneFileError::UnknownSchema { found: 2, .. }),
            "{error}"
        );
        let error = refusal(dir.path(), "none", "{}");
        assert!(matches!(error, LaneFileError::Damaged { .. }), "{error}");
    }

    /// Fails if a damaged file is quoted in the message. The parser would do it:
    /// here a string stands where a list belongs.
    #[test]
    fn a_damaged_file_is_not_quoted() {
        let dir = private_tempdir();
        let text = format!(r#"{{"schema":1,"content":{{"set":"{SECRET}"}}}}"#);
        let error = refusal(dir.path(), "damaged", &text);
        assert!(matches!(error, LaneFileError::Damaged { .. }), "{error}");
        assert!(!format!("{error} {error:?}").contains(SECRET), "{error}");
    }

    /// Fails if a program is accepted that Windows would look for, or would give
    /// to another program to read. Each is written by hand, since `write`
    /// refuses it too.
    #[test]
    fn only_the_full_path_of_an_exe_is_a_program() {
        let dir = private_tempdir();
        for (index, program) in [
            "claude.exe",
            r"bin\claude.exe",
            r"C:claude.exe",
            r"\bin\claude.exe",
            r"C:\bin\claude.cmd",
            r"C:\bin\claude",
            r"C:\bin\claude.exe.",
            "",
        ]
        .into_iter()
        .enumerate()
        {
            let mut launch = launch(dir.path());
            launch.program = program.into();
            let text = String::from_utf8(versioned(&launch).unwrap()).unwrap();
            let error = refusal(dir.path(), &index.to_string(), &text);
            assert!(matches!(error, LaneFileError::Program(_)), "{program}");
            let path = dir.path().join("unwritten");
            launch.write(&path).unwrap_err();
            assert!(!path.exists(), "{program}");
        }
        let mut launch = launch(dir.path());
        launch.program = r"C:\bin\CLAUDE.EXE".into();
        launch.check().unwrap();
    }

    /// Fails if a name or a value is accepted that would be cut, or would become
    /// another variable, or if a message repeats a value.
    #[test]
    fn variables_that_windows_cannot_hold_are_refused() {
        let dir = private_tempdir();
        let check = |set: &[(&str, &str)], remove: &[&str]| {
            let mut launch = launch(dir.path());
            let own = |text: &&str| (*text).to_owned();
            launch.set = set.iter().map(|(n, v)| (own(n), own(v))).collect();
            launch.remove = remove.iter().map(own).collect();
            let result = launch.check();
            if let Err(error) = &result {
                let text = format!("{error} {error:?} {launch:?}");
                assert!(!text.contains(SECRET), "{text}");
            }
            result
        };
        let joined = format!("NAME={SECRET}");
        let cut = format!("NAME\0{SECRET}");
        for name in ["", "=C:", &joined, &cut] {
            for result in [check(&[(name, SECRET)], &[]), check(&[], &[name])] {
                let error = result.unwrap_err();
                assert!(matches!(error, LaneFileError::VariableName(_)), "{error}");
            }
        }
        let value = format!("{SECRET}\0");
        let error = check(&[("NAME", &value)], &[]).unwrap_err();
        assert!(matches!(error, LaneFileError::VariableValue(_)), "{error}");
        let error = check(&[("Name", SECRET), ("NAME", SECRET)], &[]).unwrap_err();
        assert!(matches!(error, LaneFileError::VariableTwice(_)), "{error}");
        let longest = "x".repeat(MAX_VARIABLE - 3);
        check(&[("N", &longest)], &["N"]).unwrap();
        let error = check(&[("NA", &longest)], &[]).unwrap_err();
        assert!(matches!(error, LaneFileError::VariableLength(_)), "{error}");
    }

    /// Fails if a path that depends on the present folder is accepted, or a
    /// guard folder that `PATH` would split.
    #[test]
    fn folders_and_the_record_are_full_paths() {
        let dir = private_tempdir();
        let change: [fn(&mut LaneLaunch); 3] = [
            |launch| launch.cwd = "lane".into(),
            |launch| launch.guard = "guard".into(),
            |launch| launch.record = "record.json".into(),
        ];
        for change in change {
            let mut launch = launch(dir.path());
            change(&mut launch);
            let error = launch.check().unwrap_err();
            assert!(
                matches!(error, LaneFileError::NotAbsolute { .. }),
                "{error}"
            );
        }
        let mut launch = launch(dir.path());
        launch.guard = dir.path().join("a;b");
        let error = launch.check().unwrap_err();
        assert!(matches!(error, LaneFileError::GuardName(_)), "{error}");
    }

    /// Fails if the guard folder is not first, if the program keeps one of the
    /// two variables of the pane, or if a missing guard is passed over.
    #[test]
    fn the_guard_comes_first_and_the_variables_of_the_pane_go() {
        let dir = private_tempdir();
        let guard = dir.path().join("guard");
        let mut launch = launch(dir.path());
        launch.guard = guard.clone();
        let error = launch.command().unwrap_err();
        assert!(matches!(error, LaneFileError::GuardMissing(_)), "{error}");
        fs::create_dir(&guard).unwrap();
        launch.set.push(("mv_lane_file".into(), "x".into()));

        let guarded = |rest: Option<&OsStr>| {
            let mut path = guard.clone().into_os_string();
            if let Some(rest) = rest {
                path.push(";");
                path.push(rest);
            }
            path
        };
        let value = |launch: &LaneLaunch, name: &str| {
            launch
                .command()
                .unwrap()
                .get_envs()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.map(OsStr::to_owned))
        };
        assert_eq!(value(&launch, LANE_FILE_ENV), Some(None));
        assert_eq!(value(&launch, LANE_PROGRAM_ENV), Some(None));
        assert_eq!(value(&launch, "TOKEN"), Some(Some(SECRET.into())));
        let own = std::env::var_os("PATH").unwrap();
        assert_eq!(value(&launch, "PATH"), Some(Some(guarded(Some(&own)))));
        launch.remove.push("path".into());
        assert_eq!(value(&launch, "PATH"), Some(Some(guarded(None))));
        launch.set.push(("Path".into(), r"C:\own".into()));
        let expected = guarded(Some(OsStr::new(r"C:\own")));
        assert_eq!(value(&launch, "PATH"), Some(Some(expected)));
    }

    /// Fails if a digit of the time is lost, or if no record looks like one.
    #[test]
    fn a_process_record_keeps_both_numbers() {
        let dir = private_tempdir();
        let path = dir.path().join("record.json");
        let error = LaneProcess::read(&path).unwrap_err();
        assert!(matches!(error, LaneFileError::Unreadable { .. }), "{error}");
        let record = LaneProcess {
            pid: u32::MAX,
            created: u64::MAX - 1,
        };
        record.write(&path).unwrap();
        assert_eq!(LaneProcess::read(&path).unwrap(), record);
        let own = LaneProcess::current().unwrap();
        own.write(&path).unwrap();
        assert_eq!(LaneProcess::read(&path).unwrap(), own);
        assert_eq!(own.pid, std::process::id());
    }
}
