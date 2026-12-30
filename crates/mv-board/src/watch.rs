//! `board --watch`: a ratatui view driven by a crossterm poll loop.
//!
//! Still pure rendering — this module takes a [`BoardSource`] the caller
//! implements (wrapping whatever `mv-state`/`mv-engine`/Herdr reads the CLI
//! lane needs) and never touches `.multiverse/` itself. The one-shot
//! `board` command stays the plain text report from [`crate::render`]; this
//! module just re-prints those same lines into a ratatui `Paragraph` inside
//! an alternate screen (turning their SGR color codes into cell styles,
//! since a `Paragraph` prints escape bytes as literal text), and redraws on state changes or the refresh interval —
//! never merely because elapsed-time text or quota numbers
//! ticked over (callers are expected to exclude those from the fingerprint,
//! the same exclusion `board.py`'s `watch_fingerprint` makes).

use std::io;
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;
use ratatui::Terminal;

/// Opaque fingerprint of "what would change the screen". Two polls with
/// the same fingerprint must not redraw.
pub type Fingerprint = u64;

/// A watch loop's data source. `mv-board` defines the trait; a real
/// implementation (reading tasks/backlog/Herdr state) belongs to the CLI
/// lane, same as the one-shot renderer's inputs.
pub trait BoardSource {
    /// Produce the next frame's lines and a fingerprint of the state they
    /// came from.
    fn poll(&mut self) -> (Vec<String>, Fingerprint);
}

/// True when `current` differs from the last fingerprint drawn — the
/// loop's entire "redraw only on change" rule, pulled out so it's testable
/// without a real terminal.
pub fn should_redraw(last: Option<Fingerprint>, current: Fingerprint) -> bool {
    last != Some(current)
}

/// Apply one SGR parameter list (the `1;31` in `ESC[1;31m`) to `style`.
/// Covers what the board emits (reset, bold, 30–37/90–97) plus the
/// other common attribute, background and 256/truecolor forms; unknown
/// codes are ignored rather than printed.
fn apply_sgr(style: Style, params: &str) -> Style {
    let codes: Vec<u16> = params.split(';').map(|p| p.parse().unwrap_or(0)).collect();
    let mut style = style;
    let mut i = 0;
    while i < codes.len() {
        let code = codes[i];
        match code {
            0 => style = Style::default(),
            1 => style = style.add_modifier(Modifier::BOLD),
            2 => style = style.add_modifier(Modifier::DIM),
            3 => style = style.add_modifier(Modifier::ITALIC),
            4 => style = style.add_modifier(Modifier::UNDERLINED),
            7 => style = style.add_modifier(Modifier::REVERSED),
            22 => style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => style = style.remove_modifier(Modifier::ITALIC),
            24 => style = style.remove_modifier(Modifier::UNDERLINED),
            27 => style = style.remove_modifier(Modifier::REVERSED),
            30..=37 => style = style.fg(ansi_color(code - 30)),
            39 => style = style.fg(Color::Reset),
            40..=47 => style = style.bg(ansi_color(code - 40)),
            49 => style = style.bg(Color::Reset),
            90..=97 => style = style.fg(ansi_color(code - 90 + 8)),
            100..=107 => style = style.bg(ansi_color(code - 100 + 8)),
            38 | 48 => {
                let color = match codes.get(i + 1) {
                    Some(5) => {
                        let color = codes.get(i + 2).map(|&n| Color::Indexed(n as u8));
                        i += 2;
                        color
                    }
                    Some(2) => {
                        let rgb = codes.get(i + 2..i + 5);
                        i += 4;
                        rgb.map(|c| Color::Rgb(c[0] as u8, c[1] as u8, c[2] as u8))
                    }
                    _ => None,
                };
                if let Some(color) = color {
                    style = if code == 38 {
                        style.fg(color)
                    } else {
                        style.bg(color)
                    };
                }
            }
            _ => {}
        }
        i += 1;
    }
    style
}

/// The 16 ANSI colors, indexed 0–7 normal and 8–15 bright.
fn ansi_color(index: u16) -> Color {
    match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        _ => Color::White,
    }
}

