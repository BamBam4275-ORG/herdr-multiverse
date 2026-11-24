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

fn watch_loop<B>(
    terminal: &mut Terminal<B>,
    source: &mut impl BoardSource,
    tick: Duration,
) -> io::Result<()>
where
    B: Backend,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    watch_loop_with(
        terminal,
        source,
        tick,
        |timeout| {
            if event::poll(timeout)? {
                Ok(Some(event::read()?))
            } else {
                Ok(None)
            }
        },
        std::time::Instant::now,
    )
}

fn watch_loop_with<B>(
    terminal: &mut Terminal<B>,
    source: &mut impl BoardSource,
    tick: Duration,
    mut read_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
    mut now: impl FnMut() -> std::time::Instant,
) -> io::Result<()>
where
    B: Backend,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let (lines, fingerprint) = source.poll();
    draw(terminal, &lines)?;
    let mut last_fingerprint = Some(fingerprint);
    let mut next_refresh = now() + tick;
    loop {
        // Never wait more than 1s for an event even when `tick` is much
        // longer, so q/Esc/Ctrl-C and a resize stay responsive instead of
        // being stuck behind a long refresh interval.
        let timeout = Duration::from_secs(1).min(next_refresh.saturating_duration_since(now()));
        if let Some(ev) = read_event(timeout)? {
            match classify_event(&ev) {
                WatchAction::Quit => return Ok(()),
                WatchAction::Resize => last_fingerprint = None,
                WatchAction::Ignore => {}
            }
        }
        let (lines, fingerprint) = source.poll();
        let current = now();
        if redraw_due(last_fingerprint, fingerprint, current >= next_refresh) {
            draw(terminal, &lines)?;
            last_fingerprint = Some(fingerprint);
            next_refresh = current + tick;
        }
    }
}

fn redraw_due(last: Option<Fingerprint>, current: Fingerprint, interval_elapsed: bool) -> bool {
    interval_elapsed || should_redraw(last, current)
}

/// Restores cooked mode, the primary screen, and the cursor on every
/// exit path — including a panic inside `watch_loop` — so a failed
/// `disable_raw_mode` cannot skip `LeaveAlternateScreen` the way the
/// previous `?` chain did.
struct TerminalRestore;

impl Drop for TerminalRestore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
    }
}

/// Run the `--watch` loop against a real terminal: an alternate screen,
/// crossterm event polling on `tick`, and `q`/Esc/Ctrl-C to quit. Restores
/// the terminal on the way out even if `source` or the draw call errors.
pub fn run(mut source: impl BoardSource, tick: Duration) -> io::Result<()> {
    enable_raw_mode()?;
    let _restore = TerminalRestore;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    watch_loop(&mut terminal, &mut source, tick)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn row10_watch_paints_before_waiting_for_the_first_event() {
        use crossterm::event::KeyEvent;
        use std::cell::Cell;
        let polls = Cell::new(0);
        struct Source<'a>(&'a Cell<usize>);
        impl BoardSource for Source<'_> {
            fn poll(&mut self) -> (Vec<String>, Fingerprint) {
                self.0.set(self.0.get() + 1);
                (vec!["first frame".into()], 1)
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(40, 5)).unwrap();
        watch_loop_with(
            &mut terminal,
            &mut Source(&polls),
            Duration::from_secs(300),
            |timeout| {
                assert!(polls.get() > 0, "first frame must be painted immediately");
                assert!(
                    timeout <= Duration::from_secs(1),
                    "probe at least once a second"
                );
                Ok(Some(Event::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE,
                ))))
            },
            std::time::Instant::now,
        )
        .unwrap();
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
        for (w, h) in [(1u16, 1u16), (2, 2), (400, 3)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let lines: Vec<String> = vec!["BLOCKED".into(), "(none)".into()];
            draw(&mut terminal, &lines).unwrap();
        }
    }
}
