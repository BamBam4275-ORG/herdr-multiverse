//! `multiverse web`: a small page on this computer that shows the open
//! decision cards, the same ones as `pickers --decisions`. It only shows
//! them: there is no route that answers, records, sends or changes anything.
//!
//! The server is std's `TcpListener` and as little HTTP/1.1 as one page
//! needs. It listens on 127.0.0.1, on a port the system picks at each start,
//! and serves three fixed routes: the page, the exchange of the link's code
//! for a session token, and the cards as JSON.
//!
//! What keeps others out: the link carries a random code that works once and
//! for a minute; every request must name this very address and, when a browser
//! says where a request comes from, come from this page; and the cards need
//! the session token, which lives in the browser tab and never in a cookie,
//! since a browser sends those to every port of an address.
//!
//! What it does not keep out: a program that runs as this user. The link is
//! briefly visible to other programs of the same account, as an argument of
//! the command that opens it, and such a program can read the cards without
//! this page anyway. So the page keeps out other websites, other machines and
//! other accounts, not a program running as the user. One gap in that: where
//! a system shows every account the arguments of every process (Linux does,
//! unless /proc is mounted with `hidepid`), another account can also see the
//! link in the moment before the browser uses it. If it is quicker, the
//! browser is told that the link was already used. `--no-open` avoids this.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use clap::ArgMatches;
use mv_config::load::Config;

use super::board_data::herdr_binary;
use super::heavy::SignalFlags;
use super::pickers::{collect_decisions, hub_state, DecisionRow, HubState};
use crate::exit::Failure;

const PAGE: &str = include_str!("web.html");
/// Stands in [`PAGE`] where each reply puts its own nonce.
const NONCE_SLOT: &str = "{{nonce}}";
/// The request header that carries the session token.
const SESSION_HEADER: &str = "x-multiverse-session";

/// Wrong codes after which the right one is dead too.
const CODE_TRIES: u32 = 5;
const MAX_REQUEST_LINE: usize = 1024;
/// Room for the cookies other programs on 127.0.0.1 leave in the browser.
const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 256;
const MAX_CONNECTIONS: usize = 32;
/// How often the server looks for a connection, Ctrl-C and the idle limit.
const POLL: Duration = Duration::from_millis(50);

/// The time limits, so that tests need not wait for the real ones.
#[derive(Clone, Copy)]
struct Limits {
    /// How long the link's code works.
    code: Duration,
    /// How long the program runs without a request that a session made.
    idle: Duration,
    /// How long a client may take to send a request, and again to read the
    /// reply. For the whole of it, so sending a byte at a time gains nothing.
    transfer: Duration,
}

const LIMITS: Limits = Limits {
    code: Duration::from_secs(60),
    idle: Duration::from_secs(15 * 60),
    transfer: Duration::from_secs(5),
};

// --- secrets ---------------------------------------------------------------

/// 256 random bits as hex.
fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Every bit in which two equally long strings differ, folded into one byte.
/// It always reads both to their end, so the time it takes does not tell how
/// much of a guess was right.
fn difference(left: &[u8], right: &[u8]) -> u8 {
    left.iter().zip(right).fold(0, |seen, (left, right)| {
        std::hint::black_box(seen | (left ^ right))
    })
}

/// The link's code or the session token. It has no `Debug`, `Display` or
/// `PartialEq`, so it cannot end up in a message or in a quick comparison.
struct Secret(String);

impl Secret {
    fn matches(&self, given: &str) -> bool {
        given.len() == self.0.len() && difference(given.as_bytes(), self.0.as_bytes()) == 0
    }
}

struct Code {
    secret: Secret,
    dies: Instant,
    tries_left: u32,
}

/// Who may see the cards: whoever brings the code once, then that session.
struct Gate {
    code: Option<Code>,
    session: Option<Secret>,
    last_used: Instant,
}

impl Gate {
    /// The new session's token, if `given` is the code and it still works.
    fn exchange(&mut self, given: &str, now: Instant) -> io::Result<Option<String>> {
        let Some(code) = self.code.as_mut().filter(|code| now < code.dies) else {
            return Ok(None);
        };
        if !code.secret.matches(given) {
            code.tries_left -= 1;
            if code.tries_left == 0 {
                self.code = None;
            }
            return Ok(None);
        }
        let token = random_hex()?;
        self.code = None;
        self.session = Some(Secret(token.clone()));
        self.last_used = now;
        Ok(Some(token))
    }

    fn admits(&mut self, token: Option<&str>, now: Instant) -> bool {
        let admitted = match (&self.session, token) {
            (Some(session), Some(token)) => session.matches(token),
            _ => false,
        };
        if admitted {
            self.last_used = now;
        }
        admitted
    }

    fn code_waits(&self, now: Instant) -> bool {
        self.code.as_ref().is_some_and(|code| now < code.dies)
    }

    fn idle_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.last_used)
    }
}

// --- HTTP ------------------------------------------------------------------

/// A plain error reply. The text is fixed, so it cannot repeat anything the
/// request held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refusal {
    status: &'static str,
    text: &'static str,
}

const fn refusal(status: &'static str, text: &'static str) -> Refusal {
    Refusal { status, text }
}

const MALFORMED: Refusal = refusal("400 Bad Request", "This is not a request this page makes.");
const NOT_OURS: Refusal = refusal("403 Forbidden", "This request is not from this page.");
/// For a used, a wrong, an expired and a dead code alike.
const BAD_CODE: Refusal = refusal("403 Forbidden", "This link does not work, or not any more.");
const NO_SESSION: Refusal = refusal("403 Forbidden", "There is no session.");
const NOT_FOUND: Refusal = refusal("404 Not Found", "There is nothing here.");
const TOO_SLOW: Refusal = refusal("408 Request Timeout", "The request took too long.");
const LONG_BODY: Refusal = refusal("413 Content Too Large", "The request is too long.");
const LONG_LINE: Refusal = refusal("414 URI Too Long", "The request line is too long.");
const LONG_HEAD: Refusal = refusal(
    "431 Request Header Fields Too Large",
    "The request's headers are too long.",
);
const NO_RANDOM: Refusal = refusal(
    "500 Internal Server Error",
    "The system gave no random numbers.",
);
const NO_METHOD: Refusal = refusal("501 Not Implemented", "Only GET and POST are served.");

struct Reply {
    status: &'static str,
    kind: &'static str,
    /// Set on the page, whose own script and style may run.
    nonce: Option<String>,
    body: String,
}