/// Turn board text carrying SGR escapes into styled ratatui [`Text`].
///
/// A ratatui `Paragraph` does not interpret ANSI: handed a raw
/// `ESC[92m`, it draws `[92m` as literal cells. This splits the text on
/// `\n` into lines, carries the active style across them the way a
/// terminal would, and drops every other escape sequence (non-SGR CSI,
/// OSC/DCS strings) instead of drawing it.
fn sgr_text(text: &str) -> Text<'static> {
    let mut lines = Vec::new();
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut style = Style::default();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                if !run.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut run), style));
                }
                lines.push(Line::from(std::mem::take(&mut spans)));
            }
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                let mut params = String::new();
                let mut fin = None;
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        fin = Some(c);
                        break;
                    }
                    params.push(c);
                }
                if fin == Some('m') {
                    let next = apply_sgr(style, &params);
                    if next != style && !run.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut run), style));
                    }
                    style = next;
                }
            }
            '\u{1b}' => crate::layout::skip_after_esc(&mut chars),
            other => run.push(other),
        }
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, style));
    }
    lines.push(Line::from(spans));
    Text::from(lines)
}

/// Render `lines` as one `Paragraph` filling the frame, with their SGR
/// escapes turned into cell styles (see `sgr_text`).
///
/// `ratatui` 0.30 made `Backend::Error` an associated type rather than
/// fixing it to `io::Error` (`TestBackend`'s is `Infallible`), so this
/// maps whatever the backend returns into an `io::Error` rather than
/// widening every caller's return type to a generic error.
pub fn draw<B>(terminal: &mut Terminal<B>, lines: &[String]) -> io::Result<()>
where
    B: Backend,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let text = sgr_text(&lines.join("\n"));
    terminal
        .draw(|frame| {
            let paragraph = Paragraph::new(text);
            frame.render_widget(paragraph, frame.area());
        })
        .map_err(io::Error::other)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchAction {
    Quit,
    Resize,
    Ignore,
}

fn classify_event(event: &Event) -> WatchAction {
    match event {
        Event::Key(key) => {
            if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                WatchAction::Quit
            } else {
                WatchAction::Ignore
            }
        }
        Event::Resize(_, _) => WatchAction::Resize,
        _ => WatchAction::Ignore,
    }
}

#[cfg(test)]
fn is_quit(event: &Event) -> bool {
    classify_event(event) == WatchAction::Quit
}

// Only this thread owns the terminal. The worker owns all source state and
// sends completed frames; quitting never waits for a blocked source to return.
//
// `draw_frame` is the loop's only terminal write ([`draw`] in [`run`]), passed
// in so a test can record every frame drawn. `poll_every` is the cadence of
// fresh renders between redraw decisions.
//
// A resize never repaints the previous frame: its lines were laid out for the
// old size (the CLI's source probes the terminal width at the start of each
// render). It asks the worker for a fresh render at once and forces that
// frame to draw. A render already in flight when the resize lands may have
// probed the old size, so its frame is dropped and another is requested.
fn watch_loop_with(
    mut draw_frame: impl FnMut(&[String]) -> io::Result<()>,
    mut source: impl BoardSource + Send + 'static,
    tick: Duration,
    poll_every: Duration,
    mut read_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
    signal: impl Fn() -> Option<i32>,
) -> io::Result<Option<i32>> {
    use std::sync::mpsc::{self, TryRecvError};
    use std::time::Instant;

    let (request, requests) = mpsc::sync_channel(1);
    let (frames, ready) = mpsc::sync_channel(1);
    // Deliberately detached: a scoped thread or join on quit would hang
    // behind a slow filesystem/subprocess read. No terminal writes here.
    let _worker = std::thread::Builder::new()
        .name("board-render".into())
        .spawn(move || {
            while requests.recv().is_ok() {
                let frame =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.poll()));
                let panicked = frame.is_err();
                if frames.send(frame).is_err() || panicked {
                    break;
                }
            }
        })?;
    request.send(()).map_err(io::Error::other)?;
    let mut pending = true;
    // The in-flight render predates the latest resize: drop its frame.
    let mut stale = false;
    let mut last_fingerprint = None;
    let mut next_refresh = Instant::now();
    let mut next_poll = Instant::now();
    loop {
        if let Some(signal) = signal() {
            return Ok(Some(signal));
        }
        if let Some(ev) = read_event(Duration::from_millis(50))? {
            match classify_event(&ev) {
                WatchAction::Quit => return Ok(None),
                WatchAction::Resize => {
                    last_fingerprint = None;
                    if pending {
                        stale = true;
                    } else {
                        next_poll = Instant::now();
                    }
                }
                WatchAction::Ignore => {}
            }
        }
        match ready.try_recv() {
            Ok(Ok((lines, fingerprint))) => {
                pending = false;
                let current = Instant::now();
                if std::mem::take(&mut stale) {
                    next_poll = current;
                } else {
                    if redraw_due(last_fingerprint, fingerprint, current >= next_refresh) {
                        draw_frame(&lines)?;
                        last_fingerprint = Some(fingerprint);
                        next_refresh = current + tick;
                    }
                    next_poll = current + poll_every;
                }
            }
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(TryRecvError::Disconnected) => {
                return Err(io::Error::other("board render worker disconnected"));
            }
            Err(TryRecvError::Empty) => {}
        }
        if !pending && Instant::now() >= next_poll {
            request.send(()).map_err(io::Error::other)?;
            pending = true;
        }
    }
}

