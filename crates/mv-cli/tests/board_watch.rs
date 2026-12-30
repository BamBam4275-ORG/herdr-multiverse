//! Real watch process in a PTY, with a fake Herdr parked inside a refresh.
//! Python supplies portable PTY/termios access without unsafe Rust.

// Unix only: the watch runs in a pseudo-terminal and is ended by signals.
#![cfg(unix)]

#[test]
fn watch_restores_terminal_and_quits_during_blocked_refresh() {
    let output = std::process::Command::new("python3")
        .args(["-c", PTY_TEST, env!("CARGO_BIN_EXE_multiverse")])
        .output()
        .expect("run Python PTY regression");
    assert!(
        output.status.success(),
        "PTY regression failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

const PTY_TEST: &str = r#"
import errno, fcntl, json, os, pathlib, pty, select, signal, struct
import subprocess, sys, tempfile, termios, time

# Deadlines guard hangs; restoration and quit-before-release are asserted below.
STEP_TIMEOUT = 15

# Like a shell, this session leader keeps the controlling terminal alive
# until the test has checked the board child's terminal restoration.
LEADER = """
import os, pathlib, subprocess, sys, time
root = pathlib.Path(os.environ['WATCH_FIXTURE'])
parent_pid = int(sys.argv[1])
deadline = time.monotonic() + 120
p = subprocess.Popen(sys.argv[2:])
try:
    (root / 'pid.tmp').write_text(str(p.pid))
    (root / 'pid.tmp').rename(root / 'pid')
    while p.poll() is None:
        if (os.getppid() != parent_pid or (root / 'leader-exit').exists()
                or time.monotonic() >= deadline):
            break
        time.sleep(0.01)
    else:
        (root / 'rc.tmp').write_text(str(p.returncode))
        (root / 'rc.tmp').rename(root / 'rc')
        while not (root / 'leader-exit').exists():
            if os.getppid() != parent_pid or time.monotonic() >= deadline:
                break
            time.sleep(0.01)
finally:
    if p.poll() is None:
        p.kill()
    p.wait(timeout=15)
"""


class Board:
    def __init__(self, leader, root):
        self.leader, self.root = leader, root
        self.pid, self.returncode = None, None

    def wait_for_pid(self):
        deadline = time.monotonic() + STEP_TIMEOUT
        while not (self.root / 'pid').exists():
            assert self.leader.poll() is None, 'terminal leader exited before publishing board pid'
            assert time.monotonic() < deadline, 'terminal leader never published board pid'
            time.sleep(0.01)
        self.pid = int((self.root / 'pid').read_text())

    def poll(self):
        if self.returncode is None and (self.root / 'rc').exists():
            self.returncode = int((self.root / 'rc').read_text())
        assert self.leader.poll() is None, 'terminal leader exited before terminal checks'
        return self.returncode

    def close(self):
        try:
            # Startup may have failed before wait_for_pid returned.
            if self.pid is None and (self.root / 'pid').exists():
                self.pid = int((self.root / 'pid').read_text())
            if self.pid is not None and not (self.root / 'rc').exists():
                try:
                    os.kill(self.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        finally:
            (self.root / 'leader-exit').touch()
            try:
                self.leader.wait(timeout=STEP_TIMEOUT)
            except subprocess.TimeoutExpired:
                self.leader.kill()
                self.leader.wait(timeout=STEP_TIMEOUT)
                raise


binary = sys.argv[1]
for action, expected in [(signal.SIGTERM, 143), (signal.SIGINT, 130),
                         (signal.SIGHUP, 129), (b'\x03', 0), (b'q', 0), (b'\x1b', 0)]:
    with tempfile.TemporaryDirectory(prefix='mv-board-watch-') as tmp:
        root = pathlib.Path(tmp)
        home, config, state, project = [root / n for n in ('home', 'config', 'state', 'project')]
        for directory in (home, config, state, project):
            directory.mkdir()
        (project / '.multiverse').mkdir()
        config_path = config / 'config.toml'
        config_path.write_text('[projects.demo]\npath = ' + json.dumps(str(project)) + '\n')
        fake = root / 'fake-herdr'
        fake.write_text('''#!/usr/bin/env python3
import os, pathlib, sys, time
root = pathlib.Path(os.environ['WATCH_FIXTURE'])
if sys.argv[1:] == ['agent', 'list']:
    count = root / 'count'
    n = int(count.read_text()) + 1 if count.exists() else 1
    count.write_text(str(n))
    if n > 1:
        (root / 'blocked').touch()
        # Last-resort orphan guard, well beyond the driver's per-step deadlines.
        deadline = time.monotonic() + 120
        while not (root / 'release').exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        (root / 'finished').touch()
    try:
        print('{"result":{"agents":[]}}')
        sys.stdout.flush()
    except BrokenPipeError:
        os._exit(0)
elif sys.argv[1:] == ['workspace', 'list']:
    print('{"result":{"workspaces":[]}}')
else:
    sys.exit(98)
''')
        fake.chmod(0o700)
        env = {'PATH': os.environ.get('PATH', os.defpath), 'HOME': str(home),
               'XDG_CONFIG_HOME': str(config), 'XDG_STATE_HOME': str(state),
               'HERDR_BIN_PATH': str(fake), 'HERDR_PLUGIN_CONFIG_DIR': str(config),
               'HERDR_PLUGIN_STATE_DIR': str(state), 'MULTIVERSE_CONFIG': str(config_path),
               'MULTIVERSE_STATE_DIR': str(state), 'MULTIVERSE_READ_ONLY': '1',
               'MULTIVERSE_TEST_CWD_PROBE': 'none', 'TERM': 'xterm-256color',
               'WATCH_FIXTURE': str(root)}
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 120, 0, 0))
        before = termios.tcgetattr(slave)
        chunks = bytearray()
        proc = None
        def attach_tty():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        def drain(timeout):
            if select.select([master], [], [], timeout)[0]:
                try:
                    chunks.extend(os.read(master, 65536))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
        try:
            proc = Board(subprocess.Popen(
                [sys.executable, '-c', LEADER, str(os.getpid()), binary,
                 'board', '--all', '--watch', '0.1', '--read-only'],
                cwd=project, env=env, stdin=slave, stdout=slave, stderr=slave,
                preexec_fn=attach_tty), root)
            proc.wait_for_pid()
            deadline = time.monotonic() + STEP_TIMEOUT
            while not (root / 'blocked').exists():
                drain(0.02)
                assert proc.poll() is None, ('watch exited before refresh', proc.returncode, bytes(chunks))
                assert time.monotonic() < deadline, ('render never blocked', bytes(chunks))
            assert not (root / 'finished').exists(), 'fake must still be blocked'
            drain(0)
            assert b'\x1b[?1049h' in chunks, ('alternate screen never entered', bytes(chunks))
            assert termios.tcgetattr(slave) != before, 'watch never entered raw mode'
            if isinstance(action, bytes):
                os.write(master, action)
            else:
                os.kill(proc.pid, action)
            deadline = time.monotonic() + STEP_TIMEOUT
            while proc.poll() is None and time.monotonic() < deadline:
                drain(0.01)
            assert proc.poll() is not None, ('quit waited on blocked render', action)
            assert proc.returncode == expected, (action, proc.returncode, bytes(chunks))
            assert not (root / 'finished').exists(), 'quit must precede releasing the render'
            for _ in range(10):
                drain(0)
            assert b'\x1b[?1049l' in chunks, ('primary screen not restored', action, bytes(chunks))
            assert b'\x1b[?25h' in chunks, ('cursor not shown', action, bytes(chunks))
            assert termios.tcgetattr(slave) == before, ('termios not restored', action)
        finally:
            try:
                (root / 'release').touch()
                try:
                    if proc is not None:
                        proc.close()
                finally:
                    if (root / 'blocked').exists():
                        deadline = time.monotonic() + STEP_TIMEOUT
                        while not (root / 'finished').exists() and time.monotonic() < deadline:
                            time.sleep(0.02)
                        assert (root / 'finished').exists(), 'fake Herdr failed to finish after release'
            finally:
                os.close(slave)
                os.close(master)
"#;