impl Reply {
    fn ok(kind: &'static str, body: String) -> Self {
        Self {
            status: "200 OK",
            kind,
            nonce: None,
            body,
        }
    }

    fn page() -> io::Result<Self> {
        let nonce = random_hex()?;
        let body = PAGE.replace(NONCE_SLOT, &nonce);
        Ok(Self {
            nonce: Some(nonce),
            ..Self::ok("text/html; charset=utf-8", body)
        })
    }

    fn bytes(&self) -> Vec<u8> {
        let own = self.nonce.as_ref().map_or(String::new(), |nonce| {
            format!("script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; connect-src 'self'; ")
        });
        format!(
            "HTTP/1.1 {}\r\n\
             Content-Type: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             Cache-Control: no-store\r\n\
             Content-Security-Policy: default-src 'none'; {own}\
             frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n\
             Referrer-Policy: no-referrer\r\n\
             X-Content-Type-Options: nosniff\r\n\r\n{}",
            self.status,
            self.kind,
            self.body.len(),
            self.body
        )
        .into_bytes()
    }
}

impl From<Refusal> for Reply {
    fn from(refusal: Refusal) -> Self {
        Self {
            status: refusal.status,
            ..Self::ok("text/plain; charset=utf-8", format!("{}\n", refusal.text))
        }
    }
}

struct Request {
    method: String,
    target: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    /// What came after the headers in the same read.
    rest: Vec<u8>,
}

impl Request {
    /// A header sent twice is refused: two readers could each believe another
    /// one of the two.
    fn header(&self, name: &str) -> Result<Option<&str>, Refusal> {
        let mut values = self.headers.iter().filter(|(given, _)| given == name);
        match (values.next(), values.next()) {
            (value, None) => Ok(value.map(|(_, value)| value.as_str())),
            _ => Err(MALFORMED),
        }
    }
}

/// `Ok(None)` when nothing came at all: browsers open spare connections.
fn read_request(input: &mut impl Read) -> Result<Option<Request>, Refusal> {
    const END: &[u8] = b"\r\n\r\n";
    let mut seen = Vec::new();
    let mut looked_at = 0;
    let end = loop {
        // The end may lie across two reads.
        let from = usize::saturating_sub(looked_at, END.len() - 1);
        if let Some(at) = seen[from..].windows(END.len()).position(|part| part == END) {
            break from + at;
        }
        looked_at = seen.len();
        if seen.len() > MAX_REQUEST_LINE && !seen[..=MAX_REQUEST_LINE].contains(&b'\n') {
            return Err(LONG_LINE);
        }
        if seen.len() > MAX_HEAD {
            return Err(LONG_HEAD);
        }
        let mut chunk = [0u8; 4096];
        match input.read(&mut chunk) {
            Ok(0) if seen.is_empty() => return Ok(None),
            Ok(0) => return Err(MALFORMED),
            Ok(length) => seen.extend_from_slice(&chunk[..length]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) if seen.is_empty() => return Ok(None),
            Err(_) => return Err(TOO_SLOW),
        }
    };
    if end > MAX_HEAD {
        return Err(LONG_HEAD);
    }
    let rest = seen.split_off(end + END.len());
    let head = std::str::from_utf8(&seen[..end]).map_err(|_| MALFORMED)?;
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    if first.len() > MAX_REQUEST_LINE {
        return Err(LONG_LINE);
    }
    let words: Vec<&str> = first.split(' ').collect();
    let [method, target, "HTTP/1.1"] = words[..] else {
        return Err(MALFORMED);
    };
    let is_method = !method.is_empty() && method.bytes().all(|byte| byte.is_ascii_uppercase());
    if !is_method || target.is_empty() || target.contains(char::is_control) {
        return Err(MALFORMED);
    }
    let headers = lines.map(header_line).collect::<Result<_, _>>()?;
    Ok(Some(Request {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
        rest,
    }))
}

fn header_line(line: &str) -> Result<(String, String), Refusal> {
    let (name, value) = line.split_once(':').ok_or(MALFORMED)?;
    let is_name = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
    if !is_name || value.contains(|c: char| c.is_control() && c != '\t') {
        return Err(MALFORMED);
    }
    Ok((
        name.to_ascii_lowercase(),
        value.trim_matches([' ', '\t']).to_owned(),
    ))
}

/// The body, empty when none was announced. More than was announced is
/// refused: a connection carries one request.
fn read_body(input: &mut impl Read, request: &Request) -> Result<String, Refusal> {
    if request.header("transfer-encoding")?.is_some() {
        return Err(MALFORMED);
    }
    let length = match request.header("content-length")? {
        None => 0,
        Some(digits) if digits.bytes().all(|byte| byte.is_ascii_digit()) => {
            digits.parse::<usize>().map_err(|_| MALFORMED)?
        }
        Some(_) => return Err(MALFORMED),
    };
    if length > MAX_BODY {
        return Err(LONG_BODY);
    }
    let mut body = request.rest.clone();
    let missing = length.checked_sub(body.len()).ok_or(MALFORMED)?;
    let mut more = vec![0; missing];
    input
        .read_exact(&mut more)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => MALFORMED,
            _ => TOO_SLOW,
        })?;
    body.append(&mut more);
    String::from_utf8(body).map_err(|_| MALFORMED)
}

/// A connection that fails once `until` has passed, however the bytes trickle.
struct Timed<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl Timed<'_> {
    fn left(&self) -> io::Result<Option<Duration>> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(Some(left))
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        self.stream.read(bytes)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

// --- server ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopped {
    Asked,
    Idle,
}

struct Server {
    listener: TcpListener,
    port: u16,
    limits: Limits,
    gate: Mutex<Gate>,
    connections: AtomicUsize,
    /// Collects the cards, as JSON.
    cards: Box<dyn Fn() -> String + Send + Sync>,
}