fn redraw_due(last: Option<Fingerprint>, current: Fingerprint, interval_elapsed: bool) -> bool {
    interval_elapsed || should_redraw(last, current)
}

/// The signals that end a watch.
#[cfg(unix)]
fn stop_signals() -> &'static [i32] {
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
    &[SIGINT, SIGTERM, SIGHUP]
}

/// The signals that end a watch: signal-hook has no SIGHUP on Windows.
#[cfg(windows)]
fn stop_signals() -> &'static [i32] {
    use signal_hook::consts::signal::{SIGINT, SIGTERM};
    &[SIGINT, SIGTERM]
}

/// Install before touching terminal modes, and keep installed until restoration
/// finishes. Signal handlers only set flags; all terminal IO runs normally here.
struct WatchSignals {
    received: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ids: Vec<signal_hook::SigId>,
}

impl WatchSignals {
    fn install() -> io::Result<Self> {
        let mut signals = Self {
            received: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ids: Vec::new(),
        };
        for &signal in stop_signals() {
            signals.ids.push(signal_hook::flag::register_usize(
                signal,
                std::sync::Arc::clone(&signals.received),
                signal as usize,
            )?);
        }
        Ok(signals)
    }

    fn received(&self) -> Option<i32> {
        let signal = self.received.load(std::sync::atomic::Ordering::SeqCst);
        (signal != 0).then_some(signal as i32)
    }
}

impl Drop for WatchSignals {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// Restores even when raw-mode entry or alternate-screen setup fails partway.
struct TerminalRestore;

impl Drop for TerminalRestore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
    }
}

/// Run watch with responsive input and an owned background source. Returns the
/// received termination signal, if any, after restoring the terminal. The CLI
/// maps it to exit status 128+signal. Normal key quits return `None`.
pub fn run(source: impl BoardSource + Send + 'static, tick: Duration) -> io::Result<Option<i32>> {
    let signals = WatchSignals::install()?;
    let outcome = with_raw_terminal(|| {
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        watch_loop_with(
            |lines| draw(&mut terminal, lines),
            source,
            tick,
            Duration::from_secs(1).min(tick),
            |timeout| {
                if event::poll(timeout)? {
                    Ok(Some(event::read()?))
                } else {
                    Ok(None)
                }
            },
            || signals.received(),
        )
    });
    // A signal may have arrived during cleanup or alongside a key/error.
    if let Some(signal) = signals.received() {
        return Ok(Some(signal));
    }
    outcome
}

