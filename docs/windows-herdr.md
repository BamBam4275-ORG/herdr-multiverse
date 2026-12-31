# Herdr client on Windows

`mv-herdr` runs a native Herdr executable through
`mv_core::proc::GroupChild` and `mv_win::JobChild`. This covers the client
crate and its fake executable. It does not establish native Windows support
for the rest of Multiverse or for commands typed into a pane's shell.

## Launching the client

With `MV_TEST_FORBID_REAL_HERDR` enabled, `run::run` refuses Windows binary
names matching `herdr` or `herdr.exe`, ignoring case, including the final
component of an explicit path. Ordinary Win32 trailing dots and spaces are
also recognized. A test fake must have another name. Unix keeps its original
rule: only the exact bare token `herdr` is refused.

A bare name resolves an executable through the existing `JobChild` resolver;
relative PATH entries and the current folder are excluded. An explicit path
can select a file in that folder. Batch shims are refused. `MissingBinary`
includes the underlying reason: `program not found` for lookup failure, or
`a .bat or .cmd file cannot be started directly` for a batch shim. Its general
installation/PATH advice remains, including for a refused shim.

Herdr environment names use Windows' case-insensitive ordinal comparison,
through `mv_core::proc::environment_name_eq` and
`environment_name_has_prefix`. The `HERDR_SOCKET_PATH` exception applies
only to commands marked `is_herdr`; other `HERDR_*` names are removed.
`argv::in_herdr_pane` uses the same comparison for an explicit environment
map. Values, CLI options and JSON field names remain case sensitive.

## Arguments and limits

Arguments go directly to the executable. They are not interpreted by a shell.
The encoded command line may contain at most 32,767 UTF-16 code units,
including executable name, separating spaces, quoting, escaping and final
NUL. `mv_win::process::command_line` checks that exact encoding before any
process starts. `run::run` surfaces its `InvalidInput` through `MissingBinary`,
with a message naming the limit. This preserves the existing error variants.

The unbounded text surfaces in `argv.rs` include `agent_prompt` text/briefs,
`pane_run` scripts, workspace/tab/pane labels, agent rename/start names,
`agent_start` native arguments, and repeated environment values in
`pane_split`, `workspace_create` and `tab_create`. `pane_run_fits` checks each
line only, so a many-line script can still exceed the Windows total. Other
builders also take unchecked target IDs, sources, paths or repeated options;
the process-level limit covers their total too.

The [Herdr CLI reference](https://herdr.dev/tui/docs/cli-reference/#agents)
documents prompt text as a positional argument, with no prompt file/stdin
option. [Herdr discussion 4861](https://github.com/herdrdev/herdr/discussions/4861)
requests both forms. This is documentation evidence, not a test of an
installed Herdr version. `HerdrCommand::stdin` remains available to callers;
no builder changes how it sends text.

## Output and cleanup

On Windows, `run::run` converts CRLF to LF once for `pane read` and
`agent read`, before returning screen text. Standalone CR, ANSI controls,
JSON replies from other commands and stderr remain intact. This keeps
byte-based consumers such as `mv_cli::commands::workers::content_hash` from
treating a transport line ending as a different screen. Unix output is
unchanged. Envelope/listing parsers already accept JSON whitespace and
`CommandResult::message` trims surrounding whitespace.

A timeout ends the Windows job, including its descendants. There is no Unix
TERM/graceful-shutdown promise. Processes started by another service, such as
WMI, are outside the ordinary child/job relationship.

## Tests and evidence

`crates/mv-herdr/tests/run.rs` uses Cargo's compiled `fake-herdr`, copied
under this checkout's ignored `target/fake-herdr/`. Each copy reads an
adjacent `.runner.json` response file. The mv-cli tests use the same program
in place of shell scripts: a file with a `rules` key answers each call by its
arguments (`crates/mv-herdr/src/bin/fake-herdr/rules.rs`), and can keep what
the call read on its standard input.
`crates/mv-cli/tests/activity_worktrees_accounts.rs` also runs mail and
worktree maintenance commands with this sandbox. Windows looks for `curl`
beside the program that starts it, then in the system folder, which has one,
and only then on `PATH`. So the empty-PATH notify helper gives every `curl`
the address of a port that nothing listens on, the test of a truly missing
curl stays Unix-only, and `crates/mv-cli/tests/notify_delivery.rs` starts a
copy of `multiverse` from the folder of its `curl` stand-in.
General subprocess
assertions run on both platforms, including JSON classification, output caps,
stdin, retries, argv bytes and line endings. ETXTBSY, executable mode bits, Unix `ps` states,
process groups and zombies remain platform gated with reasons in the tests.
The `/bin/sh` quoting round trip remains Unix-only and belongs to the pane
shell work.

Windows tests assert exact argv round trips, rejection before a trace can be
written, the last legal command-line unit, mixed-case environment handling,
PATH versus cwd lookup, invalid images and batch diagnostics. A grandchild
opens a socket and sends a readiness byte; after timeout, EOF/reset proves
it stopped. A missing readiness byte fails the test instead of silently
skipping the cleanup assertion.

These new tests do not assert access-denied behavior or symlink privileges,
so GitHub's administrator account cannot grant them a false pass that way.
They still need a real Windows run. They do not establish non-NTFS behavior,
non-administrator access-control behavior, vendor CLI argument parsing, or
support for the rest of the workspace. The separate `mv-core`/`mv-win`
security tests retain their own administrator/NTFS limitations.

Microsoft references:

- [CreateProcessW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw)
  specifies the Unicode command-line limit and batch-file interpreter rule.
- [Parsing C command-line arguments](https://learn.microsoft.com/en-us/cpp/c-language/parsing-c-command-line-arguments)
  describes quote and backslash handling. The integration test checks the
  actual Rust child's argv, rather than assuming every executable uses it.
- [CompareStringOrdinal](https://learn.microsoft.com/en-us/windows/win32/api/stringapiset/nf-stringapiset-comparestringordinal)
  supplies the case comparison already used by the Windows process layer.
- [Job objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
  describes child membership and the WMI exception.