/// One of the [`MAX_CONNECTIONS`]; dropping it frees the place.
struct Place(Arc<Server>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    /// The server, not yet serving, and the link that opens it once.
    fn bind(
        limits: Limits,
        cards: impl Fn() -> String + Send + Sync + 'static,
    ) -> io::Result<(Arc<Self>, String)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let code = random_hex()?;
        let link = format!("http://127.0.0.1:{port}/#{code}");
        let now = Instant::now();
        let gate = Gate {
            code: Some(Code {
                secret: Secret(code),
                dies: now + limits.code,
                tries_left: CODE_TRIES,
            }),
            session: None,
            last_used: now,
        };
        let server = Self {
            listener,
            port,
            limits,
            gate: Mutex::new(gate),
            connections: AtomicUsize::new(0),
            cards: Box::new(cards),
        };
        Ok((Arc::new(server), link))
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serve(self: &Arc<Self>, stop: impl Fn() -> bool) -> Stopped {
        loop {
            if stop() {
                return Stopped::Asked;
            }
            if self.gate().idle_for(Instant::now()) >= self.limits.idle {
                return Stopped::Idle;
            }
            match self.listener.accept() {
                Ok((stream, _)) => self.take(stream),
                // Nobody there, or a client that left before it was served.
                Err(_) => thread::sleep(POLL),
            }
        }
    }

    /// Serve `stream` on its own thread, or close it when too many are open.
    fn take(self: &Arc<Self>, stream: TcpStream) {
        let open = self.connections.fetch_add(1, Ordering::SeqCst);
        let place = Place(Arc::clone(self));
        if open >= MAX_CONNECTIONS {
            return;
        }
        // Without a thread the closure is dropped, and with it both.
        let _ = thread::Builder::new().spawn(move || place.0.talk(&stream));
    }

    /// One request, one reply. A client that is gone is nobody to tell.
    fn talk(&self, stream: &TcpStream) {
        // Some systems hand on the listener's own non-blocking mode.
        if stream.set_nonblocking(false).is_err() {
            return;
        }
        let mut timed = Timed {
            stream,
            until: Instant::now() + self.limits.transfer,
        };
        let reply = match self.reply(&mut timed) {
            Ok(Some(reply)) => reply,
            Ok(None) => return,
            Err(refusal) => refusal.into(),
        };
        timed.until = Instant::now() + self.limits.transfer;
        if timed.write_all(&reply.bytes()).is_err() || stream.shutdown(Shutdown::Write).is_err() {
            return;
        }
        // Closing on unread bytes would reset the connection and could take
        // the reply with it.
        let _ = io::copy(&mut timed.take(2 * MAX_HEAD as u64), &mut io::sink());
    }

    fn reply(&self, input: &mut impl Read) -> Result<Option<Reply>, Refusal> {
        let Some(request) = read_request(input)? else {
            return Ok(None);
        };
        if !self.is_own(&request)? {
            return Err(NOT_OURS);
        }
        let body = read_body(input, &request)?;
        match (request.method.as_str(), request.target.as_str()) {
            ("GET", _) if !body.is_empty() => Err(MALFORMED),
            // Without a session, since it holds no card.
            ("GET", "/") => Reply::page().map(Some).map_err(|_| NO_RANDOM),
            ("POST", "/session") => {
                let token = self.gate().exchange(&body, Instant::now());
                match token.map_err(|_| NO_RANDOM)? {
                    Some(token) => Ok(Some(Reply::ok("text/plain; charset=utf-8", token))),
                    None => Err(BAD_CODE),
                }
            }
            ("GET", "/cards") => {
                let token = request.header(SESSION_HEADER)?;
                if !self.gate().admits(token, Instant::now()) {
                    return Err(NO_SESSION);
                }
                Ok(Some(Reply::ok("application/json", (self.cards)())))
            }
            ("GET" | "POST", _) => Err(NOT_FOUND),
            _ => Err(NO_METHOD),
        }
    }

    /// Whether the request names this address, which a website that points its
    /// own name at 127.0.0.1 does not, and comes from this page as far as the
    /// browser says. `none` is a link the person opened themselves, which is
    /// how the page is reached and nothing else is.
    fn is_own(&self, request: &Request) -> Result<bool, Refusal> {
        let host = format!("127.0.0.1:{}", self.port);
        let origin = format!("http://{host}");
        let opens_page = (request.method.as_str(), request.target.as_str()) == ("GET", "/");
        Ok(request.header("host")? == Some(host.as_str())
            && request.header("origin")?.is_none_or(|from| from == origin)
            && request
                .header("sec-fetch-site")?
                .is_none_or(|site| site == "same-origin" || (opens_page && site == "none")))
    }
}

// --- cards -----------------------------------------------------------------

/// How this account's home directory may be written, longest first.
fn home_spellings() -> Vec<String> {
    let Some(home) = mv_config::load::resolve_home_dir() else {
        return Vec::new();
    };
    let mut spellings: Vec<String> = [std::fs::canonicalize(&home).ok(), Some(home)]
        .into_iter()
        .flatten()
        .map(|path| path.to_string_lossy().trim_end_matches('/').to_owned())
        .filter(|path| !path.is_empty())
        .collect();
    spellings.sort_by_key(|path| std::cmp::Reverse(path.len()));
    spellings
}

/// `text` with `home` written as `~`, but not where it only starts a longer
/// name.
fn hide_home(text: &str, home: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let (before, after) = (&rest[..at], &rest[at + home.len()..]);
        let longer = after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '-' | '_'));
        out.push_str(before);
        out.push_str(if longer { home } else { "~" });
        rest = after;
    }
    out + rest
}

/// Untrusted text as the terminal list cleans it, redacted once more (a card
/// written by hand never was), and without the home directory's path.
fn clean(text: &str, homes: &[String]) -> String {
    let text = mv_core::redact::redact_text(&mv_board::layout::sanitize_field(text));
    homes.iter().fold(text, |text, home| hide_home(&text, home))
}

fn state_words(state: &str) -> &'static str {
    match state {
        "open" => "waiting for you",
        "waiting" => "answered, the hub has not passed it on yet",
        _ => "passed on",
    }
}

fn hub_words(hub: HubState) -> &'static str {
    match hub {
        HubState::Up => "The hub is running.",
        HubState::Down => "The hub is not running. Answers wait until it is back.",
        HubState::Unknown => "The hub's state could not be checked.",
        HubState::NotConfigured => "No hub is set up, so nothing passes answers on.",
    }
}

fn card_json(row: &DecisionRow, homes: &[String]) -> serde_json::Value {
    let card = &row.card;
    let options: Vec<String> = card.options.iter().map(|o| clean(o, homes)).collect();
    serde_json::json!({
        "answered": row.answer().is_some(),
        "asked_at": clean(&card.created_at, homes),
        "id": clean(&card.item, homes),
        "options": options,
        "project": clean(&row.project, homes),
        "question": clean(&card.title, homes),
        "recommended": card.recommendation,
        "state": state_words(row.state()),
        "why": clean(&card.why, homes),
    })
}

