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
//! read that file and the cards on disk anyway. And another account on this
//! computer cannot read the cards, but it can take up the connections and so
//! make the page unavailable.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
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
const MAX_OPTIONS: usize = 20;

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
}

/// Who may see the cards: whoever brings the code once, then that session.
struct Gate {
    code: Option<Code>,
    session: Option<Secret>,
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
}

/// Everything there is to ask for.
const ROUTES: &[(&str, &str, Route)] = &[
    ("GET", "/", Route::Page),
    ("POST", "/session", Route::Session),
    ("POST", "/cards", Route::Cards),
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

struct Server {
    listener: TcpListener,
    port: u16,
    limits: Limits,
    gate: Mutex<Gate>,
    connections: AtomicUsize,
    /// Collects the cards, as JSON.
    cards: Box<dyn Fn() -> String + Send + Sync>,
    /// Held while they are collected, so that only one list is made at a time.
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
            collecting: Mutex::new(()),
        };
        Ok((Arc::new(server), link))
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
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
        let body = read_body(input, &request)?;
        if !body.is_empty() && route != Some(Route::Session) {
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
            Some(Route::Cards) => {
                let token = request.header(SESSION_HEADER)?;
                if !self.gate().admits(token, Instant::now()) {
                    return Err(NO_SESSION);
                }
                let _one = self
                    .collecting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Ok(Some(Reply::ok("application/json", (self.cards)())))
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
    serde_json::json!({
        "answered": row.answer().is_some(),
        "asked_at": asked_at,
        "id": id,
        "options": options,
        "project": project,
        "question": question,
        "recommended": card.recommendation,
        "shortened": cut,
        "state": state_words(row.state()),
        "why": why,
    })
}

/// `rows` come in the terminal list's order, unanswered first, so those are
/// the ones that stay when there are too many.
fn report_json(
    rows: &[DecisionRow],
    unreadable: &[String],
    hub: HubState,
    homes: &[String],
) -> String {
    let cards: Vec<serde_json::Value> = rows
        .iter()
        .take(MAX_CARDS)
        .map(|row| card_json(row, homes))
        .collect();
    serde_json::json!({
        "cards": cards,
        "hub": hub_words(hub),
        "left_out": rows.len() - cards.len(),
        "unreadable": unreadable,
    })
    .to_string()
}

/// What the page shows.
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
    report_json(&rows, &unreadable, hub_state(config, herdr), homes)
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

/// Write a file that only this account can read. It must be new: with
/// `create_new` the system neither opens an existing file nor follows a link.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())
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
        let place = fs::canonicalize(place)?;
        let directory = place.join(format!("multiverse-web-{}", &random_hex()?[..16]));
        DirBuilder::new().mode(0o700).create(&directory)?;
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
fn opener(file: &Path) -> Command {
    let mut command = Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    // A process group of its own, or Ctrl-C here would end a browser that
    // the opener started.
    command
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    command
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
    let say = |text: &str| println!("{text}");
    let places = private_places(std::env::var_os("XDG_RUNTIME_DIR"));
    let open = |file: &Path| opener(file).status().is_ok_and(|status| status.success());
    let mut opening = hand_over(&server, &link, how, &places, open, say);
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
    use crate::commands::pickers::tests::decision;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;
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
            let (server, link) = Server::bind(limits, move || {
                counter.fetch_add(1, Ordering::SeqCst);
                cards()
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
        const DATA: [&str; 3] = ["POST /cards", "POST /session", "GET /nothing"];
        for line in ["GET /", DATA[0], DATA[1], DATA[2]] {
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
        for from in ["Sec-Fetch-Site: none\r\n", "Sec-Fetch-Site: cross-site\r\n"] {
            refused("POST /cards", &format!("{host}{origin}{from}"));
        }
        refused("POST /cards", &format!("{host}Origin: null\r\n{SITE}"));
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
    fn there_are_three_routes_and_no_other() {
        // `reply` serves nothing that is not in this table.
        assert_eq!(
            ROUTES,
            [
                ("GET", "/", Route::Page),
                ("POST", "/session", Route::Session),
                ("POST", "/cards", Route::Cards),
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
            "POST /",
            "POST /answer",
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
        assert_eq!(PAGE.matches("await ask(").count(), 2);
        for route in ["ask(\"/session\"", "ask(\"/cards\""] {
            assert!(PAGE.contains(route), "{route}");
        }
    }

    #[test]
    fn the_page_keeps_every_card_text_apart_and_says_what_is_missing() {
        for part in [
            "add(add(root, \"p\", \"Project: \"), \"bdi\")",
            "add(add(root, \"h3\"), \"bdi\")",
            "add(whyLine, \"bdi\")",
            "add(line, \"bdi\")",
            "add(more, \"bdi\")",
            "add(fact(\"Card\"), \"bdi\")",
            "showIf(item.more, card.shortened)",
            "showIf(byId(\"left-out\"), report.left_out > 0)",
        ] {
            assert_eq!(PAGE.matches(part).count(), 1, "{part}");
        }
        assert_eq!(PAGE.matches("multiverse backlog show ").count(), 2);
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
        serde_json::from_str(&report_json(rows, &[], HubState::Up, &homes)).unwrap()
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
            let (server, link) = Server::bind(LONG, String::new).unwrap();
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
        let command = opener(&file);
        let words: Vec<String> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|word| word.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(words[1..], [file.to_str().unwrap()]);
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
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&file), 0o600);
        let directory = file.parent().unwrap();
        assert_eq!(mode(directory), 0o700);
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
        let page = fs::read_to_string(&file).unwrap();
        assert_eq!(page, redirect_page(&handed.link));
        let link = &handed.link;
        assert!(page.contains(&format!("http-equiv=\"refresh\" content=\"0; url={link}\"")));
        assert!(page.contains(&format!("<a href=\"{link}\">")));
        assert!(!page.contains("<script"), "{page}");
    }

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
        let runtime = Path::new("/run/user/1000");
        assert_eq!(places(runtime.to_str()), [runtime, temporary.as_path()]);

        // The opener could take a relative path for an option.
        let place = tempfile::tempdir().unwrap();
        let depth = std::env::current_dir().unwrap().components().count();
        let relative = Path::new(&"../".repeat(depth)).join(
            place
                .path()
                .canonicalize()
                .unwrap()
                .strip_prefix("/")
                .unwrap(),
        );
        let file = RedirectFile::create(&relative, "link").unwrap();
        assert!(file.path().is_absolute() && file.path().is_file());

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
