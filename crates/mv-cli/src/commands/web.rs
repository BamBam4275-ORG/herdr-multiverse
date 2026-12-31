//! `multiverse web`: a small page on this computer that shows the open
//! decision cards, the same ones as `pickers --decisions`, and takes a click
//! as the answer to an ordinary question.
//!
//! The server is std's `TcpListener` and as little HTTP/1.1 as one page
//! needs. It listens on 127.0.0.1, on a port the system picks at each start,
//! and serves four fixed routes: the page, the exchange of the link's code
//! for a session token, the cards as JSON, and an answer.
//!
//! What may be answered is decided here, never in the page: [`refused`] looks
//! at the card when it makes the list, and [`mv_state::backlog::answer`]
//! refuses, under the project's lock, a card that is not exactly the one the
//! list was made from. The page gets a random [`Tickets`] entry for each card
//! it may answer, and sends back only that and the option's number. An answer
//! is written to the card, and a notice to the hub's inbox; nothing else is
//! written, sent or run. It is recorded as given on this page, which does not
//! prove that a person gave it.
//!
//! What keeps others out: the link carries a random code that works once and
//! for two minutes; every request must name this very address; all but the
//! empty page must also prove that they come from this page; and the cards
//! need the session token, which never goes into a cookie, since a browser
//! sends those to every port of an address. The token lives in the tab's
//! `sessionStorage`: it survives a reload, and a browser copies it when the
//! tab is duplicated or restored.
//!
//! The browser gets the link through a file that only this account can read,
//! never as an argument, since other accounts can list those.
//!
//! What it does not keep out: a program that runs as this user, which can
//! read that file, and read and write the cards on disk anyway. And another account on this
//! computer cannot read the cards, but it can take up the connections and so
//! make the page unavailable.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clap::ArgMatches;
use mv_config::load::Config;
use mv_state::backlog::{self, BacklogError};

use super::board_data::herdr_binary;
use super::heavy::SignalFlags;
use super::pickers::{
    agent_caller, collect_decisions, fetch_live_agents, hub_state, leave_for_hub, repair_notices,
    DecisionRow, HubState,
};
use crate::exit::Failure;

const PAGE: &str = include_str!("web.html");
/// Stands in [`PAGE`] where each reply puts its own nonce.
const NONCE_SLOT: &str = "{{nonce}}";
/// The request header that carries the session token.
const SESSION_HEADER: &str = "x-multiverse-session";

const MAX_REQUEST_LINE: usize = 1024;
/// Room for the cookies other programs on 127.0.0.1 leave in the browser.
const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 256;
const MAX_CONNECTIONS: usize = 32;
/// How often the server looks for a connection, Ctrl-C and the idle limit.
const POLL: Duration = Duration::from_millis(50);

// What the page shows at most, so that no card can use up the memory. Texts
// are counted in characters, as they are shown.
const MAX_CARDS: usize = 200;
const MAX_WHY: usize = 4000;
/// Of every other text of a card, and of each option.
const MAX_FIELD: usize = 500;
const MAX_OPTIONS: usize = backlog::MAX_PAGE_OPTIONS;

/// How long a session takes answers. After that it only shows the cards.
const ANSWERING: Duration = Duration::from_secs(8 * 60 * 60);
/// How long a button works.
const TICKET: Duration = Duration::from_secs(10 * 60);
/// How long it still works once a newer list was made, which the page may
/// wait for that long.
const OVERLAP: Duration = Duration::from_secs(30);
/// The most lists whose buttons are kept, however many tabs ask.
const MAX_LISTS: usize = 8;

/// The time limits, so that tests need not wait for the real ones.
#[derive(Clone, Copy)]
struct Limits {
    /// How long the link's code works.
    code: Duration,
    /// How long the browser has to use the code before the link is printed
    /// as well.
    late: Duration,
    /// How long the program runs without a request that a session made.
    idle: Duration,
    /// How long a client may take to send a request, and again to read the
    /// reply. For the whole of it, so sending a byte at a time gains nothing.
    transfer: Duration,
}

const LIMITS: Limits = Limits {
    code: Duration::from_secs(2 * 60),
    late: Duration::from_secs(10),
    idle: Duration::from_secs(15 * 60),
    transfer: Duration::from_secs(5),
};

// --- secrets ---------------------------------------------------------------

/// 256 random bits as hex.
fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    mv_core::host::random_bytes(&mut bytes)?;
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

/// A moment by both clocks. The steady one stands still while some computers
/// sleep, and the other one can be set back.
#[derive(Debug, Clone, Copy)]
struct Moment {
    steady: Instant,
    wall: SystemTime,
}