/// What the page shows, in the terminal list's order.
fn cards_json(config: &Config, herdr: &str, homes: &[String]) -> String {
    let (rows, problems) = collect_decisions(config);
    // A problem starts with its project and goes on with the path of a file.
    let unreadable: Vec<String> = config
        .projects
        .keys()
        .filter(|name| {
            let start = format!("{name}: ");
            problems.iter().any(|problem| problem.starts_with(&start))
        })
        .map(|name| clean(name, homes))
        .collect();
    let cards: Vec<serde_json::Value> = rows.iter().map(|row| card_json(row, homes)).collect();
    serde_json::json!({
        "cards": cards,
        "hub": hub_words(hub_state(config, herdr)),
        "unreadable": unreadable,
    })
    .to_string()
}

// --- command ---------------------------------------------------------------

/// How the person gets the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handover {
    Open,
    Print,
    /// The browser is on another computer than this program.
    PrintForRemote,
}

/// `set` tells whether an environment variable has a value; `needs_display`
/// whether a browser needs one of the display variables here.
fn handover(no_open: bool, needs_display: bool, set: impl Fn(&str) -> bool) -> Handover {
    let remote = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(&set);
    let has_display = ["DISPLAY", "WAYLAND_DISPLAY"].into_iter().any(&set);
    if remote || (needs_display && !has_display) {
        Handover::PrintForRemote
    } else if no_open {
        Handover::Print
    } else {
        Handover::Open
    }
}

/// Whether the system's opener took the link. Some openers stay until the
/// browser ends, so this can take as long as that. It gets a process group of
/// its own, or Ctrl-C here would end that browser as well.
fn open_in_browser(link: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(opener)
        .arg(link)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .status()
        .is_ok_and(|status| status.success())
}

fn link_text(link: &str, lives: Duration) -> String {
    format!(
        "Open this link in a browser. It works once, within {} seconds:\n  {link}",
        lives.as_secs()
    )
}