// Arm restoration before enabling raw mode. In particular, failure in the
// following setup action must not strand a terminal after raw-mode entry.
fn with_raw_terminal<T>(action: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let _restore = TerminalRestore;
    enable_raw_mode()?;
    action()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn keys_quit_before_blocked_render_is_released() {
        use crossterm::event::KeyEvent;
        use std::sync::mpsc;
        for key in [
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            struct Blocked {
                entered: mpsc::Sender<()>,
                release: mpsc::Receiver<()>,
                finished: mpsc::Sender<()>,
                first: bool,
            }
            impl BoardSource for Blocked {
                fn poll(&mut self) -> (Vec<String>, Fingerprint) {
                    if self.first {
                        self.first = false;
                    } else {
                        self.entered.send(()).unwrap();
                        // Only the test can release this render, after observing quit.
                        let _ = self.release.recv();
                        let _ = self.finished.send(());
                    }
                    (vec!["first frame".into()], 1)
                }
            }
            let (entered, started) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            let (finished, rendered) = mpsc::channel();
            let (completed, quit) = mpsc::channel();
            let watcher = std::thread::spawn(move || {
                let mut terminal = Terminal::new(TestBackend::new(40, 5)).unwrap();
                let result = watch_loop_with(
                    |lines| draw(&mut terminal, lines),
                    Blocked {
                        entered,
                        release: wait,
                        finished,
                        first: true,
                    },
                    Duration::from_millis(1),
                    Duration::from_millis(1),
                    |timeout| {
                        if started.try_recv().is_ok() {
                            return Ok(Some(Event::Key(key)));
                        }
                        std::thread::sleep(timeout);
                        Ok(None)
                    },
                    || None,
                );
                let _ = completed.send((result, terminal));
            });
            // A hang guard, not a latency requirement. The render remains blocked
            // for the entire wait, regardless of how the threads are scheduled.
            let outcome = quit.recv_timeout(Duration::from_secs(15));
            let still_blocked = rendered.try_recv();
            // Release even on failure so a regressed watch can finish unwinding.
            let _ = release.send(());
            let (result, terminal) = outcome.expect("quit waited on blocked render");
            watcher.join().unwrap();
            assert_eq!(still_blocked, Err(mpsc::TryRecvError::Empty));
            assert_eq!(result.unwrap(), None);
            rendered
                .recv_timeout(Duration::from_secs(15))
                .expect("render did not finish after release");
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 0)].symbol(), "f", "first frame was drawn");
        }
    }

    // Invoked only by the PTY driver below, with an isolated environment.
    // Unix only: like its driver, which needs a pseudo terminal and termios.
    #[cfg(unix)]
    #[test]
    fn terminal_cleanup_child() {
        let Ok(mode) = std::env::var("MV_WATCH_CLEANUP_TEST") else {
            return;
        };
        match mode.as_str() {
            "early-error" => {
                // Inject failure precisely after raw entry, before alt-screen entry.
                assert!(with_raw_terminal(|| Err::<(), _>(io::Error::other("setup"))).is_err());
            }
            "error" => {
                assert!(with_raw_terminal(|| {
                    execute!(io::stdout(), EnterAlternateScreen)?;
                    Err::<(), _>(io::Error::other("input/draw"))
                })
                .is_err());
            }
            "panic" => {
                struct Panics;
                impl BoardSource for Panics {
                    fn poll(&mut self) -> (Vec<String>, Fingerprint) {
                        panic!("render panic");
                    }
                }
                run(Panics, Duration::from_secs(300)).unwrap();
            }
            _ => panic!("unknown cleanup test mode"),
        }
    }

    // Unix only: needs a pseudo terminal and termios.
    #[cfg(unix)]
    #[test]
    fn terminal_restores_after_setup_failure_error_and_render_panic() {
        let output = std::process::Command::new("python3")
            .args([
                "-c",
                r#"
import fcntl, os, pathlib, pty, select, struct, subprocess, sys, tempfile, termios, time
for mode in ('early-error', 'error', 'panic'):
    with tempfile.TemporaryDirectory(prefix='mv-watch-cleanup-') as tmp:
        root = pathlib.Path(tmp)
        for name in ('home', 'config', 'state', 'project'):
            (root / name).mkdir()
        fake = root / 'fake-herdr'
        fake.write_text('#!/bin/sh\nexit 99\n')
        fake.chmod(0o700)
        env = {'PATH': os.environ.get('PATH', os.defpath), 'HOME': str(root / 'home'),
               'HERDR_BIN_PATH': str(fake), 'HERDR_PLUGIN_CONFIG_DIR': str(root / 'config'),
               'HERDR_PLUGIN_STATE_DIR': str(root / 'state'), 'TERM': 'xterm-256color',
               'MV_WATCH_CLEANUP_TEST': mode, 'RUST_TEST_THREADS': '1'}
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 20, 80, 0, 0))
        before = termios.tcgetattr(slave)
        # Read modes back via the master: on macOS the session leader's exit
        # revokes its controlling tty, so the old slave fd fails with ENOTTY,
        # and reopening the slave resets its modes to defaults, hiding a leak.
        assert termios.tcgetattr(master) == before, 'master does not mirror slave modes'
        data = bytearray()
        child = None
        def attach():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        def drain(timeout):
            if select.select([master], [], [], timeout)[0]:
                data.extend(os.read(master, 65536))
        try:
            child = subprocess.Popen([sys.argv[1], '--exact', 'watch::tests::terminal_cleanup_child',
                                      '--nocapture'], stdin=slave, stdout=slave, stderr=slave,
                                     cwd=root / 'project', env=env, preexec_fn=attach)
            deadline = time.monotonic() + 10
            while child.poll() is None and time.monotonic() < deadline:
                drain(0.02)
            assert child.poll() is not None, ('cleanup child hung', mode, bytes(data))
            for _ in range(10):
                drain(0)
            assert child.returncode == (101 if mode == 'panic' else 0), (mode, bytes(data))
            assert b'\x1b[?1049l' in data, (mode, bytes(data))
            assert b'\x1b[?25h' in data, (mode, bytes(data))
            assert termios.tcgetattr(master) == before, ('raw mode leaked', mode)
            if mode != 'early-error':
                assert b'\x1b[?1049h' in data, ('alternate screen never entered', mode)
        finally:
            if child is not None:
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=5)
            os.close(slave)
            os.close(master)