impl Moment {
    fn now() -> Self {
        Self {
            steady: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// The longer of what the two clocks say.
    fn since(self, earlier: Self) -> Duration {
        let steady = self.steady.saturating_duration_since(earlier.steady);
        let wall = self.wall.duration_since(earlier.wall).unwrap_or_default();
        steady.max(wall)
    }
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
}

struct Session {
    token: Secret,
    began: Moment,
}

/// Who may see the cards: whoever brings the code once, then that session.
struct Gate {
    code: Option<Code>,
    session: Option<Session>,
    last_used: Instant,
}

impl Gate {
    /// The new session's token, if `given` is the code and it still works.
    /// Wrong codes are not counted: nobody guesses 256 bits, and a limit
    /// would only let a stranger use it up.
    fn exchange(&mut self, given: &str, now: Instant) -> io::Result<Option<String>> {
        let code = self.code.as_ref().filter(|code| now < code.dies);
        if !code.is_some_and(|code| code.secret.matches(given)) {
            return Ok(None);
        }
        let token = random_hex()?;
        self.code = None;
        self.session = Some(Session {
            token: Secret(token.clone()),
            began: Moment {
                steady: now,
                wall: SystemTime::now(),
            },
        });
        self.last_used = now;
        Ok(Some(token))
    }

    fn admits(&mut self, token: Option<&str>, now: Instant) -> bool {
        let admitted = match (&self.session, token) {
            (Some(session), Some(token)) => session.token.matches(token),
            _ => false,
        };
        if admitted {
            self.last_used = now;
        }
        admitted
    }

    /// Whether the session is still young enough to answer.
    fn answers(&self, now: Moment) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| now.since(session.began) < ANSWERING)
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
// Why the page only shows the cards. The page says these as well.
const BY_AGENT: Refusal = refusal(
    "403 Forbidden",
    "This page only shows the cards, because an agent started it or that could not be ruled out. \
     Give your answers in the hub pane.",
);
const READ_ONLY: Refusal = refusal(
    "403 Forbidden",
    "This page only shows the cards, because it was started with MULTIVERSE_READ_ONLY=1. \
     Give your answers in the hub pane.",
);
const TOO_OLD: Refusal = refusal(
    "403 Forbidden",
    "This page only shows the cards now, because the link was used more than 8 hours ago. \
     Run \u{201c}multiverse web\u{201d} again, or give your answers in the hub pane.",
);
// Why a click recorded nothing.
const STALE: Refusal = refusal(
    "409 Conflict",
    "This button was out of date, so nothing was recorded. Look at the card again and choose.",
);
const CHANGED: Refusal = refusal(
    "409 Conflict",
    "This card changed after it was shown, so nothing was recorded. Read it again before you choose.",
);
const CLOSED: Refusal = refusal(
    "409 Conflict",
    "This card no longer waits for an answer, so nothing was recorded.",
);
const ANSWERED: Refusal = refusal(
    "409 Conflict",
    "This card already has an answer, so nothing new was recorded.",
);
const NOT_HERE: Refusal = refusal(
    "409 Conflict",
    "This card cannot be answered here, so nothing was recorded. Answer it in the hub pane.",
);
const NOT_SAVED: Refusal = refusal(
    "500 Internal Server Error",
    "Your answer could not be saved. The list will show whether anything was recorded.",
);
const NOT_FOUND: Refusal = refusal("404 Not Found", "There is nothing here.");
const TOO_SLOW: Refusal = refusal("408 Request Timeout", "The request took too long.");
const LONG_BODY: Refusal = refusal("413 Content Too Large", "The request is too long.");
const NOT_JSON: Refusal = refusal("415 Unsupported Media Type", "An answer is sent as JSON.");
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
             Cross-Origin-Opener-Policy: same-origin\r\n\
             Referrer-Policy: no-referrer\r\n\
             X-Content-Type-Options: nosniff\r\n\
             X-Frame-Options: DENY\r\n\r\n{}",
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

/// The ticket and the option's number, and nothing else.
fn read_click(body: &str) -> Option<(String, usize)> {
    let click: serde_json::Value = serde_json::from_str(body).ok()?;
    let fields = click.as_object().filter(|fields| fields.len() == 2)?;
    let ticket = fields.get("ticket")?.as_str()?;
    let option = fields.get("option")?.as_u64()?;
    Some((ticket.to_owned(), option.try_into().ok()?))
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
enum Route {
    Page,
    Session,
    Cards,
    Answer,
}

/// Everything there is to ask for.
const ROUTES: &[(&str, &str, Route)] = &[
    ("GET", "/", Route::Page),
    ("POST", "/session", Route::Session),
    ("POST", "/cards", Route::Cards),
    ("POST", "/answer", Route::Answer),
];

fn route(request: &Request) -> Option<Route> {
    ROUTES
        .iter()
        .find(|(method, target, _)| *method == request.method && *target == request.target)
        .map(|(_, _, route)| *route)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopped {
    Asked,
    Idle,
}

/// What the server shows and what it does with a click.
trait Desk: Send + Sync {
    /// The cards as JSON, with tickets unless `answers` says why not.
    fn list(&self, answers: Result<(), Refusal>) -> String;
    /// Record that `option` (1-based) was chosen for the card of `ticket`.
    fn answer(&self, ticket: &str, option: usize) -> Result<String, Refusal>;
}

struct Server {
    listener: TcpListener,
    port: u16,
    limits: Limits,
    gate: Mutex<Gate>,
    connections: AtomicUsize,
    desk: Box<dyn Desk>,
    /// Why this server takes no answers, if it was started so.
    shows_only: Option<Refusal>,
    /// Held while the cards are collected, so that only one list is made at a
    /// time.
    collecting: Mutex<()>,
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
        shows_only: Option<Refusal>,
        desk: impl Desk + 'static,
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
            desk: Box::new(desk),
            shows_only,
            collecting: Mutex::new(()),
        };
        Ok((Arc::new(server), link))
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a click counts now.
    fn answers(&self, now: Moment) -> Result<(), Refusal> {
        match self.shows_only {
            Some(why) => Err(why),
            None if self.gate().answers(now) => Ok(()),
            None => Err(TOO_OLD),
        }
    }

    /// Serve until `stop`, which is asked at least every [`POLL`] or so.
    fn serve(self: &Arc<Self>, mut stop: impl FnMut() -> bool) -> Stopped {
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
        let route = route(&request);
        if !self.is_own(&request, route)? {
            return Err(NOT_OURS);
        }
        // No form and no plain cross-site request can send this type.
        let is_json = request.header("content-type")? == Some("application/json");
        if route == Some(Route::Answer) && !is_json {
            return Err(NOT_JSON);
        }
        let body = read_body(input, &request)?;
        if !body.is_empty() && !matches!(route, Some(Route::Session | Route::Answer)) {
            return Err(MALFORMED);
        }
        match route {
            // Without a session, since it holds no card.
            Some(Route::Page) => Reply::page().map(Some).map_err(|_| NO_RANDOM),
            Some(Route::Session) => {
                let token = self.gate().exchange(&body, Instant::now());
                match token.map_err(|_| NO_RANDOM)? {
                    Some(token) => Ok(Some(Reply::ok("text/plain; charset=utf-8", token))),
                    None => Err(BAD_CODE),
                }
            }
            Some(route @ (Route::Cards | Route::Answer)) => {
                let token = request.header(SESSION_HEADER)?;
                if !self.gate().admits(token, Instant::now()) {
                    return Err(NO_SESSION);
                }
                let answers = self.answers(Moment::now());
                if route == Route::Answer {
                    answers?;
                    let (ticket, option) = read_click(&body).ok_or(MALFORMED)?;
                    let recorded = self.desk.answer(&ticket, option)?;
                    return Ok(Some(Reply::ok("application/json", recorded)));
                }
                let _one = self
                    .collecting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Ok(Some(Reply::ok("application/json", self.desk.list(answers))))
            }
            None if matches!(request.method.as_str(), "GET" | "POST") => Err(NOT_FOUND),
            None => Err(NO_METHOD),
        }
    }

    /// Whether the request names this address, which a website that points its
    /// own name at 127.0.0.1 does not, and comes from this page.
    ///
    /// That takes proof: the page's own Origin or `Sec-Fetch-Site:
    /// same-origin`, and neither of them may say something else. A browser
    /// that sends neither is refused.
    ///
    /// The page itself cannot ask for that, since nothing of it is loaded
    /// yet. A link the person opened comes as `none`, and one from a file,
    /// such as [`RedirectFile`], as `cross-site` or with the Origin `null`. A
    /// website can send the same, but the page holds no card and no secret,
    /// and the website cannot read it.
    fn is_own(&self, request: &Request, route: Option<Route>) -> Result<bool, Refusal> {
        let host = format!("127.0.0.1:{}", self.port);
        let own = format!("http://{host}");
        let origin = request.header("origin")?;
        let site = request.header("sec-fetch-site")?;
        let from_page = if route == Some(Route::Page) {
            origin.is_none_or(|from| from == own || from == "null")
                && site.is_none_or(|site| matches!(site, "same-origin" | "none" | "cross-site"))
        } else {
            (origin.is_some() || site.is_some())
                && origin.is_none_or(|from| from == own)
                && site.is_none_or(|site| site == "same-origin")
        };
        Ok(from_page && request.header("host")? == Some(host.as_str()))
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
        .map(|path| {
            path.to_string_lossy()
                .trim_end_matches(std::path::is_separator)
                .to_owned()
        })
        .filter(|path| !path.is_empty())
        .collect();
    if cfg!(windows) {
        // Git and many other tools write `/` there.
        let slashes: Vec<String> = spellings
            .iter()
            .map(|path| path.replace('\\', "/"))
            .collect();
        spellings.extend(slashes);
    }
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

/// Characters that show nothing themselves, but turn the text around them or
/// split a word where nobody sees it. Not `heavy`'s list of all format
/// characters: some of those are visible signs of Arabic and other scripts.
fn is_hidden(c: char) -> bool {
    matches!(c,
        // Bidi marks, embeddings, overrides and isolates.
        '\u{61c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        // Soft hyphen, zero-width space, word joiner, invisible operators,
        // the old format controls and the byte order mark.
        | '\u{ad}' | '\u{34f}' | '\u{180e}' | '\u{200b}' | '\u{2060}'..='\u{2065}'
        | '\u{206a}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
        // Tags, a second, invisible ASCII.
        | '\u{e0000}'..='\u{e007f}')
}

/// The zero-width non-joiner and joiner.
fn is_joiner(c: char) -> bool {
    matches!(c, '\u{200c}' | '\u{200d}')
}

/// `text` without hidden characters. A joiner stays between two characters
/// that are not ASCII, where emoji, Persian and Indic scripts need it.
fn strip_hidden(text: &str) -> String {
    let joins = |near: Option<char>| {
        near.is_some_and(|c| !c.is_ascii() && !c.is_whitespace() && !is_joiner(c))
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text.chars().filter(|c| !is_hidden(*c)).peekable();
    while let Some(c) = rest.next() {
        if !is_joiner(c) || (joins(out.chars().next_back()) && joins(rest.peek().copied())) {
            out.push(c);
        }
    }
    out
}

/// Untrusted text as the terminal list cleans it, without hidden characters,
/// redacted once more (a card written by hand never was), and without the
/// home directory's path. In this order: a hidden character inside a secret
/// or a path must not keep it from being found.
fn clean(text: &str, homes: &[String]) -> String {
    let text = strip_hidden(&mv_board::layout::sanitize_field(text));
    let text = mv_core::redact::redact_text(&text);
    homes.iter().fold(text, |text, home| hide_home(&text, home))
}

/// `text`, or its start and an ellipsis if it has more than `most`
/// characters; `cut` is set then. For clean text only: a secret cut in half
/// would not be recognised any more.
fn clip(mut text: String, most: usize, cut: &mut bool) -> String {
    let mut starts = text.char_indices().map(|(at, _)| at).skip(most - 1);
    if let (Some(last), Some(_)) = (starts.next(), starts.next()) {
        text.truncate(last);
        text.push('…');
        *cut = true;
    }
    text
}

/// `void` says that the answer from the local page does not count.
fn state_words(state: &str, void: bool) -> &'static str {
    match state {
        "open" => "waiting for you",
        "void" => "waiting for you: the answer on the local page does not count",
        "waiting" => "answered on the local page, the hub has not passed it on yet",
        "sent" if void => "answered on the local page, passed on, but it does not count any more",
        "sent" => "answered on the local page, passed on",
        _ => "answered, recorded by the project",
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

/// Why the question of `row` cannot be answered on the page, in one sentence
/// and what to do instead; `None` when it can. What is stored has to be
/// ordinary ([`backlog::not_for_page`]) and shown as it is.
fn refused(row: &DecisionRow, homes: &[String]) -> Option<String> {
    let card = &row.card;
    let fits = |text: &str, most| clean(text, homes).chars().count() <= most;
    let why = if let Some(void) = row.void() {
        format!(
            "has an answer that does not count, because {}",
            void.as_str()
        )
    } else if card.annotations.iter().any(backlog::is_answer) {
        "was asked again after an earlier answer".to_owned()
    } else if let Some(reason) = backlog::not_for_page(card) {
        reason.to_string()
    } else if card
        .options
        .iter()
        .any(|option| clean(option, homes) != *option)
    {
        "has an option that cannot be shown exactly as it is".to_owned()
    } else if !fits(&card.title, MAX_FIELD)
        || !fits(&card.why, MAX_WHY)
        || !card.options.iter().all(|option| fits(option, MAX_FIELD))
    {
        "is too long to be shown in full".to_owned()
    } else {
        return None;
    };
    Some(format!(
        "This question {why}, so it cannot be answered here. Answer it in the hub pane."
    ))
}

/// The recorded answer as the page shows it: for one given here the option's
/// text from the answer's own record, or nothing if that does not say it.
fn answer_text(row: &DecisionRow, homes: &[String], cut: &mut bool) -> Option<String> {
    let answer = row.answer()?;
    let text = if answer.by == backlog::LOCAL_PAGE {
        &row.choice()?.option
    } else {
        &answer.note
    };
    Some(clip(clean(text, homes), MAX_FIELD, cut))
}

/// `ticket` makes the buttons of a card that may be answered.
fn card_json(
    row: &DecisionRow,
    homes: &[String],
    refused: Option<String>,
    ticket: Option<&str>,
) -> serde_json::Value {
    let card = &row.card;
    let mut cut = card.options.len() > MAX_OPTIONS;
    let mut shown = |text: &str, most| clip(clean(text, homes), most, &mut cut);
    let options: Vec<String> = card
        .options
        .iter()
        .take(MAX_OPTIONS)
        .map(|option| shown(option, MAX_FIELD))
        .collect();
    let asked_at = shown(&card.created_at, MAX_FIELD);
    let id = shown(&card.item, MAX_FIELD);
    let project = shown(&row.project, MAX_FIELD);
    let question = shown(&card.title, MAX_FIELD);
    let why = shown(&card.why, MAX_WHY);
    let answer = answer_text(row, homes, &mut cut);
    serde_json::json!({
        "answer": answer,
        "answered": !row.needs_answer(),
        "asked_at": asked_at,
        "id": id,
        "options": options,
        "project": project,
        "question": question,
        "recommended": card.recommendation,
        "refused": refused,
        "shortened": cut,
        "state": state_words(row.state(), row.void().is_some()),
        "ticket": ticket,
        "why": why,
    })
}

/// What the page says when it takes answers.
const ANSWERS: &str = "Choose an option to answer an ordinary question. This works for 8 hours \
    after the link was used; then the page only shows the cards. An answer given here never \
    approves a delete, spending, credentials, production or a release.";

/// The list, and the cards that may be answered from it by their tickets.
/// `rows` come in the terminal list's order, those that need an answer first,
/// so those are the ones that stay when there are too many.
fn report(
    mut rows: Vec<DecisionRow>,
    unreadable: &[String],
    hub: HubState,
    homes: &[String],
    answers: Result<(), Refusal>,
) -> (String, HashMap<String, DecisionRow>) {
    let left_out = rows.len().saturating_sub(MAX_CARDS);
    rows.truncate(MAX_CARDS);
    let mut offers = HashMap::new();
    let mut cards = Vec::new();
    for row in rows {
        let asks = row.needs_answer();
        let refused = asks.then(|| refused(&row, homes)).flatten();
        // Without random numbers there is no button.
        let ticket = (asks && refused.is_none() && answers.is_ok())
            .then(|| random_hex().ok())
            .flatten();
        cards.push(card_json(&row, homes, refused, ticket.as_deref()));
        if let Some(ticket) = ticket {
            offers.insert(ticket, row);
        }
    }
    let list = serde_json::json!({
        "answers": answers.map_or_else(|why| why.text, |()| ANSWERS),
        "cards": cards,
        "hub": hub_words(hub),
        "left_out": left_out,
        "unreadable": unreadable,
    });
    (list.to_string(), offers)
}

// --- answers ---------------------------------------------------------------

/// A card that the page may answer once.
enum Offer {
    /// Exactly as it was when the list was made.
    Open(Box<DecisionRow>),
    /// What the page was told when it was answered.
    Used { option: String, hub_told: bool },
}

struct List {
    made: Moment,
    replaced: Option<Moment>,
    offers: HashMap<String, Offer>,
}

impl List {
    fn works(&self, now: Moment) -> bool {
        now.since(self.made) < TICKET && self.replaced.is_none_or(|at| now.since(at) < OVERLAP)
    }
}

/// What the buttons of the last lists stand for.
#[derive(Default)]
struct Tickets(VecDeque<List>);

impl Tickets {
    fn add(&mut self, offers: HashMap<String, DecisionRow>, made: Moment) {
        if let Some(last) = self.0.back_mut() {
            last.replaced = Some(made);
        }
        let open = |(ticket, row)| (ticket, Offer::Open(Box::new(row)));
        self.0.push_back(List {
            made,
            replaced: None,
            offers: offers.into_iter().map(open).collect(),
        });
        self.0.retain(|list| list.works(made));
        while self.0.len() > MAX_LISTS {
            self.0.pop_front();
        }
    }

    /// The offers that `ticket` is among, if it still works.
    fn with(&mut self, ticket: &str, now: Moment) -> Option<&mut HashMap<String, Offer>> {
        let mut lists = self.0.iter_mut().filter(|list| list.works(now));
        lists
            .find(|list| list.offers.contains_key(ticket))
            .map(|list| &mut list.offers)
    }
}

/// The real [`Desk`]: the configured projects' cards.
struct Cards {
    config: Config,
    herdr: String,
    homes: Vec<String>,
    /// Held until an answer is written, so of two clicks on one button the
    /// second finds it used.
    tickets: Mutex<Tickets>,
}

impl Cards {
    fn new(config: Config, herdr: String, homes: Vec<String>) -> Self {
        Self {
            config,
            herdr,
            homes,
            tickets: Mutex::default(),
        }
    }

    fn tickets(&self) -> MutexGuard<'_, Tickets> {
        self.tickets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer_at(&self, ticket: &str, option: usize, now: Moment) -> Result<String, Refusal> {
        let mut tickets = self.tickets();
        let offers = tickets.with(ticket, now).ok_or(STALE)?;
        let row = match offers.get(ticket) {
            Some(Offer::Used { option, hub_told }) => {
                return Ok(recorded_json(option, *hub_told, true));
            }
            Some(Offer::Open(row)) => row,
            None => return Err(STALE),
        };
        let chosen = option
            .checked_sub(1)
            .and_then(|index| row.card.options.get(index))
            .ok_or(MALFORMED)?
            .clone();
        let answered = match backlog::answer(&row.root, &row.card, option, None) {
            Ok(answered) => answered,
            Err(error) => {
                offers.remove(ticket);
                return Err(why_not(&error));
            }
        };
        // The recorded answer was the last thing to touch the card.
        let when = &answered.updated_at;
        let hub_told = leave_for_hub(&self.config, &row.project, &answered.item, when).is_ok();
        let reply = recorded_json(&chosen, hub_told, false);
        let used = Offer::Used {
            option: chosen,
            hub_told,
        };
        offers.insert(ticket.to_owned(), used);
        Ok(reply)
    }
}

/// `option` was shown exactly as it is stored, or there was no button for it.
/// `state` is what the card says until the page lists it again.
fn recorded_json(option: &str, hub_told: bool, already: bool) -> String {
    serde_json::json!({
        "already": already,
        "hub_told": hub_told,
        "option": option,
        "state": state_words("waiting", false),
    })
    .to_string()
}

fn why_not(error: &BacklogError) -> Refusal {
    match error {
        BacklogError::QuestionChanged { .. } => CHANGED,
        BacklogError::ItemNotAsked { .. } | BacklogError::UnknownItem { .. } => CLOSED,
        BacklogError::AlreadyAnswered { .. } => ANSWERED,
        BacklogError::NotForPage { .. } => NOT_HERE,
        _ => NOT_SAVED,
    }
}

impl Desk for Cards {
    fn list(&self, answers: Result<(), Refusal>) -> String {
        let made = Moment::now();
        let (rows, problems) = collect_decisions(&self.config);
        // A problem starts with its project and goes on with the path of a
        // file.
        let unreadable: Vec<String> = self
            .config
            .projects
            .keys()
            .filter(|name| {
                let start = format!("{name}: ");
                problems.iter().any(|problem| problem.starts_with(&start))
            })
            .map(|name| clean(name, &self.homes))
            .collect();
        let hub = hub_state(&self.config, &self.herdr);
        let (list, offers) = report(rows, &unreadable, hub, &self.homes, answers);
        self.tickets().add(offers, made);
        list
    }

    fn answer(&self, ticket: &str, option: usize) -> Result<String, Refusal> {
        self.answer_at(ticket, option, Moment::now())
    }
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

/// Where a private file can go, best first. On Linux the runtime directory
/// is this account's alone; on macOS the temporary one is.
fn private_places(runtime: Option<OsString>) -> Vec<PathBuf> {
    let runtime = runtime.map(PathBuf::from).filter(|path| path.is_absolute());
    runtime.into_iter().chain([std::env::temp_dir()]).collect()
}

/// A page that goes to `link` at once. It holds nothing else.
fn redirect_page(link: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"refresh\" content=\"0; url={link}\">\n\
         <title>Open decisions</title>\n\
         <p><a href=\"{link}\">Go to the open decisions</a></p>\n</html>\n"
    )
}

/// Write a file that only this account can read. It must be new: the system
/// neither opens an existing file nor follows a link.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    mv_core::atomic::create_owner_read_write_only(path, text.as_bytes())
}

/// The file that takes the browser to the link, alone in a directory of its
/// own. Dropping it removes both. A run that is killed leaves them behind,
/// but the code in there died with its server.
struct RedirectFile {
    directory: PathBuf,
}

impl RedirectFile {
    fn create(place: &Path, link: &str) -> io::Result<Self> {
        // An absolute path is never taken for an option of the opener.
        let place = mv_core::path::canonical(place)?;
        let directory = place.join(format!("multiverse-web-{}", &random_hex()?[..16]));
        mv_core::private::create_dir(&directory)?;
        let file = Self { directory };
        write_private(&file.path(), &redirect_page(link))?;
        Ok(file)
    }

    fn path(&self) -> PathBuf {
        self.directory.join("open.html")
    }
}

impl Drop for RedirectFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path());
        let _ = fs::remove_dir(&self.directory);
    }
}

/// The command that opens `file` in the browser. Other accounts can see its
/// arguments, so it must never get the link.
fn opener(file: &Path) -> io::Result<Command> {
    opener_on_path(file, std::env::var_os("PATH").as_deref())
}

fn opener_on_path(file: &Path, _path: Option<&std::ffi::OsStr>) -> io::Result<Command> {
    #[cfg(unix)]
    let mut command = Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    #[cfg(windows)]
    let mut command = {
        let program = mv_engine::usage::program_on_path("rundll32.exe", _path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no rundll32.exe on PATH"))?;
        let mut command = Command::new(program);
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    command
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Ctrl-C here must not end a browser that the opener started.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console of its own, and no terminal events from this one.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(DETACHED_PROCESS);
    }
    Ok(command)
}

/// Open `file` in the browser. On Windows the exit code says nothing about
/// whether the browser used it; Opening's existing deadline reports that.
fn open_in_browser(file: &Path) -> bool {
    let Ok(mut command) = opener(file) else {
        return false;
    };
    let status = command.status();
    if cfg!(windows) {
        status.is_ok()
    } else {
        status.is_ok_and(|status| status.success())
    }
}

fn link_text(link: &str, lives: Duration) -> String {
    format!(
        "Open this link in a browser. It works once, until {} minutes after the start:\n  {link}",
        lives.as_secs() / 60
    )
}

/// The link on its way to the browser. Dropping it removes the file.
struct Opening {
    /// Gone once the code is used or dead.
    file: Option<RedirectFile>,
    /// What to print if the browser does not come. Gone once that is printed
    /// or the code is used or dead.
    text: Option<String>,
    /// Whether the opener took the file, once it has ended.
    opened: Receiver<bool>,
    late: Instant,
}

impl Opening {
    /// To be called again and again while the server runs.
    fn look(&mut self, server: &Server, now: Instant, say: impl Fn(&str)) {
        if !server.gate().code_waits(now) {
            self.file = None;
            self.text = None;
            return;
        }
        let why = if self.opened.try_recv() == Ok(false) {
            "No browser opened."
        } else if now >= self.late {
            // Some browsers on Linux run in a sandbox that cannot read the
            // file, and the opener does not know.
            "The browser has not used the link yet."
        } else {
            return;
        };
        if let Some(text) = self.text.take() {
            say(&format!("{why} {text}"));
        }
    }
}

/// Send the browser to the link with `open`, which gets the path of a file
/// in one of `places`. Or `say` the link: when asked to, when the browser is
/// elsewhere, or when there is no such file.
fn hand_over(
    server: &Server,
    link: &str,
    how: Handover,
    places: &[PathBuf],
    open: impl FnOnce(&Path) -> bool + Send + 'static,
    say: impl Fn(&str),
) -> Option<Opening> {
    let text = link_text(link, server.limits.code);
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
            let file = places
                .iter()
                .find_map(|place| RedirectFile::create(place, link).ok());
            let Some(file) = file else {
                say(&format!("No browser opened. {text}"));
                return None;
            };
            let (tell, opened) = mpsc::channel();
            let path = file.path();
            // Some openers stay until the browser ends, so nobody waits here.
            thread::spawn(move || tell.send(open(&path)));
            return Some(Opening {
                file: Some(file),
                text: Some(text),
                opened,
                late: Instant::now() + server.limits.late,
            });
        }
    }
    None
}

/// Why a page started like this takes no answers, and that for the terminal.
fn starts_showing_only(read_only: bool, agent: Option<String>) -> Option<(Refusal, String)> {
    if read_only {
        let why = "MULTIVERSE_READ_ONLY=1 is set".to_owned();
        return Some((READ_ONLY, why));
    }
    agent.map(|why| (BY_AGENT, why))
}

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let config = super::load_config(args)?;
    let failed = |error: io::Error| {
        Failure::Operation(format!("could not start the local decisions page: {error}"))
    };
    let (herdr, homes) = (herdr_binary(), home_spellings());
    let read_only = std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1");
    let agent = agent_caller(
        std::env::var_os("MULTIVERSE_TASK_ID").is_some(),
        std::env::current_dir().and_then(fs::canonicalize),
        std::env::var("HERDR_PANE_ID").ok().as_deref(),
        || fetch_live_agents(&herdr),
    );
    let shows_only = starts_showing_only(read_only, agent);
    let answers = match &shows_only {
        Some((_, why)) => {
            format!("It only shows them: {why}. Give your answers in the hub pane.")
        }
        None => {
            for problem in repair_notices(&config) {
                eprintln!("the hub was not told of the answer to {problem}");
            }
            format!(
                "It takes answers to ordinary questions for {} hours after the link is used.",
                ANSWERING.as_secs() / 3600
            )
        }
    };
    let desk = Cards::new(config, herdr, homes);
    let (server, link) =
        Server::bind(LIMITS, shows_only.map(|(why, _)| why), desk).map_err(failed)?;
    let signals = SignalFlags::install().map_err(failed)?;
    println!(
        "The open decisions are on a local page at 127.0.0.1:{}. {answers}\n\
         Press Ctrl-C here to stop it. It stops by itself after {} minutes without use.",
        server.port,
        LIMITS.idle.as_secs() / 60
    );
    let how = handover(
        args.get_flag("no-open"),
        !cfg!(any(target_os = "macos", windows)),
        |name| std::env::var_os(name).is_some_and(|value| !value.is_empty()),
    );
    let say = |text: &str| println!("{text}");
    let places = private_places(std::env::var_os("XDG_RUNTIME_DIR"));
    let mut opening = hand_over(&server, &link, how, &places, open_in_browser, say);
    let stopped = server.serve(|| {
        if let Some(opening) = &mut opening {
            opening.look(&server, Instant::now(), say);
        }
        signals.take().is_some()
    });
    drop(opening);
    match stopped {
        Stopped::Asked => println!("stopped."),
        Stopped::Idle => println!("stopped: nobody used the page."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::pickers::tests::{answer_on_page, decision};
    use mv_state::backlog::BacklogItem;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;
    use std::thread::JoinHandle;

    /// Long enough for any loaded machine; a test that reaches it fails.
    const HANG_GUARD: Duration = Duration::from_secs(120);
    const LONG: Limits = Limits {
        code: HANG_GUARD,
        late: LIMITS.late,
        idle: HANG_GUARD,
        transfer: HANG_GUARD,
    };
    const CARDS: &str = r#"{"cards":"CARD-TEXT"}"#;
    const JSON_TYPE: &str = "Content-Type: application/json\r\n";

    fn click_body(ticket: &str, option: usize) -> String {
        serde_json::json!({ "ticket": ticket, "option": option }).to_string()
    }

    /// A desk that only shows what it is given, and repeats a click.
    impl<F: Fn() -> String + Send + Sync> Desk for F {
        fn list(&self, _: Result<(), Refusal>) -> String {
            self()
        }

        fn answer(&self, ticket: &str, option: usize) -> Result<String, Refusal> {
            Ok(format!("{ticket} {option}"))
        }
    }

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
            Self::collecting(limits, move || cards.clone())
        }

        fn collecting(limits: Limits, cards: impl Fn() -> String + Send + Sync + 'static) -> Self {
            let collected = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&collected);
            Self::with_desk(limits, None, collected, move || {
                counter.fetch_add(1, Ordering::SeqCst);
                cards()
            })
        }

        fn with_desk(
            limits: Limits,
            shows_only: Option<Refusal>,
            collected: Arc<AtomicUsize>,
            desk: impl Desk + 'static,
        ) -> Self {
            let (server, link) = Server::bind(limits, shows_only, desk).unwrap();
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

        /// The Host and what a browser adds when the page asks.
        fn own(&self) -> String {
            let (host, port) = (self.host(), self.port);
            format!("{host}Origin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\n")
        }

        /// A request from the page. `headers` are more whole lines.
        fn send(&self, line: &str, headers: &str, body: &str) -> String {
            let length = match body.len() {
                0 => String::new(),
                length => format!("Content-Length: {length}\r\n"),
            };
            let own = self.own();
            self.raw(format!("{line} HTTP/1.1\r\n{own}{headers}{length}\r\n{body}").as_bytes())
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
                "POST /cards",
                &format!("X-Multiverse-Session: {token}\r\n"),
                "",
            )
        }

        /// A click as the page sends it.
        fn click(&self, token: &str, ticket: &str, option: usize) -> String {
            self.send(
                "POST /answer",
                &format!("X-Multiverse-Session: {token}\r\n{JSON_TYPE}"),
                &click_body(ticket, option),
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
    fn wrong_tries_do_not_use_up_the_code() {
        let running = Running::new(LONG);
        for _ in 0..100 {
            assert_eq!(status(&running.exchange("wrong")), "403");
        }
        running.session();
    }

    #[test]
    fn the_code_dies_after_two_minutes() {
        assert_eq!(LIMITS.code, Duration::from_secs(120));
        let (server, link) = Server::bind(LONG, None, String::new).unwrap();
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
        let ask = |line: &str, headers: &str| {
            let session = format!("X-Multiverse-Session: {token}\r\n");
            running.raw(format!("{line} HTTP/1.1\r\n{headers}{session}\r\n").as_bytes())
        };
        let host = running.host();
        let origin = format!("Origin: http://127.0.0.1:{port}\r\n");
        const SITE: &str = "Sec-Fetch-Site: same-origin\r\n";
        let refused = |line: &str, headers: &str| {
            let reply = ask(line, headers);
            assert_eq!(status(&reply), "403", "{line} {headers:?}: {reply}");
            assert_eq!(body(&reply), format!("{}\n", NOT_OURS.text));
        };
        const DATA: [&str; 4] = [
            "POST /cards",
            "POST /session",
            "POST /answer",
            "GET /nothing",
        ];
        for line in ["GET /", DATA[0], DATA[1], DATA[2], DATA[3]] {
            for name in [
                String::new(),
                "Host: 127.0.0.1\r\n".to_owned(),
                format!("Host: localhost:{port}\r\n"),
                format!("Host: evil.example:{port}\r\n"),
                format!("Host: 127.0.0.1:{port}.evil.example\r\n"),
                format!("Host: 127.0.0.1:{}\r\n", port ^ 1),
            ] {
                refused(line, &format!("{name}{origin}{SITE}"));
            }
            // One right header does not make up for a wrong one.
            for from in [
                "http://evil.example".to_owned(),
                format!("http://localhost:{port}"),
                format!("http://127.0.0.1:{}", port ^ 1),
                format!("https://127.0.0.1:{port}"),
            ] {
                refused(line, &format!("{host}Origin: {from}\r\n"));
                refused(line, &format!("{host}Origin: {from}\r\n{SITE}"));
            }
            refused(line, &format!("{host}Sec-Fetch-Site: same-site\r\n"));
            refused(
                line,
                &format!("{host}{origin}Sec-Fetch-Site: same-site\r\n"),
            );
        }
        // What a page from a file or a typed link sends opens the page, and
        // so does an old browser that says nothing. Nothing else opens so.
        for from in [
            "",
            "Origin: null\r\n",
            "Sec-Fetch-Site: none\r\n",
            "Sec-Fetch-Site: cross-site\r\n",
            "Origin: null\r\nSec-Fetch-Site: cross-site\r\n",
        ] {
            let reply = ask("GET /", &format!("{host}{from}"));
            assert_eq!(status(&reply), "200", "{from:?}: {reply}");
            for line in DATA {
                refused(line, &format!("{host}{from}"));
            }
        }
        for line in ["POST /cards", "POST /answer"] {
            for from in ["Sec-Fetch-Site: none\r\n", "Sec-Fetch-Site: cross-site\r\n"] {
                refused(line, &format!("{host}{origin}{from}"));
            }
            refused(line, &format!("{host}Origin: null\r\n{SITE}"));
        }
        // Two of one header: nobody can say which one counts.
        for twice in ["Host: evil.example\r\n", &host, &origin, SITE] {
            let reply = ask("POST /cards", &format!("{host}{origin}{SITE}{twice}"));
            assert_eq!(status(&reply), "400", "{reply}");
        }
        assert_eq!(running.collected(), 0);

        // Either proof will do: not every browser sends both.
        for own in [origin.clone(), SITE.to_owned(), format!("{origin}{SITE}")] {
            let reply = ask("POST /cards", &format!("{host}{own}"));
            assert_eq!(status(&reply), "200", "{own:?}: {reply}");
            assert!(!reply.to_lowercase().contains("access-control"), "{reply}");
        }
    }

    #[test]
    fn a_strangers_request_does_not_touch_the_code() {
        let running = Running::new(LONG);
        let (host, code) = (running.host(), &running.code);
        for from in ["", "Origin: http://evil.example\r\n"] {
            let length = code.len();
            let reply = running.raw(
                format!(
                    "POST /session HTTP/1.1\r\n{host}{from}Content-Length: {length}\r\n\r\n{code}"
                )
                .as_bytes(),
            );
            assert_eq!(status(&reply), "403");
            assert_eq!(body(&reply), format!("{}\n", NOT_OURS.text));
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
        let refused = running.send("POST /cards", "", "");
        assert_eq!(status(&refused), "403");
        assert!(!refused.contains("CARD-TEXT"));
        // The code is not a token, before or after it was used.
        assert_eq!(running.cards(&running.code), refused);
        let token = running.session();
        for wrong in ["", &running.code, &token[1..]] {
            assert_eq!(running.cards(wrong), refused);
        }
        let cookie = format!("Cookie: session={token}\r\n");
        assert_eq!(running.send("POST /cards", &cookie, ""), refused);
        assert_eq!(running.collected(), 0);
        assert_eq!(body(&running.cards(&token)), CARDS);
        assert_eq!(running.collected(), 1);
    }

    // Rule 5.
    #[test]
    fn there_are_four_routes_and_no_other() {
        // `reply` serves nothing that is not in this table.
        assert_eq!(
            ROUTES,
            [
                ("GET", "/", Route::Page),
                ("POST", "/session", Route::Session),
                ("POST", "/cards", Route::Cards),
                ("POST", "/answer", Route::Answer),
            ]
        );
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
            "GET /cards",
            "GET /answer",
            "POST /",
            "POST /answer/",
            "POST /answer?option=1",
            "POST /answers",
        ] {
            let reply = running.send(line, &session, "");
            assert_eq!(status(&reply), "404", "{line}: {reply}");
            assert_eq!(body(&reply), format!("{}\n", NOT_FOUND.text));
        }
        // A secret in the address would end up in histories and logs.
        let line = format!("POST /cards?session={token}");
        assert_eq!(status(&running.send(&line, "", "")), "404");
        assert_eq!(running.collected(), 0);
    }

    // Rule 6.
    #[test]
    fn only_get_and_post_are_served() {
        let running = Running::new(LONG);
        let session = format!("X-Multiverse-Session: {}\r\n", running.session());
        for method in ["PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "CONNECT"] {
            for target in ["/", "/cards", "/session", "/answer"] {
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
        let host = running.own();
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
        // Two bodies where none belongs, two longer than announced, and no
        // UTF-8.
        requests.push(format!("POST /cards HTTP/1.1\r\n{host}Content-Length: 1\r\n\r\nx").into());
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
        let own = running.own();
        let request = format!("POST /cards HTTP/1.1\r\n{own}X-Multiverse-Session: {token}\r\n\r\n");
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

    #[test]
    fn one_card_list_is_made_at_a_time() {
        let (inside, most) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
        let seen = Arc::clone(&most);
        let running = Running::collecting(LONG, move || {
            seen.fetch_max(inside.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            // Long enough for the others to come in, if they could.
            thread::sleep(Duration::from_millis(200));
            inside.fetch_sub(1, Ordering::SeqCst);
            CARDS.to_owned()
        });
        let token = running.session();
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| assert_eq!(body(&running.cards(&token)), CARDS));
            }
        });
        assert_eq!(running.collected(), 4);
        assert_eq!(most.load(Ordering::SeqCst), 1);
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
                "Cross-Origin-Opener-Policy: same-origin",
                "Referrer-Policy: no-referrer",
                "X-Content-Type-Options: nosniff",
                "X-Frame-Options: DENY",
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
        // One place asks, with a POST that carries the page's Origin.
        assert_eq!(PAGE.matches("fetch(").count(), 1);
        let asking = PAGE.split_once("fetch(").unwrap().1;
        let asking = asking.split_once(");").unwrap().0;
        assert!(asking.contains("method: \"POST\", referrerPolicy: \"same-origin\""));
        assert_eq!(PAGE.matches("await ask(").count(), 3);
        for route in ["ask(\"/session\"", "ask(\"/cards\"", "ask(\"/answer\""] {
            assert!(PAGE.contains(route), "{route}");
        }
    }

    #[test]
    fn the_page_keeps_every_card_text_apart_and_says_what_is_missing() {
        for part in [
            "add(add(root, \"p\", \"Project: \"), \"bdi\")",
            "add(heading, \"bdi\")",
            "add(whyLine, \"bdi\")",
            "add(choice, \"bdi\")",
            "add(fact(\"Answer\"), \"bdi\")",
            "add(more, \"bdi\")",
            "add(fact(\"Card\"), \"bdi\")",
            "showIf(item.more, card.shortened)",
            "showIf(byId(\"left-out\"), report.left_out > 0)",
        ] {
            assert_eq!(PAGE.matches(part).count(), 1, "{part}");
        }
        assert_eq!(PAGE.matches("multiverse backlog show ").count(), 2);
    }

    #[test]
    fn the_page_says_on_the_card_itself_that_an_answer_was_recorded() {
        for part in [
            "\"Already recorded\" : \"Recorded\"}: ${done.option}. ${hub}`",
            "\"The hub will repeat it to you.\"",
            // The facts below it say so too.
            "${done.option}. ${hub}`, done.state, done.option);",
            "setText(item.state, state);\n    setAnswer(item, answer);",
            "note.setAttribute(\"role\", \"status\")",
        ] {
            assert_eq!(PAGE.matches(part).count(), 1, "{part}");
        }
    }

    #[test]
    fn the_page_keeps_answered_and_refused_cards_at_their_first_height_until_reload() {
        let keeping = PAGE.split_once("function keep(item) {").unwrap().1;
        let keeping = keeping.split_once("\n}").unwrap().0;
        let guard = keeping.find("if (item.kept) return;").unwrap();
        let measure = keeping
            .find("item.root.style.height = `${item.root.getBoundingClientRect().height}px`;")
            .unwrap();
        assert!(guard < measure);
        assert!(keeping.contains("item.root.tabIndex = 0;"));
        let card_style = PAGE.split_once(".card {").unwrap().1;
        let card_style = card_style.split_once('}').unwrap().0;
        assert!(card_style.contains("overflow: auto; scrollbar-gutter: stable;"));
        for banned in [
            "minHeight",
            "showIf(item.facts, false)",
            "showIf(item.options, false)",
            "KEEP_MS",
            "mayGo(",
            "letGo(",
        ] {
            assert!(!PAGE.contains(banned), "{banned}");
        }
        let telling = PAGE.split_once("function tell(item, text) {").unwrap().1;
        let telling = telling.split_once("\n}").unwrap().0;
        assert!(telling.find("keep(item);").unwrap() < telling.find("write(item, text);").unwrap());
        assert!(PAGE.contains("tell(item, (await reply.text()).trim());"));
        assert!(
            PAGE.contains("const reload = add(byId(\"refresh\"), \"button\", \"Refresh cards\");")
        );
        assert!(PAGE.contains("reload.addEventListener(\"click\", () => location.reload());"));
    }

    #[test]
    fn the_page_keeps_focused_choices_when_an_answer_arrives_from_elsewhere() {
        let showing = PAGE
            .split_once("function show(report, started) {")
            .unwrap()
            .1;
        let showing = showing.split_once("\n}").unwrap().0;
        let answered = showing
            .find("card.answered && sections[0].contains(item.root)")
            .unwrap();
        let finish = showing.find("finish(item, card.answer !== null").unwrap();
        let remove = showing.find("item.root.remove()").unwrap();
        assert!(answered < finish && finish < remove);
        assert!(showing.contains("&& started > item.until)"));
        assert!(showing.contains("if (item.kept) {"));
        assert!(PAGE.contains("if (kept.has(root)) continue;"));

        let finishing = PAGE
            .split_once("function finish(item, text, state, answer) {")
            .unwrap()
            .1;
        let finishing = finishing.split_once("\n}").unwrap().0;
        for part in [
            "keep(item);",
            "setOff(item, true);",
            "write(item, text);",
            "setAnswer(item, answer);",
        ] {
            assert!(finishing.contains(part), "{part}");
        }
        assert!(!finishing.contains(".focus("));
        assert!(!finishing.contains("showIf("));
        assert!(PAGE.contains("String(off || !item.ticket)"));

        let filling = PAGE
            .split_once("function fill(item, card, started) {")
            .unwrap()
            .1;
        let kept = filling.split_once("if (item.kept) {").unwrap().1;
        let kept = kept.split_once("} else {").unwrap().0;
        assert!(kept.contains("if (started <= item.until) return;"));
        assert!(kept.contains("item.ticket = item.text === text ? card.ticket : null;"));
        assert!(!kept.contains("replaceChildren"));
        assert!(!kept.contains("setText"));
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
    fn hidden_characters_are_removed_before_anything_is_looked_for() {
        let homes = ["/home/me".to_owned()];
        for hidden in [
            '\u{ad}',
            '\u{34f}',
            '\u{61c}',
            '\u{180e}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{200e}',
            '\u{200f}',
            '\u{202a}',
            '\u{202b}',
            '\u{202c}',
            '\u{202d}',
            '\u{202e}',
            '\u{2060}',
            '\u{2061}',
            '\u{2064}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{206a}',
            '\u{206f}',
            '\u{feff}',
            '\u{fff9}',
            '\u{e0001}',
            '\u{e0041}',
            '\u{e007f}',
        ] {
            let cleaned = |text: &str| clean(&text.replace('_', &hidden.to_string()), &homes);
            assert_eq!(cleaned("_a_b_ _"), "ab ", "{hidden:?}");
            assert_eq!(cleaned("/ho_me/me/x"), "~/x", "{hidden:?}");
            let secret = cleaned("pass_word=topsecret_value");
            assert!(!secret.contains("topsecret"), "{hidden:?}: {secret}");
        }
        // Joiners stay where a script or an emoji needs them, one at a time.
        for needed in [
            "\u{1f469}\u{200d}\u{1f4bb}",
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}",
            "\u{915}\u{94d}\u{200d}\u{937}",
        ] {
            assert_eq!(clean(needed, &[]), needed);
        }
        assert_eq!(clean("é\u{200d}\u{200c}\u{200d}é", &[]), "é\u{200d}é");
        for alone in ["é\u{200d}", "\u{200d}é", "é\u{200d} é", "a\u{200d}é"] {
            assert!(!clean(alone, &[]).contains('\u{200d}'), "{alone:?}");
        }
        // Visible signs of the same Unicode category are text.
        assert_eq!(clean("\u{600}\u{661}", &[]), "\u{600}\u{661}");
    }

    fn shown(rows: &[DecisionRow]) -> serde_json::Value {
        let homes = ["/home/me".to_owned()];
        let (list, _) = report(rows.to_vec(), &[], HubState::Up, &homes, Ok(()));
        serde_json::from_str(&list).unwrap()
    }

    #[test]
    fn long_cards_are_shortened_after_cleaning_and_say_so() {
        let mut row = decision();
        let at = |most: usize| "ü".repeat(most);
        row.card.why = at(MAX_WHY);
        row.card.title = at(MAX_FIELD);
        row.card.item = at(MAX_FIELD);
        row.project = at(MAX_FIELD);
        row.card.options = vec![at(MAX_FIELD); MAX_OPTIONS];
        let whole = &shown(std::slice::from_ref(&row))["cards"][0];
        assert_eq!(whole["shortened"], false);
        assert_eq!(whole["why"], at(MAX_WHY));
        assert_eq!(whole["options"], serde_json::json!(row.card.options));
        assert_eq!((MAX_WHY, MAX_FIELD, MAX_OPTIONS), (4000, 500, 20));

        type Change = fn(&mut DecisionRow);
        let changes: [(&str, usize, Change); 6] = [
            ("why", MAX_WHY, |row| row.card.why.push('x')),
            ("question", MAX_FIELD, |row| row.card.title.push('x')),
            ("id", MAX_FIELD, |row| row.card.item.push('x')),
            ("project", MAX_FIELD, |row| row.project.push('x')),
            ("asked_at", MAX_FIELD, |row| {
                row.card.created_at = "ü".repeat(MAX_FIELD + 1);
            }),
            ("options", MAX_FIELD, |row| row.card.options[1].push('x')),
        ];
        for (name, most, change) in changes {
            let mut long = decision();
            long.project.clone_from(&row.project);
            long.card.clone_from(&row.card);
            change(&mut long);
            let card = &shown(&[long])["cards"][0];
            assert_eq!(card["shortened"], true, "{name}");
            let text = match &card[name] {
                serde_json::Value::Array(options) => &options[1],
                text => text,
            };
            assert_eq!(*text, format!("{}…", at(most - 1)), "{name}");
        }

        let mut row = decision();
        row.card.options = (0..=MAX_OPTIONS).map(|n| n.to_string()).collect();
        let card = &shown(&[row])["cards"][0];
        assert_eq!(card["options"].as_array().unwrap().len(), MAX_OPTIONS);
        assert_eq!(card["shortened"], true);

        // A path across the limit is found before the cut, and so is a secret.
        let mut row = decision();
        row.card.why = format!("{} /home/me/notes", "x".repeat(MAX_WHY - 5));
        let why = shown(&[row])["cards"][0]["why"].to_string();
        assert!(why.ends_with("x ~/n…\""), "{why}");
    }

    #[test]
    fn too_many_cards_are_left_out_from_the_end_and_counted() {
        let rows = |count: usize| {
            let row = |n: usize| {
                let mut row = decision();
                row.card.item = n.to_string();
                row
            };
            (0..count).map(row).collect::<Vec<_>>()
        };
        assert_eq!(MAX_CARDS, 200);
        for (count, left_out) in [(0, 0), (MAX_CARDS, 0), (MAX_CARDS + 3, 3)] {
            let report = shown(&rows(count));
            let cards = report["cards"].as_array().unwrap();
            assert_eq!(cards.len(), count - left_out);
            assert_eq!(report["left_out"], left_out);
            for (n, card) in cards.iter().enumerate() {
                assert_eq!(card["id"], n.to_string());
            }
        }
    }

    #[test]
    fn a_state_is_said_in_plain_words() {
        for (state, void, words) in [
            ("open", false, "waiting for you"),
            (
                "void",
                true,
                "waiting for you: the answer on the local page does not count",
            ),
            (
                "waiting",
                false,
                "answered on the local page, the hub has not passed it on yet",
            ),
            ("sent", false, "answered on the local page, passed on"),
            (
                "sent",
                true,
                "answered on the local page, passed on, but it does not count any more",
            ),
            ("recorded", false, "answered, recorded by the project"),
        ] {
            assert_eq!(state_words(state, void), words);
        }
    }

    // What the page may answer.
    /// A project and a hub on disk, and the desk over them.
    struct Place {
        root: PathBuf,
        hub: PathBuf,
        desk: Cards,
        _directory: tempfile::TempDir,
    }

    impl Place {
        fn new() -> Self {
            Self::with_hub(true)
        }

        fn with_hub(configured: bool) -> Self {
            let directory = mv_core::test_support::private_tempdir();
            let base = directory.path().to_owned();
            let (root, hub) = (base.join("project"), base.join("hub"));
            let mut toml = format!("[projects.sandbox]\npath = {:?}\n", root.to_str().unwrap());
            fs::create_dir(&root).unwrap();
            fs::create_dir(&hub).unwrap();
            if configured {
                let name = mv_state::activity::HUB_PROJECT_NAME;
                toml += &format!("[projects.{name}]\npath = {:?}\n", hub.to_str().unwrap());
            }
            let config = mv_config::load::load_config_str(&toml, &base.join("config.toml"));
            // No Herdr is there to be asked.
            let herdr = base.join("no-herdr").to_str().unwrap().to_owned();
            Self {
                root,
                hub,
                desk: Cards::new(config.unwrap(), herdr, Vec::new()),
                _directory: directory,
            }
        }

        fn ask_as(&self, options: &[&str], ordinary: bool) -> BacklogItem {
            let options: Vec<String> = options.iter().map(ToString::to_string).collect();
            backlog::ask(
                &self.root,
                "Which fix comes first?",
                &options,
                2,
                ordinary,
                "sandbox",
                "Both are ready.",
                None,
                None,
                "P2",
                None,
            )
            .unwrap()
        }

        fn ask(&self) -> BacklogItem {
            self.ask_as(&["the parser", "the tests"], true)
        }

        fn cards(&self) -> Vec<serde_json::Value> {
            let list: serde_json::Value = serde_json::from_str(&self.desk.list(Ok(()))).unwrap();
            list["cards"].as_array().unwrap().clone()
        }

        /// The ticket of the only card, from a new list.
        fn ticket(&self) -> String {
            let cards = self.cards();
            assert_eq!(cards.len(), 1);
            cards[0]["ticket"].as_str().expect("a ticket").to_owned()
        }

        fn click(&self, ticket: &str, option: usize) -> Result<serde_json::Value, Refusal> {
            let reply = self.desk.answer(ticket, option)?;
            Ok(serde_json::from_str(&reply).unwrap())
        }

        fn log(&self) -> String {
            fs::read_to_string(self.root.join(".multiverse/routing.log")).unwrap()
        }

        /// Every answer that this page recorded.
        fn recorded(&self) -> Vec<String> {
            let items = backlog::read_items(&self.root, false);
            let notes = items.into_iter().flat_map(|item| item.annotations);
            notes
                .filter(|note| note.by == backlog::LOCAL_PAGE)
                .map(|note| note.note)
                .collect()
        }

        fn hub_mail(&self) -> Vec<String> {
            let hub = mv_state::activity::ProjectLog::open("multiverse", &self.hub);
            let messages = hub.inbox_messages().unwrap_or_default();
            messages.into_iter().map(|message| message.body).collect()
        }
    }

    fn recorded(option: &str, already: bool, hub_told: bool) -> serde_json::Value {
        serde_json::json!({
            "already": already,
            "hub_told": hub_told,
            "option": option,
            "state": "answered on the local page, the hub has not passed it on yet",
        })
    }

    #[test]
    fn a_click_is_recorded_once_and_the_hub_is_told_once() {
        let place = Place::new();
        let card = place.ask();
        let ticket = place.ticket();
        let first = place.click(&ticket, 2);
        assert_eq!(first, Ok(recorded("the tests", false, true)));
        let after = place.log();
        // The same button again, or its neighbour, writes nothing.
        for option in [2, 1, 2] {
            let again = place.click(&ticket, option);
            assert_eq!(again, Ok(recorded("the tests", true, true)));
        }
        assert_eq!(place.log(), after);
        assert_eq!(place.recorded(), ["2"]);
        let mail = place.hub_mail();
        assert_eq!(mail.len(), 1);
        assert!(mail[0].contains(&card.item), "{mail:?}");
        assert!(!mail[0].contains("HUMAN ("), "{mail:?}");

        let shown = &place.cards()[0];
        assert_eq!(shown["answer"], "the tests");
        assert_eq!(shown["answered"], true);
        for gone in ["ticket", "refused"] {
            assert_eq!(shown[gone], serde_json::Value::Null);
        }
        assert_eq!(shown["state"], state_words("waiting", false));
    }

    #[test]
    fn a_card_that_changed_after_the_click_shows_what_was_clicked_and_needs_an_answer() {
        for reopened in [false, true] {
            let place = Place::new();
            let card = place.ask();
            place.click(&place.ticket(), 2).unwrap();
            let log = mv_state::log::ProjectLog::new(&place.root);
            let write = |event: &str, fields: &[(&str, &str)]| {
                let mut all = vec![("item", card.item.as_str())];
                all.extend(fields);
                log.append_versioned(&card.created_at, event, &all).unwrap();
            };
            if reopened {
                write("annotation", &[("note", "\"reopened\""), ("by", "sandbox")]);
            }
            write(
                "backlog",
                &[
                    ("options", r#"["the parser", "the docs"]"#),
                    ("recommendation", "2"),
                    ("ordinary", "true"),
                ],
            );
            let shown = &place.cards()[0];
            assert_eq!(shown["options"][1], "the docs");
            assert_eq!(shown["answered"], false);
            assert!(shown["ticket"].is_null());
            let refused = shown["refused"].as_str().unwrap();
            assert!(refused.ends_with("Answer it in the hub pane."), "{refused}");
            if reopened {
                // A new question, which had an answer before.
                assert_eq!(shown["answer"], serde_json::Value::Null);
                assert_eq!(shown["state"], state_words("open", false));
                assert!(refused.contains("after an earlier answer"), "{refused}");
            } else {
                assert_eq!(shown["answer"], "the tests");
                assert_eq!(shown["state"], state_words("void", true));
                assert!(refused.contains("the card changed after it"), "{refused}");
            }
        }
    }

    #[test]
    fn an_answer_without_a_record_of_the_choice_shows_none() {
        let mut row = decision();
        answer_on_page(&mut row.card, 2);
        let before = shown(std::slice::from_ref(&row));
        assert_eq!(before["cards"][0]["answer"], "the tests");
        row.card.annotations[0].choice = None;
        let list = shown(&[row]);
        let card = &list["cards"][0];
        assert_eq!(card["answer"], serde_json::Value::Null);
        let refused = card["refused"].as_str().unwrap();
        assert!(
            refused.contains("does not say what was chosen"),
            "{refused}"
        );
    }

    #[test]
    fn of_two_simultaneous_answers_one_is_recorded() {
        // On one button, and on the buttons of two lists.
        for same in [true, false] {
            let place = Place::new();
            place.ask();
            let one = place.ticket();
            let two = if same { one.clone() } else { place.ticket() };
            let start = std::sync::Barrier::new(2);
            let click = |ticket: &str, option| {
                start.wait();
                place.click(ticket, option)
            };
            let replies = thread::scope(|scope| {
                let first = scope.spawn(|| click(&one, 1));
                let second = scope.spawn(|| click(&two, 2));
                [first.join().unwrap(), second.join().unwrap()]
            });
            let first = |reply: &Result<serde_json::Value, Refusal>| {
                reply.as_ref().is_ok_and(|reply| reply["already"] == false)
            };
            assert_eq!(replies.iter().filter(|reply| first(reply)).count(), 1);
            let late = replies.iter().find(|reply| !first(reply)).unwrap();
            match late {
                Ok(reply) => assert!(same && reply["already"] == true),
                Err(refusal) => assert!(!same && *refusal == ANSWERED),
            }
            assert_eq!(place.recorded().len(), 1);
            assert_eq!(place.hub_mail().len(), 1);
        }
    }

    #[test]
    fn a_ticket_works_for_ten_minutes_and_a_moment_after_a_newer_list() {
        assert_eq!(TICKET, Duration::from_secs(600));
        let start = Moment::now();
        // By either clock: the steady one may stand still in a sleep.
        let steady = |after| Moment {
            steady: start.steady + after,
            ..start
        };
        let wall = |after| Moment {
            wall: start.wall + after,
            ..start
        };
        let offers = |ticket: &str| HashMap::from([(ticket.to_owned(), decision())]);
        for later in [&steady as &dyn Fn(Duration) -> Moment, &wall] {
            let mut tickets = Tickets::default();
            tickets.add(offers("one"), start);
            assert!(tickets.with("two", start).is_none());
            assert!(tickets.with("one", later(TICKET - EARLY)).is_some());
            assert!(tickets.with("one", later(TICKET)).is_none());

            tickets.add(offers("two"), later(EARLY));
            assert!(tickets.with("one", later(OVERLAP)).is_some());
            assert!(tickets.with("one", later(OVERLAP + EARLY)).is_none());
            assert!(tickets.with("two", later(OVERLAP + EARLY)).is_some());
        }
        // However many lists are asked for, few are kept.
        let mut tickets = Tickets::default();
        for n in 0..=MAX_LISTS {
            tickets.add(offers(&n.to_string()), start);
        }
        assert_eq!(tickets.0.len(), MAX_LISTS);
        assert!(tickets.with("0", start).is_none());
        assert!(tickets.with("1", start).is_some());
    }

    #[test]
    fn a_ticket_that_does_not_work_records_nothing() {
        let place = Place::new();
        place.ask();
        let (old, now) = (place.ticket(), Moment::now());
        let late = Moment {
            wall: now.wall + TICKET,
            ..now
        };
        assert_eq!(place.desk.answer_at(&old, 1, late), Err(STALE));
        for wrong in ["", "x", &"0".repeat(64)] {
            assert_eq!(place.click(wrong, 1), Err(STALE));
        }
        for wrong in [0, 3, usize::MAX] {
            assert_eq!(place.click(&old, wrong), Err(MALFORMED));
        }
        assert_eq!(place.recorded().len(), 0);
        // During a refresh the last button still works.
        assert_ne!(place.ticket(), old);
        assert!(place.click(&old, 1).is_ok());
        assert_eq!(place.recorded(), ["1"]);
    }

    #[test]
    fn a_card_that_changed_after_the_list_is_refused() {
        type Change = fn(&Path, &BacklogItem);
        fn edit(root: &Path, card: &BacklogItem, title: &str) {
            backlog::retitle(root, &card.item, title, "sandbox", None).unwrap();
        }
        let changes: [(&str, Change, Refusal); 6] = [
            (
                "a sensitive word",
                |root, card| edit(root, card, "Then delete the other one."),
                CHANGED,
            ),
            (
                "another reason",
                |root, card| edit(root, card, "x"),
                CHANGED,
            ),
            (
                "a note",
                |root, card| {
                    backlog::append_annotation_if_absent(root, &card.item, "sandbox", "x", None)
                        .unwrap();
                },
                CHANGED,
            ),
            (
                "closed",
                |root, card| {
                    backlog::done(root, &card.item, "", None).unwrap();
                },
                CLOSED,
            ),
            (
                "reopened",
                |root, card| {
                    backlog::done(root, &card.item, "", None).unwrap();
                    backlog::reopen(root, &card.item, "sandbox", None).unwrap();
                },
                CLOSED,
            ),
            (
                "answered",
                |root, card| {
                    backlog::append_annotation_if_absent(root, &card.item, "human", "1", None)
                        .unwrap();
                },
                ANSWERED,
            ),
        ];
        for (what, change, refusal) in changes {
            let place = Place::new();
            let card = place.ask();
            let ticket = place.ticket();
            change(&place.root, &card);
            let changed = place.log();
            assert_eq!(place.click(&ticket, 1), Err(refusal), "{what}");
            // The ticket is used up.
            assert_eq!(place.click(&ticket, 1), Err(STALE), "{what}");
            assert_eq!(place.log(), changed, "{what}");
            assert_eq!(place.hub_mail().len(), 0, "{what}");
        }
    }

    #[test]
    fn an_answer_from_elsewhere_refuses_the_old_ticket_and_lists_the_recorded_choice() {
        let place = Place::new();
        let card = place.ask();
        let ticket = place.ticket();
        // Another page recorded this choice after our list was shown.
        backlog::answer(&place.root, &card, 2, None).unwrap();
        let after = place.log();
        assert_eq!(place.click(&ticket, 1), Err(ANSWERED));
        assert_eq!(place.click(&ticket, 1), Err(STALE));
        assert_eq!(place.log(), after);
        assert!(place.hub_mail().is_empty());
        let shown = &place.cards()[0];
        assert_eq!(shown["answered"], true);
        assert_eq!(shown["answer"], "the tests");
        assert_eq!(shown["state"], state_words("waiting", false));
        assert!(shown["ticket"].is_null());
    }

    #[test]
    fn a_failed_hub_notice_is_said_and_the_next_start_repairs_it() {
        let place = Place::new();
        place.ask();
        // A file where the hub's records would go.
        let blocked = place.hub.join(".multiverse");
        fs::write(&blocked, "").unwrap();
        let ticket = place.ticket();
        let reply = place.click(&ticket, 1);
        assert_eq!(reply, Ok(recorded("the parser", false, false)));
        let again = place.click(&ticket, 1);
        assert_eq!(again, Ok(recorded("the parser", true, false)));
        assert_eq!(repair_notices(&place.desk.config).len(), 1);
        fs::remove_file(&blocked).unwrap();
        for _ in 0..2 {
            assert_eq!(repair_notices(&place.desk.config).len(), 0);
            assert_eq!(place.hub_mail().len(), 1);
        }
        assert_eq!(place.recorded(), ["1"]);

        let place = Place::with_hub(false);
        place.ask();
        let reply = place.click(&place.ticket(), 1);
        assert_eq!(reply, Ok(recorded("the parser", false, false)));
    }

    #[test]
    fn only_a_card_that_is_ordinary_as_shown_gets_a_ticket() {
        let homes = ["/home/me".to_owned()];
        let why = |change: fn(&mut BacklogItem)| {
            let mut row = decision();
            change(&mut row.card);
            let (list, offers) = report(vec![row], &[], HubState::Up, &homes, Ok(()));
            let list: serde_json::Value = serde_json::from_str(&list).unwrap();
            let card = &list["cards"][0];
            assert_eq!(card["ticket"].is_string(), card["refused"].is_null());
            assert_eq!(offers.len(), usize::from(card["ticket"].is_string()));
            card["refused"].as_str().unwrap_or_default().to_owned()
        };
        assert_eq!(why(|_| ()), "");
        assert_eq!(
            why(|card| card.ordinary = false),
            "This question is not marked as ordinary, so it cannot be answered here. \
             Answer it in the hub pane."
        );
        type Change = fn(&mut BacklogItem);
        let changes: [(Change, &str); 13] = [
            (
                |card| {
                    answer_on_page(card, 1);
                    card.annotations.push(backlog::Annotation {
                        note: backlog::REOPENED_NOTE.into(),
                        by: "sandbox".into(),
                        when: card.updated_at.clone(),
                        choice: None,
                    });
                },
                "after an earlier answer",
            ),
            (
                |card| card.title = "Delete it?".into(),
                "\u{201c}delete\u{201d}",
            ),
            (
                |card| card.why = "a RELEASE".into(),
                "\u{201c}release\u{201d}",
            ),
            (
                |card| card.options[1] = "use the password".into(),
                "\u{201c}password\u{201d}",
            ),
            // The page would show the first one whole, the second one is
            // Cyrillic in one letter.
            (
                |card| card.title = "Del\u{200b}ete it?".into(),
                "letters or hidden characters",
            ),
            (
                |card| card.options[0] = "d\u{435}lete it".into(),
                "letters or hidden characters",
            ),
            (|card| card.options[0] = "a\tb".into(), "exactly as it is"),
            (
                |card| card.options[0] = "/home/me/a".into(),
                "exactly as it is",
            ),
            (
                |card| card.options[0] = "x".repeat(MAX_FIELD + 1),
                "too long",
            ),
            (|card| card.title = "x".repeat(MAX_FIELD + 1), "too long"),
            (|card| card.why = "x".repeat(MAX_WHY + 1), "too long"),
            (|card| card.options.truncate(1), "2 to 20 options"),
            (
                |card| card.options = (0..=MAX_OPTIONS).map(|n| n.to_string()).collect(),
                "2 to 20 options",
            ),
        ];
        for (change, part) in changes {
            let why = why(change);
            assert!(why.contains(part), "{part}: {why}");
            assert!(why.ends_with("Answer it in the hub pane."), "{why}");
        }
        // A path in the question may be shortened, since nobody chooses it.
        assert_eq!(why(|card| card.title = "Use /home/me/a?".into()), "");
        assert_eq!(why(|card| card.options[0] = "x".repeat(MAX_FIELD)), "");
        assert_eq!(
            why(|card| card.options = (1..=MAX_OPTIONS).map(|n| n.to_string()).collect()),
            ""
        );
    }

    #[test]
    fn an_unmarked_card_and_one_answered_before_get_no_ticket() {
        let place = Place::new();
        let unmarked = place.ask_as(&["the parser", "the tests"], false);
        assert!(place.cards()[0]["ticket"].is_null());
        backlog::done(&place.root, &unmarked.item, "", None).unwrap();

        let card = place.ask();
        place.click(&place.ticket(), 1).unwrap();
        backlog::done(&place.root, &card.item, "", None).unwrap();
        backlog::reopen(&place.root, &card.item, "sandbox", None).unwrap();
        backlog::mark_asked(&place.root, &card.item, &card.options, 2, None).unwrap();
        let shown = &place.cards()[0];
        assert_eq!(shown["state"], state_words("open", false));
        assert!(shown["ticket"].is_null());
        let why = shown["refused"].as_str().unwrap();
        assert!(why.contains("after an earlier answer"), "{why}");
    }

    #[test]
    fn a_list_that_only_shows_holds_no_tickets_and_says_why() {
        for why in [BY_AGENT, READ_ONLY, TOO_OLD] {
            let (list, offers) = report(vec![decision()], &[], HubState::Up, &[], Err(why));
            let list: serde_json::Value = serde_json::from_str(&list).unwrap();
            assert_eq!(offers.len(), 0);
            assert_eq!(list["cards"][0]["ticket"], serde_json::Value::Null);
            assert_eq!(list["answers"], why.text);
            assert!(why.text.contains("only shows the cards"));
            assert!(why.text.contains("hub pane"));
        }
        assert!(ANSWERS.contains("8 hours") && ANSWERS.contains("never approves"));
    }

    // Who may answer.
    #[test]
    fn an_answer_needs_the_session_the_type_and_exactly_two_fields() {
        let running = Running::new(LONG);
        let token = running.session();
        assert_eq!(body(&running.click(&token, "t", 2)), "t 2");
        for wrong in ["", &running.code, &token[1..]] {
            let reply = running.click(wrong, "t", 2);
            assert_eq!(status(&reply), "403");
            assert_eq!(body(&reply), format!("{}\n", NO_SESSION.text));
        }
        let session = format!("X-Multiverse-Session: {token}\r\n");
        let send = |headers: &str, body: &str| {
            running.send("POST /answer", &format!("{session}{headers}"), body)
        };
        let click = click_body("t", 2);
        for kind in [
            "",
            "Content-Type: text/plain\r\n",
            "Content-Type: application/x-www-form-urlencoded\r\n",
            "Content-Type: application/json; charset=utf-8\r\n",
        ] {
            assert_eq!(status(&send(kind, &click)), "415", "{kind:?}");
        }
        for wrong in [
            "",
            "2",
            "[]",
            "{}",
            r#"{"ticket":"t"}"#,
            r#"{"option":2}"#,
            r#"{"ticket":"t","option":"2"}"#,
            r#"{"ticket":"t","option":-1}"#,
            r#"{"ticket":"t","option":1.5}"#,
            r#"{"ticket":2,"option":2}"#,
            r#"{"ticket":"t","option":2,"answer":"free text"}"#,
        ] {
            assert_eq!(status(&send(JSON_TYPE, wrong)), "400", "{wrong}");
        }
        let long = click_body(&"t".repeat(MAX_BODY), 2);
        assert_eq!(status(&send(JSON_TYPE, &long)), "413");
        // A real one fits.
        let real = click_body(&"f".repeat(64), MAX_OPTIONS);
        assert_eq!(status(&send(JSON_TYPE, &real)), "200");
    }

    #[test]
    fn a_session_answers_for_eight_hours_and_then_only_shows() {
        assert_eq!(ANSWERING, Duration::from_secs(8 * 60 * 60));
        let place = Place::new();
        place.ask();
        let (root, counter) = (place.root.clone(), Arc::default());
        let running = Running::with_desk(LONG, None, counter, place.desk);
        let token = running.session();
        let list = |running: &Running| -> serde_json::Value {
            serde_json::from_str(body(&running.cards(&token))).unwrap()
        };
        let young = list(&running);
        assert_eq!(young["answers"], ANSWERS);
        let ticket = young["cards"][0]["ticket"].as_str().unwrap();

        let began = running.server.gate().session.as_ref().unwrap().began;
        let at = |after| Moment {
            wall: began.wall + after,
            ..began
        };
        assert_eq!(running.server.answers(at(ANSWERING - EARLY)), Ok(()));
        assert_eq!(running.server.answers(at(ANSWERING)), Err(TOO_OLD));

        // The minute covers a wall clock that is set back during the test.
        running.server.gate().session.as_mut().unwrap().began.wall -=
            ANSWERING + Duration::from_secs(60);
        let reply = running.click(&token, ticket, 1);
        assert_eq!(status(&reply), "403");
        assert_eq!(body(&reply), format!("{}\n", TOO_OLD.text));
        let old = list(&running);
        assert_eq!(old["answers"], TOO_OLD.text);
        assert!(old["cards"][0]["ticket"].is_null());
        assert!(!backlog::read_items(&root, false)
            .iter()
            .any(|item| backlog::answered(item).is_some()));
    }

    #[test]
    fn a_server_that_only_shows_takes_no_answer() {
        for why in [BY_AGENT, READ_ONLY] {
            let running = Running::with_desk(LONG, Some(why), Arc::default(), String::new);
            let token = running.session();
            let reply = running.click(&token, "t", 1);
            assert_eq!(status(&reply), "403");
            assert_eq!(body(&reply), format!("{}\n", why.text));
        }
        let agent = || Some("this pane runs an agent".to_owned());
        let only = |read_only, agent| starts_showing_only(read_only, agent).map(|(why, _)| why);
        assert_eq!(only(false, None), None);
        assert_eq!(only(false, agent()), Some(BY_AGENT));
        assert_eq!(only(true, None), Some(READ_ONLY));
        assert_eq!(only(true, agent()), Some(READ_ONLY));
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

    /// A handover with an opener that only notes what it gets.
    struct Handed {
        server: Arc<Server>,
        link: String,
        opening: Option<Opening>,
        opened: Receiver<PathBuf>,
        said: RefCell<Vec<String>>,
        place: tempfile::TempDir,
    }

    impl Handed {
        fn new(how: Handover, opens: bool) -> Self {
            Self::with(how, opens, |place| vec![place.to_owned()])
        }

        fn with(how: Handover, opens: bool, places: impl Fn(&Path) -> Vec<PathBuf>) -> Self {
            let (server, link) = Server::bind(LONG, None, String::new).unwrap();
            let place = tempfile::tempdir().unwrap();
            let said = RefCell::new(Vec::<String>::new());
            let (tell, opened) = mpsc::channel();
            let open = move |file: &Path| {
                tell.send(file.to_owned()).unwrap();
                opens
            };
            let say = |text: &str| said.borrow_mut().push(text.to_owned());
            let opening = hand_over(&server, &link, how, &places(place.path()), open, say);
            Self {
                server,
                link,
                opening,
                opened,
                said,
                place,
            }
        }

        fn code(&self) -> &str {
            self.link.split_once('#').unwrap().1
        }

        /// The path that the opener got.
        fn file(&self) -> PathBuf {
            self.opened.recv_timeout(HANG_GUARD).unwrap()
        }

        fn look(&mut self, now: Instant) {
            let said = &self.said;
            let say = |text: &str| said.borrow_mut().push(text.to_owned());
            self.opening.as_mut().unwrap().look(&self.server, now, say);
        }

        fn late(&self) -> Instant {
            self.opening.as_ref().unwrap().late
        }

        fn left_behind(&self) -> usize {
            fs::read_dir(self.place.path()).unwrap().count()
        }

        fn use_code(&self) {
            let used = self.server.gate().exchange(self.code(), Instant::now());
            assert!(used.unwrap().is_some());
        }
    }

    const EARLY: Duration = Duration::from_millis(1);

    #[test]
    fn the_openers_arguments_never_hold_the_link() {
        let handed = Handed::new(Handover::Open, true);
        let file = handed.file();
        let programs = tempfile::tempdir().unwrap();
        // Only inspected, never started. The Windows lookup must find this file.
        fs::write(programs.path().join("rundll32.exe"), b"stand-in").unwrap();
        let path = std::env::join_paths([programs.path()]).unwrap();
        let command = opener_on_path(&file, Some(&path)).unwrap();
        let words: Vec<String> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|word| word.to_str().unwrap().to_owned())
            .collect();
        #[cfg(unix)]
        assert_eq!(words[1..], [file.to_str().unwrap()]);
        #[cfg(windows)]
        {
            assert_eq!(Path::new(&words[0]), programs.path().join("rundll32.exe"));
            assert_eq!(
                words[1..],
                ["url.dll,FileProtocolHandler", file.to_str().unwrap()]
            );
            let missing = std::env::join_paths([programs.path().join("missing")]).unwrap();
            assert!(opener_on_path(&file, Some(&missing)).is_err());
            assert!(opener_on_path(&file, None).is_err());
            assert!(opener_on_path(&file, Some(std::ffi::OsStr::new("."))).is_err());
            // A relative folder with a program must not beat the absolute one.
            let relative = tempfile::tempdir_in(".").unwrap();
            let relative_path = PathBuf::from(".").join(relative.path().file_name().unwrap());
            fs::write(relative_path.join("rundll32.exe"), b"wrong stand-in").unwrap();
            let path = std::env::join_paths([relative_path.as_path(), programs.path()]).unwrap();
            let chosen = opener_on_path(&file, Some(&path)).unwrap();
            assert_eq!(chosen.get_program(), command.get_program());
        }
        assert!(file.is_absolute());
        let port = handed.server.port;
        for word in words {
            assert!(!word.contains(handed.code()), "{word}");
            assert!(!word.contains(&format!("{port}/#")), "{word}");
            assert!(!word.contains("127.0.0.1"), "{word}");
        }
        assert_eq!(command.get_envs().count(), 0);
    }

    #[test]
    fn the_file_is_private_and_only_goes_to_the_link() {
        let handed = Handed::new(Handover::Open, true);
        let file = handed.file();
        let directory = file.parent().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(directory), 0o700);
        }
        for path in [file.as_path(), directory] {
            assert!(mv_core::test_support::is_private(path));
        }
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
        let page = fs::read_to_string(&file).unwrap();
        assert_eq!(page, redirect_page(&handed.link));
        let link = &handed.link;
        assert!(page.contains(&format!("http-equiv=\"refresh\" content=\"0; url={link}\"")));
        assert!(page.contains(&format!("<a href=\"{link}\">")));
        assert!(!page.contains("<script"), "{page}");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn a_private_file_is_new_and_no_link_is_followed() {
        let place = tempfile::tempdir().unwrap();
        let (target, link) = (place.path().join("target"), place.path().join("link"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_private(&link, "text").is_err());
        assert!(!target.exists());
        fs::write(&target, "before").unwrap();
        for taken in [&target, &link] {
            assert!(write_private(taken, "text").is_err());
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), "before");
    }

    #[test]
    fn the_file_goes_to_a_place_of_this_account() {
        let places = |runtime: Option<&str>| private_places(runtime.map(OsString::from));
        let temporary = std::env::temp_dir();
        assert_eq!(places(None), [temporary.as_path()]);
        for unusable in ["", "relative"] {
            assert_eq!(places(Some(unusable)), [temporary.as_path()]);
        }
        let runtime = if cfg!(windows) {
            Path::new(r"C:\Users\person\AppData\Local\Temp")
        } else {
            Path::new("/run/user/1000")
        };
        assert_eq!(places(runtime.to_str()), [runtime, temporary.as_path()]);

        // The opener could take a relative path for an option.
        let place = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let relative = {
            let depth = std::env::current_dir().unwrap().components().count();
            Path::new(&"../".repeat(depth)).join(
                place
                    .path()
                    .canonicalize()
                    .unwrap()
                    .strip_prefix("/")
                    .unwrap(),
            )
        };
        // Stay on the current drive: a Windows temporary folder can be on
        // another volume, which cannot be expressed by a relative path.
        #[cfg(windows)]
        let relative = PathBuf::from(".");
        let file = RedirectFile::create(&relative, "link").unwrap();
        assert!(file.path().is_absolute() && file.path().is_file());
        let file = RedirectFile::create(place.path(), "link").unwrap();
        assert_eq!(
            file.directory.parent(),
            Some(mv_core::path::canonical(place.path()).unwrap().as_path())
        );

        // A place that cannot be used is passed over.
        let handed = Handed::with(Handover::Open, true, |place| {
            vec![place.join("missing"), place.to_owned()]
        });
        assert!(handed.file().is_file());
        assert_eq!(handed.left_behind(), 1);
    }

    #[test]
    fn the_file_is_removed_once_the_code_is_used_or_dead_and_at_every_exit() {
        let mut handed = Handed::new(Handover::Open, true);
        let now = Instant::now();
        handed.look(now);
        handed.look(handed.late());
        assert_eq!(handed.left_behind(), 1);
        handed.use_code();
        handed.look(now);
        assert_eq!(handed.left_behind(), 0);

        let mut handed = Handed::new(Handover::Open, true);
        let dies = handed.server.gate().code.as_ref().unwrap().dies;
        handed.look(dies - EARLY);
        assert_eq!(handed.left_behind(), 1);
        handed.look(dies);
        assert_eq!(handed.left_behind(), 0);

        // The end of `run`, and an error or a panic on the way there.
        let mut handed = Handed::new(Handover::Open, true);
        assert_eq!(handed.left_behind(), 1);
        drop(handed.opening.take());
        assert_eq!(handed.left_behind(), 0);
        let mut handed = Handed::new(Handover::Open, true);
        let opening = handed.opening.take();
        let failing = thread::spawn(move || {
            let _opening = opening;
            panic!("a test's own panic");
        });
        assert!(failing.join().is_err());
        assert_eq!(handed.left_behind(), 0);
    }

    #[test]
    fn a_link_the_browser_did_not_use_is_printed_once_while_it_works() {
        assert_eq!(LIMITS.late, Duration::from_secs(10));
        let mut handed = Handed::new(Handover::Open, true);
        let late = handed.late();
        handed.look(late - EARLY);
        assert_eq!(handed.said.borrow().len(), 0);
        for later in 0..3 {
            handed.look(late + EARLY * later);
        }
        assert_eq!(handed.said.borrow().len(), 1);
        assert!(handed.said.borrow()[0].contains(&handed.link));

        // Not once the code is used, or dead.
        let mut handed = Handed::new(Handover::Open, true);
        handed.use_code();
        handed.look(handed.late());
        assert_eq!(handed.said.borrow().len(), 0);
        let mut handed = Handed::new(Handover::Open, true);
        let dies = handed.server.gate().code.as_ref().unwrap().dies;
        handed.look(dies.max(handed.late()));
        assert_eq!(handed.said.borrow().len(), 0);
    }

    #[test]
    fn the_link_is_printed_at_once_when_no_browser_opens() {
        // The opener ends on its own thread.
        let mut handed = Handed::new(Handover::Open, false);
        let now = Instant::now();
        let guard = now + HANG_GUARD;
        while handed.said.borrow().is_empty() {
            assert!(Instant::now() < guard, "never printed");
            handed.look(now);
            thread::sleep(EARLY);
        }
        handed.look(now);
        handed.look(handed.late());
        assert_eq!(handed.said.borrow().len(), 1);
        assert!(handed.said.borrow()[0].contains(&handed.link));

        // An opener that fails only when the browser is closed again.
        let mut handed = Handed::new(Handover::Open, false);
        handed.file();
        handed.use_code();
        handed.look(now);
        assert_eq!(handed.said.borrow().len(), 0);

        // No place for the file: nothing is opened.
        let handed = Handed::with(Handover::Open, true, |place| vec![place.join("missing")]);
        assert!(handed.opening.is_none());
        assert!(handed.opened.recv().is_err());
        assert!(handed.said.borrow()[0].contains(&handed.link));
    }

    #[test]
    fn a_printed_link_opens_nothing_and_leaves_no_file() {
        for how in [Handover::Print, Handover::PrintForRemote] {
            let handed = Handed::new(how, true);
            assert!(handed.opening.is_none());
            assert!(handed.opened.recv().is_err());
            assert_eq!(handed.left_behind(), 0);
            let said = handed.said.borrow();
            assert_eq!(said.len(), 1);
            assert!(said[0].contains(&handed.link), "{said:?}");
            assert!(said[0].contains("2 minutes"), "{said:?}");
            let port = handed.server.port;
            let forward = format!("ssh -L {port}:127.0.0.1:{port} USER@HOST");
            assert_eq!(said[0].contains(&forward), how == Handover::PrintForRemote);
        }
    }
}