/// Open the link, or `say` it: when asked to, when the browser is elsewhere,
/// or when it did not open and the link still works.
fn hand_over(
    server: &Arc<Server>,
    link: String,
    how: Handover,
    open: impl FnOnce(&str) -> bool + Send + 'static,
    say: impl Fn(&str) + Send + 'static,
) {
    let text = link_text(&link, server.limits.code);
    match how {
        Handover::Print => say(&text),
        Handover::PrintForRemote => {
            let port = server.port;
            say(&format!(
                "To open it from another computer, first run this there, with your own user \
                 and host:\n  ssh -L {port}:127.0.0.1:{port} USER@HOST\n{text}"
            ));
        }
        Handover::Open => {
            let server = Arc::clone(server);
            thread::spawn(move || {
                if !open(&link) && server.gate().code_waits(Instant::now()) {
                    say(&format!("No browser opened. {text}"));
                }
            });
        }
    }
}

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let config = super::load_config(args)?;
    let failed = |error: io::Error| {
        Failure::Operation(format!("could not start the local decisions page: {error}"))
    };
    let (herdr, homes) = (herdr_binary(), home_spellings());
    let (server, link) =
        Server::bind(LIMITS, move || cards_json(&config, &herdr, &homes)).map_err(failed)?;
    let signals = SignalFlags::install().map_err(failed)?;
    println!(
        "The open decisions are on a local page at 127.0.0.1:{}. It only shows them.\n\
         Press Ctrl-C here to stop it. It stops by itself after {} minutes without use.",
        server.port,
        LIMITS.idle.as_secs() / 60
    );
    let how = handover(
        args.get_flag("no-open"),
        !cfg!(target_os = "macos"),
        |name| std::env::var_os(name).is_some_and(|value| !value.is_empty()),
    );
    hand_over(&server, link, how, open_in_browser, |text| {
        println!("{text}")
    });
    match server.serve(|| signals.take().is_some()) {
        Stopped::Asked => println!("stopped."),
        Stopped::Idle => println!("stopped: nobody used the page."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    /// Long enough for any loaded machine; a test that reaches it fails.
    const HANG_GUARD: Duration = Duration::from_secs(120);
    const LONG: Limits = Limits {
        code: HANG_GUARD,
        idle: HANG_GUARD,
        transfer: HANG_GUARD,
    };
    const CARDS: &str = r#"{"cards":"CARD-TEXT"}"#;

    /// A server that really listens, stopped when dropped.
    struct Running {
        server: Arc<Server>,
        port: u16,
        code: String,
        collected: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<Stopped>>,
    }

    impl Running {
        fn new(limits: Limits) -> Self {
            Self::with_cards(limits, CARDS.to_owned())
        }

        fn with_cards(limits: Limits, cards: String) -> Self {
            let collected = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&collected);
            let (server, link) = Server::bind(limits, move || {
                counter.fetch_add(1, Ordering::SeqCst);
                cards.clone()
            })
            .unwrap();
            let port = server.port;
            let code = link
                .strip_prefix(&format!("http://127.0.0.1:{port}/#"))
                .expect("the link names this address and has the code in its fragment")
                .to_owned();
            let stop = Arc::new(AtomicBool::new(false));
            let (serving, stopped) = (Arc::clone(&server), Arc::clone(&stop));
            let thread =
                thread::spawn(move || serving.serve(move || stopped.load(Ordering::SeqCst)));
            Self {
                server,
                port,
                code,
                collected,
                stop,
                thread: Some(thread),
            }
        }

        fn connect(&self) -> TcpStream {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
            stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
            stream
        }

        /// Everything the server says to these bytes until it hangs up.
        fn raw(&self, request: &[u8]) -> String {
            let mut stream = self.connect();
            // A refused request may be cut off while it is still being sent.
            let _ = stream.write_all(request);
            read_all(&mut stream)
        }

        fn host(&self) -> String {
            format!("Host: 127.0.0.1:{}\r\n", self.port)
        }

        /// `headers` are whole lines; the right Host is added.
        fn send(&self, line: &str, headers: &str, body: &str) -> String {
            let length = match body.len() {
                0 => String::new(),
                length => format!("Content-Length: {length}\r\n"),
            };
            let host = self.host();
            self.raw(format!("{line} HTTP/1.1\r\n{host}{headers}{length}\r\n{body}").as_bytes())
        }

        fn exchange(&self, code: &str) -> String {
            self.send("POST /session", "", code)
        }

        fn session(&self) -> String {
            let reply = self.exchange(&self.code);
            assert_eq!(status(&reply), "200", "{reply}");
            body(&reply).to_owned()
        }

        fn cards(&self, token: &str) -> String {
            self.send(
                "GET /cards",
                &format!("X-Multiverse-Session: {token}\r\n"),
                "",
            )
        }

        fn collected(&self) -> usize {
            self.collected.load(Ordering::SeqCst)
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn read_all(stream: &mut TcpStream) -> String {
        let mut reply = Vec::new();
        let read = stream.read_to_end(&mut reply);
        if let Err(error) = read {
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset, "{error}");
        }
        String::from_utf8(reply).unwrap()
    }

    fn status(reply: &str) -> &str {
        reply.split(' ').nth(1).unwrap_or("no reply")
    }

    fn body(reply: &str) -> &str {
        reply.split_once("\r\n\r\n").expect("a whole reply").1
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let guard = Instant::now() + HANG_GUARD;
        while !done() {
            assert!(Instant::now() < guard, "never happened: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    // Rule 1.
    #[test]
    fn it_listens_on_loopback_only_on_a_port_the_system_picks() {
        let (one, two) = (Running::new(LONG), Running::new(LONG));
        for running in [&one, &two] {
            let address = running.server.listener.local_addr().unwrap();
            assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
            assert_eq!(address.port(), running.port);
        }
        assert_ne!(one.port, two.port);
        for option in ["--host", "--bind", "--address", "--listen", "--port"] {
            let words = ["multiverse", "web", option, "1"];
            assert!(crate::args::command().try_get_matches_from(words).is_err());
        }
    }

    // Rule 2.
    #[test]
    fn the_code_works_once_and_every_refusal_reads_the_same() {
        let running = Running::new(LONG);
        let wrong = running.exchange(&"0".repeat(running.code.len()));
        assert_eq!(status(&wrong), "403");
        let session = running.exchange(&running.code);
        assert_eq!(status(&session), "200");
        assert!(!session.to_lowercase().contains("set-cookie"), "{session}");
        assert_ne!(body(&session), running.code);
        for again in [running.code.as_str(), "", "short", body(&session)] {
            assert_eq!(running.exchange(again), wrong);
        }
        // The session outlives them all.
        assert_eq!(body(&running.cards(body(&session))), CARDS);
    }

    #[test]
    fn the_code_is_dead_after_a_few_wrong_tries() {
        let running = Running::new(LONG);
        let mut refused = Vec::new();
        for _ in 0..CODE_TRIES {
            refused.push(running.exchange("wrong"));
        }
        refused.push(running.exchange(&running.code));
        assert_eq!(status(&refused[0]), "403");
        assert!(refused.iter().all(|reply| *reply == refused[0]));

        let running = Running::new(LONG);
        for _ in 1..CODE_TRIES {
            running.exchange("wrong");
        }
        running.session();
    }

    #[test]
    fn the_code_dies_after_a_minute() {
        assert_eq!(LIMITS.code, Duration::from_secs(60));
        let (server, link) = Server::bind(LONG, String::new).unwrap();
        let code = link.split_once('#').unwrap().1;
        let mut gate = server.gate();
        let dies = gate.code.as_ref().unwrap().dies;
        assert!(!gate.code_waits(dies));
        assert!(gate.exchange(code, dies).unwrap().is_none());
        let before = dies - Duration::from_millis(1);
        assert!(gate.code_waits(before));
        assert!(gate.exchange(code, before).unwrap().is_some());
        assert!(!gate.code_waits(before));
    }

    #[test]
    fn secrets_are_long_random_and_compared_to_their_end() {
        let (one, two) = (random_hex().unwrap(), random_hex().unwrap());
        assert_ne!(one, two);
        for secret in [&one, &two] {
            assert_eq!(secret.len(), 64);
            assert!(secret.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
        // A comparison that stopped at the first difference would miss the
        // last one.
        assert_eq!(difference(&[1, 0, 0], &[0, 0, 2]), 3);
        assert_eq!(difference(&[7, 7], &[7, 7]), 0);
        let secret = Secret(one.clone());
        assert!(secret.matches(&one));
        for wrong in ["", &two, &one[1..], &format!("{one}0")] {
            assert!(!secret.matches(wrong));
        }
    }

    // Rule 3.
    #[test]
    fn only_requests_to_this_address_from_this_page_are_served() {
        let running = Running::new(LONG);
        let (port, token) = (running.port, running.session());
        let try_get = |target: &str, headers: String| {
            let session = format!("X-Multiverse-Session: {token}\r\n");
            running.raw(format!("GET {target} HTTP/1.1\r\n{headers}{session}\r\n").as_bytes())
        };
        let host = running.host();
        for headers in [
            String::new(),
            "Host: 127.0.0.1\r\n".to_owned(),
            format!("Host: localhost:{port}\r\n"),
            format!("Host: evil.example:{port}\r\n"),
            format!("Host: 127.0.0.1:{port}.evil.example\r\n"),
            format!("Host: 127.0.0.1:{}\r\n", port ^ 1),
            format!("{host}Origin: null\r\n"),
            format!("{host}Origin: http://evil.example\r\n"),
            format!("{host}Origin: http://localhost:{port}\r\n"),
            format!("{host}Origin: http://127.0.0.1:{}\r\n", port ^ 1),
            format!("{host}Origin: https://127.0.0.1:{port}\r\n"),
            format!("{host}Sec-Fetch-Site: cross-site\r\n"),
            format!("{host}Sec-Fetch-Site: same-site\r\n"),
        ] {
            for target in ["/", "/cards", "/nothing"] {
                let reply = try_get(target, headers.clone());
                assert_eq!(status(&reply), "403", "{target} {headers:?}: {reply}");
                assert_eq!(body(&reply), format!("{}\n", NOT_OURS.text));
            }
        }
        // Two of one header: nobody can say which one counts.
        for twice in ["Host: evil.example\r\n", &host] {
            let reply = try_get("/cards", format!("{host}{twice}"));
            assert_eq!(status(&reply), "400", "{reply}");
        }
        // `none` opens the page and nothing else.
        let typed = format!("{host}Sec-Fetch-Site: none\r\n");
        assert_eq!(status(&try_get("/", typed.clone())), "200");
        assert_eq!(status(&try_get("/cards", typed)), "403");
        assert_eq!(running.collected(), 0);

        let own =
            format!("{host}Origin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\n");
        let reply = try_get("/cards", own);
        assert_eq!(status(&reply), "200", "{reply}");
        assert!(!reply.to_lowercase().contains("access-control"), "{reply}");
    }

    #[test]
    fn a_strangers_request_does_not_touch_the_code() {
        let running = Running::new(LONG);
        for _ in 0..=CODE_TRIES {
            for code in ["wrong", &running.code] {
                let reply = running.send("POST /session", "Origin: http://evil.example\r\n", code);
                assert_eq!(status(&reply), "403");
            }
        }
        running.session();
    }

    // Rule 4.
    #[test]
    fn the_cards_need_the_session_and_the_page_holds_none() {
        let running = Running::new(LONG);
        let page = running.send("GET /", "", "");
        assert_eq!(status(&page), "200");
        assert!(!page.contains("CARD-TEXT"));
        let refused = running.send("GET /cards", "", "");
        assert_eq!(status(&refused), "403");
        assert!(!refused.contains("CARD-TEXT"));
        // The code is not a token, before or after it was used.
        assert_eq!(running.cards(&running.code), refused);
        let token = running.session();
        for wrong in ["", &running.code, &token[1..]] {
            assert_eq!(running.cards(wrong), refused);
        }
        let cookie = format!("Cookie: session={token}\r\n");
        assert_eq!(running.send("GET /cards", &cookie, ""), refused);
        assert_eq!(running.collected(), 0);
        assert_eq!(body(&running.cards(&token)), CARDS);
        assert_eq!(running.collected(), 1);
    }

    // Rule 5.
    #[test]
    fn there_are_three_routes_and_no_other() {
        let running = Running::new(LONG);
        let token = running.session();
        let session = format!("X-Multiverse-Session: {token}\r\n");
        for line in [
            "GET /index.html",
            "GET /web.html",
            "GET /favicon.ico",
            "GET //",
            "GET /?",
            "GET /cards/",
            "GET /cards?x=1",
            "GET /../../../../etc/hosts",
            "GET /%2e%2e/%2e%2e/etc/hosts",
            "GET /etc/hosts",
            "GET /session",
            "POST /",
            "POST /cards",
            "POST /answer",
        ] {
            let reply = running.send(line, &session, "");
            assert_eq!(status(&reply), "404", "{line}: {reply}");
            assert_eq!(body(&reply), format!("{}\n", NOT_FOUND.text));
        }
        // A secret in the address would end up in histories and logs.
        let line = format!("GET /cards?session={token}");
        assert_eq!(status(&running.send(&line, "", "")), "404");
        assert_eq!(running.collected(), 0);
    }

    // Rule 6.
    #[test]
    fn only_get_and_post_are_served() {
        let running = Running::new(LONG);
        let session = format!("X-Multiverse-Session: {}\r\n", running.session());
        for method in ["PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "CONNECT"] {
            for target in ["/", "/cards", "/session"] {
                let reply = running.send(&format!("{method} {target}"), &session, "");
                assert_eq!(status(&reply), "501", "{method} {target}: {reply}");
            }
        }
        assert_eq!(running.collected(), 0);
    }

    #[test]
    fn long_requests_are_refused_at_every_bound() {
        let running = Running::new(LONG);
        let at_most = |length: usize| "x".repeat(length);
        let line = format!("GET /{}", at_most(MAX_REQUEST_LINE));
        assert_eq!(status(&running.send(&line, "", "")), "414");
        // Without an end, so it must be refused while it is being read.
        let endless = at_most(MAX_REQUEST_LINE + 2);
        assert_eq!(status(&running.raw(endless.as_bytes())), "414");

        let cookies = |length| format!("Cookie: {}\r\n", at_most(length));
        assert_eq!(
            status(&running.send("GET /", &cookies(MAX_HEAD / 2), "")),
            "200"
        );
        assert_eq!(
            status(&running.send("GET /", &cookies(MAX_HEAD), "")),
            "431"
        );
        let host = running.host();
        let endless = format!("GET / HTTP/1.1\r\n{host}Cookie: {}", at_most(MAX_HEAD + 1));
        assert_eq!(status(&running.raw(endless.as_bytes())), "431");

        assert_eq!(status(&running.exchange(&at_most(MAX_BODY))), "403");
        assert_eq!(status(&running.exchange(&at_most(MAX_BODY + 1))), "413");
        running.session();
    }

    #[test]
    fn malformed_requests_get_a_plain_error_and_the_server_goes_on() {
        let running = Running::new(LONG);
        let host = running.host();
        let mut requests: Vec<Vec<u8>> = [
            "\r\n\r\n",
            "GET\r\n\r\n",
            "GET /\r\n\r\n",
            "GET  / HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1 \r\n\r\n",
            "GET / HTTP/1.0\r\n\r\n",
            "GET / HTTP/2\r\n\r\n",
            "get / HTTP/1.1\r\n\r\n",
            "GET /\t HTTP/1.1\r\n\r\n",
        ]
        .map(|request| request.as_bytes().to_vec())
        .into();
        for headers in [
            "nonsense\r\n",
            ": empty\r\n",
            "Spaced : name\r\n",
            " folded: line\r\n",
            "Bare: line\nfeed\r\n",
            "Null: \0\r\n",
            "Content-Length: -1\r\n",
            "Content-Length: +1\r\n",
            "Content-Length:\r\n",
            "Content-Length: 99999999999999999999999\r\n",
            "Content-Length: 0\r\nContent-Length: 0\r\n",
            "Transfer-Encoding: chunked\r\n",
        ] {
            requests.push(format!("POST /session HTTP/1.1\r\n{host}{headers}\r\n").into());
        }
        // A body that no GET has, two longer than announced, and no UTF-8.
        requests.push(format!("GET / HTTP/1.1\r\n{host}Content-Length: 1\r\n\r\nx").into());
        requests.push(format!("GET / HTTP/1.1\r\n{host}\r\nmore").into());
        requests
            .push(format!("POST /session HTTP/1.1\r\n{host}Content-Length: 1\r\n\r\nxy").into());
        requests.push([b"GET /\xff\xfe HTTP/1.1\r\n", host.as_bytes(), b"\r\n"].concat());
        requests.push(
            [
                b"POST /session HTTP/1.1\r\n",
                host.as_bytes(),
                b"Content-Length: 1\r\n\r\n\xff",
            ]
            .concat(),
        );
        for request in requests {
            let shown = String::from_utf8_lossy(&request).into_owned();
            let reply = running.raw(&request);
            assert_eq!(status(&reply), "400", "{shown:?}: {reply}");
            assert_eq!(body(&reply), format!("{}\n", MALFORMED.text));
        }
        // Cut off in the middle of the headers, or of the body.
        for cut in [
            "GET / HT".to_owned(),
            format!("POST /session HTTP/1.1\r\n{host}Content-Length: 9\r\n\r\nx"),
        ] {
            let mut stream = running.connect();
            stream.write_all(cut.as_bytes()).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            assert_eq!(status(&read_all(&mut stream)), "400", "{cut:?}");
        }
        running.session();
    }

    #[test]
    fn a_connection_carries_one_request() {
        let running = Running::new(LONG);
        let mut stream = running.connect();
        let request = format!(
            "GET / HTTP/1.1\r\n{}Connection: keep-alive\r\n\r\n",
            running.host()
        );
        stream.write_all(request.as_bytes()).unwrap();
        // The reply ends without this side closing first.
        let reply = read_all(&mut stream);
        assert!(reply.contains("\r\nConnection: close\r\n"), "{reply}");
        let two = running.raw(request.repeat(2).as_bytes());
        assert_eq!(two.matches("HTTP/1.1 ").count(), 1, "{two}");
    }

    #[test]
    fn a_slow_request_is_given_up_however_it_trickles() {
        let running = Running::new(Limits {
            transfer: Duration::from_millis(300),
            ..LONG
        });
        let mut stalled = running.connect();
        stalled.write_all(b"GET /").unwrap();
        assert_eq!(status(&read_all(&mut stalled)), "408");

        // A byte every few milliseconds never lets a single read time out.
        let mut trickling = running.connect();
        let mut writing = trickling.try_clone().unwrap();
        let begun = Instant::now();
        let writer = thread::spawn(move || {
            let guard = Instant::now() + HANG_GUARD;
            while Instant::now() < guard && writing.write_all(b"x").is_ok() {
                thread::sleep(Duration::from_millis(100));
            }
        });
        // Well before the request line would be too long, after 100 seconds.
        assert_eq!(status(&read_all(&mut trickling)), "408");
        assert!(begun.elapsed() < Duration::from_secs(60));
        drop(trickling);
        writer.join().unwrap();
    }

    #[test]
    fn a_client_that_does_not_read_its_reply_is_given_up() {
        let limits = Limits {
            transfer: Duration::from_millis(500),
            ..LONG
        };
        // More than the system buffers for a connection.
        let running = Running::with_cards(limits, "x".repeat(64 * 1024 * 1024));
        let token = running.session();
        let mut stream = running.connect();
        let host = running.host();
        let request = format!("GET /cards HTTP/1.1\r\n{host}X-Multiverse-Session: {token}\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        wait_until("the cards were collected", || running.collected() == 1);
        wait_until("the connection was given up", || {
            running.server.connections.load(Ordering::SeqCst) == 0
        });
    }

    #[test]
    fn stalled_clients_do_not_block_the_page_and_are_limited_in_number() {
        let running = Running::new(LONG);
        let open = || running.server.connections.load(Ordering::SeqCst);
        let mut stalled = Vec::new();
        for _ in 1..MAX_CONNECTIONS {
            let mut stream = running.connect();
            stream.write_all(b"GET /").unwrap();
            stalled.push(stream);
        }
        wait_until("all but one place taken", || open() == MAX_CONNECTIONS - 1);
        assert_eq!(status(&running.send("GET /", "", "")), "200");

        wait_until("the page's place is free", || open() == MAX_CONNECTIONS - 1);
        stalled.push(running.connect());
        wait_until("every place taken", || open() == MAX_CONNECTIONS);
        assert_eq!(running.send("GET /", "", ""), "");

        drop(stalled);
        wait_until("the places are free again", || open() == 0);
        assert_eq!(status(&running.send("GET /", "", "")), "200");
    }

    // Rule 7.
    #[test]
    fn every_reply_has_the_headers_that_lock_it_down() {
        let running = Running::new(LONG);
        let page = running.send("GET /", "", "");
        let token = running.session();
        let policy = |reply: &str| {
            let line = reply
                .lines()
                .find_map(|line| line.strip_prefix("Content-Security-Policy: "));
            line.expect("a policy").to_owned()
        };
        for reply in [
            &page,
            &running.cards(&token),
            &running.cards("wrong"),
            &running.exchange("wrong"),
            &running.send("GET /nothing", "", ""),
            &running.raw(b"nonsense\r\n\r\n"),
        ] {
            for header in [
                "Cache-Control: no-store",
                "Referrer-Policy: no-referrer",
                "X-Content-Type-Options: nosniff",
            ] {
                assert!(reply.contains(&format!("\r\n{header}\r\n")), "{reply}");
            }
            let policy = policy(reply);
            for part in [
                "default-src 'none'",
                "frame-ancestors 'none'",
                "base-uri 'none'",
                "form-action 'none'",
            ] {
                assert!(policy.split("; ").any(|given| given == part), "{policy}");
            }
            assert!(!policy.contains("unsafe"), "{policy}");
        }

        let nonce = page.split("nonce=\"").nth(1).unwrap();
        let nonce = nonce.split('"').next().unwrap();
        assert_eq!(nonce.len(), 64);
        assert_eq!(
            policy(&page),
            format!(
                "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
                 connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
            )
        );
        assert!(!page.contains(NONCE_SLOT));
        assert!(!running.send("GET /", "", "").contains(nonce));
    }

    // Rules 7 and 8, as far as the page's source shows them.
    #[test]
    fn the_page_needs_nothing_from_outside_and_never_writes_html() {
        for tag in ["<script", "<style"] {
            let own = format!("{tag} nonce=\"{NONCE_SLOT}\">");
            assert_eq!(PAGE.matches(tag).count(), 1);
            assert!(PAGE.contains(&own));
        }
        for banned in [
            "://",
            "src=",
            "href",
            "url(",
            "@import",
            "<link",
            "<a ",
            "<form",
            "<button",
            "<input",
            "style=",
            "onclick",
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "DOMParser",
            "createContextualFragment",
            "eval(",
            "Function(",
            "document.cookie",
            "localStorage",
        ] {
            assert!(!PAGE.contains(banned), "{banned}");
        }
        // The one POST is the exchange of the code.
        assert_eq!(PAGE.matches("POST\"").count(), 1);
        assert_eq!(PAGE.matches("fetch(").count(), 1);
    }

    // Rules 8 and 9.
    #[test]
    fn card_text_is_cleaned_redacted_and_loses_the_home_path() {
        let homes = ["/private/home/me".to_owned(), "/home/me".to_owned()];
        let cleaned = |text: &str| clean(text, &homes);
        assert_eq!(cleaned("a\u{1b}[31mb\u{7}c\nd\te"), "ab c\\nd e");
        assert_eq!(cleaned("<b>&amp;</b>"), "<b>&amp;</b>");
        assert!(!cleaned("password=topsecretvalue").contains("topsecretvalue"));
        assert_eq!(
            cleaned("/home/me /home/me/a /private/home/me/b '/home/me' /home/me."),
            "~ ~/a ~/b '~' ~."
        );
        assert_eq!(cleaned("/home/me-too /home/men"), "/home/me-too /home/men");
        assert_eq!(clean("/a", &[]), "/a");
    }

    #[test]
    fn a_state_is_said_in_plain_words() {
        assert_eq!(state_words("open"), "waiting for you");
        assert_eq!(
            state_words("waiting"),
            "answered, the hub has not passed it on yet"
        );
        assert_eq!(state_words("sent"), "passed on");
    }

    // The command.
    #[test]
    fn it_stops_when_idle_and_only_a_session_keeps_it_going() {
        assert_eq!(LIMITS.idle, Duration::from_secs(15 * 60));
        let mut running = Running::new(Limits {
            idle: Duration::from_millis(500),
            ..LONG
        });
        // Requests without a session, one after the other, do not count.
        let guard = Instant::now() + HANG_GUARD;
        while !running.thread.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < guard, "never stopped");
            if let Ok(mut stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, running.port)) {
                stream
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();
                let _ = stream
                    .write_all(format!("GET / HTTP/1.1\r\n{}\r\n", running.host()).as_bytes());
                let _ = stream.read(&mut [0; 64]);
            }
        }
        let stopped = running.thread.take().unwrap().join().unwrap();
        assert_eq!(stopped, Stopped::Idle);

        let mut gate = running.server.gate();
        let start = gate.last_used;
        let later = |seconds| start + Duration::from_secs(seconds);
        let code = running.code.as_str();
        assert!(gate.exchange("wrong", later(1)).unwrap().is_none());
        assert_eq!(gate.idle_for(later(2)), Duration::from_secs(2));
        let token = gate.exchange(code, later(3)).unwrap().unwrap();
        assert_eq!(gate.idle_for(later(5)), Duration::from_secs(2));
        assert!(!gate.admits(Some("wrong"), later(6)));
        assert!(!gate.admits(None, later(6)));
        assert_eq!(gate.idle_for(later(7)), Duration::from_secs(4));
        assert!(gate.admits(Some(&token), later(8)));
        assert_eq!(gate.idle_for(later(9)), Duration::from_secs(1));
    }

    #[test]
    fn it_stops_when_asked() {
        let mut running = Running::new(LONG);
        running.stop.store(true, Ordering::SeqCst);
        let stopped = running.thread.take().unwrap().join().unwrap();
        assert_eq!(stopped, Stopped::Asked);
    }

    #[test]
    fn the_browser_is_opened_only_where_the_person_can_see_it() {
        let how = |no_open, needs_display, names: &[&str]| {
            handover(no_open, needs_display, |name| names.contains(&name))
        };
        assert_eq!(how(false, false, &[]), Handover::Open);
        assert_eq!(how(false, true, &["DISPLAY"]), Handover::Open);
        assert_eq!(how(false, true, &["WAYLAND_DISPLAY"]), Handover::Open);
        assert_eq!(how(false, true, &[]), Handover::PrintForRemote);
        assert_eq!(how(true, false, &[]), Handover::Print);
        for ssh in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            assert_eq!(how(false, false, &[ssh]), Handover::PrintForRemote);
            assert_eq!(
                how(false, true, &[ssh, "DISPLAY"]),
                Handover::PrintForRemote
            );
        }
    }

    /// What was given to the opener and what was printed.
    fn handed_over(how: Handover, opens: bool, use_code: bool) -> (Vec<String>, Vec<String>) {
        let (server, link) = Server::bind(LONG, String::new).unwrap();
        let (opened, was_opened) = mpsc::channel();
        let (said, was_said) = mpsc::channel();
        let gate = Arc::clone(&server);
        let code = link.split_once('#').unwrap().1.to_owned();
        let open = move |link: &str| {
            opened.send(link.replace(&code, "CODE")).unwrap();
            if use_code {
                gate.gate().exchange(&code, Instant::now()).unwrap();
            }
            opens
        };
        let (port, secret) = (
            server.port.to_string(),
            link.split_once('#').unwrap().1.to_owned(),
        );
        hand_over(&server, link, how, open, move |text| {
            said.send(text.to_owned()).unwrap();
        });
        // Both senders are gone once the handover is over.
        let plain = |text: String| text.replace(&secret, "CODE").replace(&port, "PORT");
        (
            was_opened.iter().map(plain).collect(),
            was_said.iter().map(plain).collect(),
        )
    }

    #[test]
    fn the_link_is_printed_only_when_no_browser_took_it() {
        const LINK: &str = "http://127.0.0.1:PORT/#CODE";
        let link = || vec![LINK.to_owned()];
        assert_eq!(handed_over(Handover::Open, true, false), (link(), vec![]));
        // An opener that fails only when the browser is closed again.
        assert_eq!(handed_over(Handover::Open, false, true), (link(), vec![]));

        let (opened, said) = handed_over(Handover::Open, false, false);
        assert_eq!((opened, said.len()), (link(), 1));
        assert!(said[0].contains(LINK), "{said:?}");

        let (opened, said) = handed_over(Handover::Print, true, false);
        assert_eq!((opened.len(), said.len()), (0, 1));
        assert!(said[0].contains(LINK), "{said:?}");
        assert!(!said[0].contains("ssh"), "{said:?}");

        let (opened, said) = handed_over(Handover::PrintForRemote, true, false);
        assert_eq!((opened.len(), said.len()), (0, 1));
        assert!(said[0].contains(LINK), "{said:?}");
        assert!(said[0].contains("ssh -L PORT:127.0.0.1:PORT USER@HOST"));
    }
}