"#,
            ])
            .arg(std::env::current_exe().unwrap())
            .output()
            .expect("run terminal cleanup PTY regression");
        assert!(
            output.status.success(),
            "terminal cleanup regression failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A resize asks for a fresh render at once (the regular poll here is
    /// an hour away) and draws it even though its fingerprint is unchanged;
    /// the previous frame is never repainted at the new size, and a render
    /// that probed the old size before a second resize landed is dropped.
    #[test]
    fn resize_draws_a_fresh_render_at_the_new_size_never_the_old_layout() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Instant;

        struct Probe {
            width: Arc<AtomicUsize>,
            polled: mpsc::Sender<usize>,
            hold: mpsc::Receiver<()>,
            polls: usize,
        }
        impl BoardSource for Probe {
            fn poll(&mut self) -> (Vec<String>, Fingerprint) {
                // Probe the size first, then do the slow read — the CLI
                // source's own order.
                let width = self.width.load(Ordering::SeqCst);
                self.polls += 1;
                let _ = self.polled.send(width);
                if self.polls == 2 {
                    let _ = self.hold.recv();
                }
                (vec![format!("w{width}")], 7)
            }
        }

        let width = Arc::new(AtomicUsize::new(40));
        let (polled_tx, polled) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        let source = Probe {
            width: Arc::clone(&width),
            polled: polled_tx,
            hold,
            polls: 0,
        };
        let drawn = Rc::new(RefCell::new(Vec::<String>::new()));
        let record = Rc::clone(&drawn);
        let mut probed = Vec::new();
        let mut step = 0;
        // A hang guard, not a latency requirement.
        let deadline = Instant::now() + Duration::from_secs(15);
        let hour = Duration::from_secs(3600);
        let result = watch_loop_with(
            |lines| {
                record.borrow_mut().push(lines.join("\n"));
                Ok(())
            },
            source,
            hour,
            hour,
            |timeout| {
                if Instant::now() > deadline {
                    return Ok(Some(Event::Key(KeyCode::Char('q').into())));
                }
                if let Ok(seen) = polled.recv_timeout(timeout) {
                    probed.push(seen);
                }
                let frames = drawn.borrow().len();
                Ok(match step {
                    0 if frames == 1 => {
                        step = 1;
                        width.store(30, Ordering::SeqCst);
                        Some(Event::Resize(30, 5))
                    }
                    1 if probed.len() == 2 => {
                        // Render two probed 30 and is still running.
                        step = 2;
                        width.store(20, Ordering::SeqCst);
                        release.send(()).unwrap();
                        Some(Event::Resize(20, 5))
                    }
                    2 if frames == 2 => Some(Event::Key(KeyCode::Char('q').into())),
                    _ => None,
                })
            },
            || None,
        );
        assert_eq!(result.unwrap(), None);
        assert_eq!(probed, vec![40, 30, 20], "renders requested on resize");
        assert_eq!(*drawn.borrow(), vec!["w40".to_string(), "w20".to_string()]);
    }

    #[test]
    fn row10_watch_redraws_on_interval_even_with_an_unchanged_fingerprint() {
        assert!(!redraw_due(Some(1), 1, false));
        assert!(redraw_due(Some(1), 1, true));
        assert!(redraw_due(Some(1), 2, false));
    }

    #[test]
    fn should_redraw_is_false_only_when_the_fingerprint_repeats() {
        assert!(should_redraw(None, 1));
        assert!(!should_redraw(Some(1), 1));
        assert!(should_redraw(Some(1), 2));
    }

    #[test]
    fn draw_never_panics_at_a_small_terminal_size() {
        let backend = TestBackend::new(20, 5);
        let mut terminal = Terminal::new(backend).unwrap();
        let lines: Vec<String> = vec!["BLOCKED".into(), "(none)".into()];
        draw(&mut terminal, &lines).unwrap();
    }

    #[test]
    fn draw_renders_the_first_line_into_the_buffer() {
        let backend = TestBackend::new(40, 5);
        let mut terminal = Terminal::new(backend).unwrap();
        draw(&mut terminal, &["hello board".to_string()]).unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..11).map(|x| buffer[(x, 0)].symbol()).collect();
        assert_eq!(row, "hello board");
    }

    #[test]
    fn is_quit_matches_q_and_esc_but_not_other_keys() {
        use crossterm::event::KeyEvent;
        let q = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let other = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(is_quit(&q));
        assert!(is_quit(&esc));
        assert!(is_quit(&ctrl_c));
        assert!(!is_quit(&other));
    }

    #[test]
    fn classify_event_treats_resize_as_a_forced_redraw_not_a_quit() {
        let resize = Event::Resize(40, 12);
        assert_eq!(classify_event(&resize), WatchAction::Resize);
        assert!(!is_quit(&resize));
    }

    #[test]
    fn draw_turns_sgr_into_cell_styles_not_literal_text() {
        use ratatui::style::Color;
        let mut terminal = Terminal::new(TestBackend::new(20, 2)).unwrap();
        draw(&mut terminal, &["\u{1b}[92mX\u{1b}[0m".to_string()]).unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..20).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(
            !row.contains("[92m"),
            "raw SGR leaked into the frame: {row:?}"
        );
        assert_eq!(buffer[(0, 0)].symbol(), "X");
        assert_eq!(buffer[(0, 0)].fg, Color::LightGreen);
    }

    #[test]
    fn sgr_text_maps_every_code_the_board_emits() {
        let text = sgr_text(
            "\u{1b}[1;31mBLOCKED\u{1b}[0m \u{1b}[93my\u{1b}[0m\u{1b}[95mm\u{1b}[0m\u{1b}[96mc\u{1b}[0mz",
        );
        assert_eq!(text.lines.len(), 1);
        let spans: Vec<(String, Style)> = text.lines[0]
            .spans
            .iter()
            .map(|s| (s.content.to_string(), s.style))
            .collect();
        assert_eq!(
            spans,
            vec![
                (
                    "BLOCKED".into(),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                ),
                (" ".into(), Style::default()),
                ("y".into(), Style::default().fg(Color::LightYellow)),
                ("m".into(), Style::default().fg(Color::LightMagenta)),
                ("c".into(), Style::default().fg(Color::LightCyan)),
                ("z".into(), Style::default()),
            ]
        );
    }

    #[test]
    fn sgr_text_carries_style_across_lines_and_drops_other_escapes() {
        let text = sgr_text("\u{1b}[92mone\ntwo\u{1b}[0m\nthree\u{1b}[2J\u{1b}]0;t\u{07}!");
        assert_eq!(text.lines.len(), 3);
        assert_eq!(text.lines[1].spans[0].content, "two");
        assert_eq!(text.lines[1].spans[0].style.fg, Some(Color::LightGreen));
        let last: String = text.lines[2]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(last, "three!");
        assert_eq!(text.lines[2].spans[0].style, Style::default());
    }

    #[test]
    fn apply_sgr_handles_extended_and_background_colors() {
        let base = Style::default();
        assert_eq!(apply_sgr(base, "38;5;208").fg, Some(Color::Indexed(208)));
        assert_eq!(apply_sgr(base, "48;2;1;2;3").bg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(apply_sgr(base, "38;5;208;1").add_modifier, Modifier::BOLD);
        assert_eq!(apply_sgr(base, "").fg, None);
        assert_eq!(apply_sgr(apply_sgr(base, "1;31"), "").fg, None);
    }

    #[test]
    fn draw_never_panics_at_a_1x1_or_very_wide_terminal() {
        for (w, h) in [
            (0u16, 0u16),
            (0, 1),
            (1, 0),
            (1, 1),
            (2, 2),
            (400, 3),
            (500, 1),
        ] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let lines: Vec<String> = vec!["BLOCKED".into(), "(none)".into()];
            draw(&mut terminal, &lines).unwrap();
        }
    }
}
