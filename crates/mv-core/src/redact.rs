//! Conservative redaction for credential-shaped text.
//!
//! Ports `multiverse/redact.py` at the match level. The Python patterns
//! use negative lookaround and a conditional backreference; those
//! features force `fancy-regex`'s backtracking VM, whose `replace_all`
//! unwraps on `RuntimeError::BacktrackLimitExceeded` (card
//! `20261123-b-7f6462`). Every pattern here is rewritten without
//! lookaround or backreferences so the `regex` crate's linear engine
//! can run it. Boundary characters are never consumed: each pattern
//! matches the bare token, and a char-aware check of the character
//! before `m.start()` and after `m.end()` stands in for the lookbehind
//! / lookahead. A failed check skips the match and the search resumes
//! one character later, so an adjacent token still has its leading
//! boundary.

use std::sync::OnceLock;

use regex::{Captures, Regex};

const REDACTED_MARKER: &str = "…[redacted]";

fn pem_begin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").expect("static regex compiles")
    })
}

fn pem_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").expect("static regex compiles")
    })
}

/// A run of base64 too long to be an ordinary word.
fn key_material_run_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9+/=]{24}").expect("static regex compiles"))
}

fn prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(sk-ant-|sk-|gh[pousr]_|github_pat_|glpat-|xox[bpas]-|xapp-|AIza)([A-Za-z0-9._~+/=-]{4,})",
        )
        .expect("static regex compiles")
    })
}

/// Prefixes ordinary names also start with (`npm_config_registry`,
/// `xai-org/…`), so these need a long unbroken alphanumeric run.
fn long_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(npm_|xai-)[A-Za-z0-9]{16}[A-Za-z0-9._~+/=-]*").expect("static regex compiles")
    })
}

/// The password in a URL's `user:password@host`.
fn userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"([A-Za-z][A-Za-z0-9+.-]*://[^\s/?#:@"<>]*):[^\s/?#"<>]+@"#)
            .expect("static regex compiles")
    })
}

/// `Basic` is an ordinary word, so it only counts after `Authorization`.
fn basic_auth_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(authorization(?:\\?["'])?\s*[:=]\s*(?:\\?["'])?basic[ \t]+)[A-Za-z0-9._~+/=-]+"#,
        )
        .expect("static regex compiles")
    })
}

/// A JWT: header, payload and signature. The header starts with an encoded
/// `{"` and is long enough to name an algorithm. The payload usually starts
/// the same way, but an empty (`{}`) or whitespace-led one does not, and reads
/// like any other word; it counts only before a signature of at least 43
/// characters, the length of the shortest standard one (HS256). That keeps
/// dotted names such as `eyJenkins.example.com` out. Any further segments are
/// masked with it.
fn jwt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"eyJ[A-Za-z0-9_-]{15,}\.",
            r"(?:eyJ[A-Za-z0-9_-]{7,}\.[A-Za-z0-9_-]+|[A-Za-z0-9_-]{3,}\.[A-Za-z0-9_-]{43,})",
            r"(?:\.[A-Za-z0-9_-]+)*",
        ))
        .expect("static regex compiles")
    })
}

fn aws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"AKIA[0-9A-Z]{16}|ASIA[0-9A-Z]{14,16}").expect("static regex compiles")
    })
}

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)Bearer[ \t]+([A-Za-z0-9._~+/=-]{4,})").expect("static regex compiles")
    })
}

fn credential_stem_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|_)(?:password|passwd|secret|token|api_?key|key)(?:_|$)")
            .expect("static regex compiles")
    })
}

/// Database/indexing terms that end or begin with `key` but are not
/// credential-shaped: the generic `key` stem added to [`credential_stem_re`]
/// and [`camel_credential_suffix_re`] would otherwise also catch
/// `foreign_key`, `primary_key`, `sort_key`, `cache_key`, `partition_key`,
/// and `key_count`. Checked before either stem regex in [`is_credential_key`].
fn non_credential_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:foreign|primary|sort|cache|partition)_key$|^key_count$")
            .expect("static regex compiles")
    })
}

fn camel_credential_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|_)(?:password|passwd|secret|token|api_?key|secret_key|secret_access_key|key)$",
        )
        .expect("static regex compiles")
    })
}

/// The key and separator of an assignment.
///
/// Written without lookbehind so the `regex` crate's linear engine can run
/// it. Groups 1/3/5 are the double-quoted, single-quoted, or bare key.
/// Groups 2/4 are the backslashes escaping a quoted key's closing quote, as
/// in JSON held inside a JSON string. Group 6 is the separator. The leading
/// boundary, and the backslashes before the opening quote, are checked in
/// [`redact_assignments`], not consumed by the pattern. The value is measured
/// separately ([`quoted_value`], [`bare_value_len`]) and only after a
/// credential-shaped key, so an ordinary key never hides one in its value.
fn assignment_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:"([A-Za-z][A-Za-z0-9_-]{0,63})(\\*)"|'([A-Za-z][A-Za-z0-9_-]{0,63})(\\*)'|([A-Za-z][A-Za-z0-9_-]{0,63}))(\s*[:=]\s*)"#,
        )
        .expect("static regex compiles")
    })
}

/// A command-line option and its value separator: blanks (possibly with shell
/// continuations), or a quoted argv element's closing quote and comma.
fn option_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"-([A-Za-z][A-Za-z0-9_-]{0,63})(?:[ \t]+(?:\\\r?\n[ \t]*)*|(\\*")\s*,\s*)"#)
            .expect("static regex compiles")
    })
}

/// A value an earlier pass already masked down to its known prefix.
fn masked_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let token = format!(
            "(?:Bearer |sk-ant-|sk-|gh[pousr]_|github_pat_|glpat-|xox[bpas]-|xapp-|AIza|npm_|xai-|AKIA|ASIA|eyJ){}",
            regex::escape(REDACTED_MARKER)
        );
        Regex::new(&format!(r#"^(?:{token}|\\*["']{token}\\*["'])"#))
            .expect("static regex compiles")
    })
}

/// Shell operators that end an option's command, or continue it on the next
/// line. None is a value.
const SHELL_OPERATORS: &[&str] = &["|", "||", "&&", "\\"];

/// The length of the unquoted value at the start of `text`.
fn bare_value_len(text: &str) -> usize {
    text.find(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .unwrap_or(text.len())
}

/// Whether `rest`, the text after a quote, shows that the quote closed a
/// string (`"password=" + x`, `grep 'token="' file`) instead of opening one.
fn follows_closing_quote(rest: &str) -> bool {
    rest.starts_with(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '}' | '>' | '"' | '\'')
    })
}

/// Whether a string quoted with `quote`, backslashes included, is still open
/// where `before` ends: the nearest such quote on the line stands where one
/// opens, after a blank or opening punctuation and right before text.
fn inside_string(before: &str, quote: &str) -> bool {
    for (at, found) in before.rmatch_indices(['"', '\'', '\r', '\n']) {
        if matches!(found, "\r" | "\n") {
            return false;
        }
        let head = before[..at].trim_end_matches('\\');
        if before[head.len()..=at] == *quote {
            let opens = head.chars().next_back().is_none_or(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '(' | '[' | '{' | '<' | '=' | ':' | ',' | ';' | '"' | '\''
                    )
            });
            return opens && !follows_closing_quote(&before[at + 1..]);
        }
    }
    false
}

/// The length of the quoted value at the start of `text`, quotes included,
/// and its opening quote with any backslashes before it. `None` when the
/// value is bare, or starts with the closing quote of the text around it.
/// A blank or punctuation after the quote may also start the value, so the
/// quote only closes a string that `before`, the text ahead of it, opened.
/// The value may contain the other quote character. `escaped` says that the
/// key's quotes have backslashes too.
///
/// Where quotes are written with `n` backslashes, each further level of
/// escaping turns a run of `r` into `2r + 1` for a quote inside the value,
/// and puts `2(n + 1)` before the closing quote for every backslash the
/// value ends in. So the closing quote is the first whose run leaves `n`
/// modulo `2(n + 1)`. A quote with fewer than `n` closes the string the
/// whole assignment sits in, which cut the value short.
///
/// If every later quote is escaped, the value was cut short or ends in a
/// literal backslash. It then runs through the last of them and whatever
/// is attached to it, or to the end of the line when what is attached shows
/// that quote to be inside the value.
///
/// If its quote never recurs, the value was cut short and runs to the end of
/// the line. It is then masked like a bare one, with no quote to return.
fn quoted_value<'a>(before: &str, text: &'a str, escaped: bool) -> Option<(usize, &'a str)> {
    let depth = text.len() - text.trim_start_matches('\\').len();
    let quote = char_after(text, depth).filter(|c| matches!(c, '"' | '\''))?;
    let (open, body) = text.split_at(depth + 1);
    let other = if quote == '"' { "'" } else { "\"" };
    let closes_text = || {
        follows_closing_quote(body)
            && (inside_string(before, open)
                || (body.starts_with(other) && inside_string(before, other)))
    };
    if depth > 0 && !escaped && closes_text() {
        return None;
    }
    let mut run = 0;
    let mut last = None;
    for (at, c) in body.char_indices() {
        match c {
            '\r' | '\n' => break,
            '\\' => {
                run += 1;
                continue;
            }
            _ if c == quote => {
                if run < depth {
                    return Some((open.len() + at - run, open));
                }
                let end = open.len() + at + 1;
                if run % (2 * (depth + 1)) == depth {
                    return Some((end, open));
                }
                last = Some(end);
            }
            _ => {}
        }
        run = 0;
    }
    let line = text.split(['\r', '\n']).next().unwrap_or(text).trim_end();
    match last {
        Some(end) if follows_closing_quote(&text[end..]) => {
            Some((end + bare_value_len(&text[end..]), open))
        }
        Some(_) => Some((line.len(), open)),
        None if closes_text() => None,
        None => Some((line.len(), "")),
    }
}

/// The length of the value at the start of `text`, which follows `before`, and
/// the quote to keep on both sides of its marker. An escaped quote is kept only
/// when the key's quotes are `escaped` too; otherwise it is masked with the
/// value, along with whatever is attached to it, as in any bare value.
fn value_span<'a>(before: &str, text: &'a str, escaped: bool) -> (usize, &'a str) {
    match quoted_value(before, text, escaped) {
        Some((len, open)) if escaped || !open.starts_with('\\') => (len, open),
        Some((len, _)) => {
            let tail = &text[len..];
            // A shallower quote can open a separate credential key rather
            // than close the string around this value. Leave it searchable.
            let next_key = assignment_key_re().captures(tail).is_some_and(|caps| {
                caps.get(0).is_some_and(|m| m.start() == 0)
                    && caps
                        .get(1)
                        .or_else(|| caps.get(3))
                        .is_some_and(|key| is_credential_key(key.as_str()))
            });
            if next_key {
                (text[..len].trim_end().len(), "")
            } else {
                (len + bare_value_len(tail), "")
            }
        }
        None => (bare_value_len(text), ""),
    }
}

/// Insert `_` at the camelCase word boundaries the previous
/// lookaround regex `(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])`
/// matched: between a lowercase letter/digit and the following
/// uppercase one (`apiKey` -> `api_Key`), or between two consecutive
/// uppercase letters where the second starts a new word (`myAPIKey` ->
/// `my_API_Key`). [`is_credential_key`] then runs the snake_case stem
/// regexes against the result.
fn insert_camel_boundaries(key: &str) -> String {
    let bytes = key.as_bytes();
    let mut out = String::with_capacity(key.len() + 8);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 {
            let prev = bytes[i - 1];
            let lower_or_digit_then_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && b.is_ascii_uppercase();
            let upper_run_then_word = prev.is_ascii_uppercase()
                && b.is_ascii_uppercase()
                && bytes.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if lower_or_digit_then_upper || upper_run_then_word {
                out.push('_');
            }
        }
        out.push(char::from(b));
    }
    out
}

/// Mirrors `_is_credential_key`: a delimited credential stem (`password`,
/// `secret`, `token`, `api_key`/`apikey`, a generic `key`, …) or a camelCase
/// key ending in one, as opposed to a key that merely contains those letters
/// (`passwordlessEnabled`, `tokenizerCount`) or a database/indexing term that
/// happens to end or begin with `key` (`foreign_key`, `key_count`).
fn is_credential_key(key: &str) -> bool {
    let delimited = key.replace('-', "_");
    if non_credential_key_re().is_match(&delimited) {
        return false;
    }
    if credential_stem_re().is_match(&delimited) {
        return true;
    }
    let normalized = insert_camel_boundaries(&delimited);
    if non_credential_key_re().is_match(&normalized) {
        return false;
    }
    camel_credential_suffix_re().is_match(&normalized)
}

/// The bare `key` at `start` without the letter a single-letter flag or an
/// escaped newline, return, or tab puts in front of it (`-Ppassword`, `\npassword`).
/// `--sort-key` is a long option, not `-s` glued to `ort-key`.
fn unprefixed_key<'a>(text: &str, start: usize, key: &'a str) -> Option<&'a str> {
    let before = &text[..start];
    if before.ends_with("--") {
        None
    } else if before.ends_with('-') {
        key.strip_prefix('D').or_else(|| {
            key.strip_prefix(|c: char| c.is_ascii_alphabetic())
                .filter(|key| key.starts_with(|c: char| c.is_ascii_lowercase()))
        })
    } else if before.ends_with('\\') {
        key.strip_prefix(['n', 'r', 't'])
    } else {
        None
    }
}

fn char_before(text: &str, index: usize) -> Option<char> {
    text.get(..index)?.chars().next_back()
}

fn char_after(text: &str, index: usize) -> Option<char> {
    text.get(index..)?.chars().next()
}

fn next_char_index(text: &str, index: usize) -> usize {
    match text.get(index..).and_then(|rest| rest.chars().next()) {
        Some(c) => index + c.len_utf8(),
        None => index + 1,
    }
}

fn is_ascii_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_bearer_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '=' | '-')
}

fn leading_ascii_alnum_ok(text: &str, start: usize, _end: usize) -> bool {
    !char_before(text, start).is_some_and(|c| c.is_ascii_alphanumeric())
}

fn aws_boundary_ok(text: &str, start: usize, end: usize) -> bool {
    leading_ascii_alnum_ok(text, start, end)
        && !char_after(text, end).is_some_and(|c| c.is_ascii_alphanumeric())
}

fn bearer_boundary_ok(text: &str, start: usize, end: usize) -> bool {
    leading_ascii_alnum_ok(text, start, end)
        && !char_after(text, end).is_some_and(is_bearer_token_char)
}

/// Dashes before a key belong to a command-line option (`--password=…`)
/// unless they join it to a longer name.
fn leading_ident_ok(text: &str, start: usize) -> bool {
    !text[..start]
        .trim_end_matches('-')
        .ends_with(is_ascii_ident)
}

/// Whether an escaped newline, return, or tab, whose letter is not part of a
/// name, comes before the key at `start` and any dashes in front of it.
fn follows_escape(text: &str, start: usize) -> bool {
    let before = text[..start].trim_end_matches('-');
    [r"\n", r"\r", r"\t"]
        .iter()
        .any(|escape| before.ends_with(escape))
}

/// Replace matches of `re` that pass `boundary_ok`. Matches that fail
/// the check are left in place; the search resumes one character later
/// so a later token can still see a leading boundary the previous
/// candidate did not consume.
fn replace_bounded(
    text: &str,
    re: &Regex,
    boundary_ok: impl Fn(&str, usize, usize) -> bool,
    replace: impl Fn(&Captures) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search_at = 0;
    while search_at < text.len() {
        let Some(caps) = re.captures_at(text, search_at) else {
            break;
        };
        let m = caps.get(0).expect("match always has group 0");
        let start = m.start();
        let end = m.end();
        if start == end {
            search_at = next_char_index(text, start);
            continue;
        }
        if !boundary_ok(text, start, end) {
            search_at = next_char_index(text, start);
            continue;
        }
        out.push_str(&text[last..start]);
        out.push_str(&replace(&caps));
        last = end;
        search_at = end;
    }
    out.push_str(&text[last..]);
    out
}

fn replace_prefix(caps: &Captures) -> String {
    format!("{}{REDACTED_MARKER}", &caps[1])
}

fn replace_aws(caps: &Captures) -> String {
    let id = caps.get(0).expect("match always has group 0").as_str();
    format!("{}{REDACTED_MARKER}", &id[..4])
}

fn replace_bearer(_: &Captures) -> String {
    format!("Bearer {REDACTED_MARKER}")
}

/// Whether `line`, somewhere after a `BEGIN … PRIVATE KEY` marker with no
/// `END`, still reads as key body: blank, a PEM header, a long base64 run,
/// or at most one word (a short last line, possibly behind a line number).
fn is_key_material(line: &str) -> bool {
    line.contains("Proc-Type:")
        || line.contains("DEK-Info:")
        || key_material_run_re().is_match(line)
        || line
            .split_whitespace()
            .filter(|word| word.contains(|c: char| c.is_ascii_alphabetic()))
            .count()
            <= 1
}

/// How much of `tail`, the text after an unterminated `BEGIN` marker, is
/// key body. Stops at the first line of ordinary text, so merely naming
/// the marker does not mask the rest of the report around it.
fn cut_key_len(tail: &str) -> usize {
    let mut len = 0;
    let mut at = 0;
    for line in tail.split_inclusive('\n') {
        let body = line.trim_end();
        if !is_key_material(body) {
            break;
        }
        if body.contains(|c: char| c.is_ascii_alphanumeric()) {
            len = at + body.len();
        }
        at += line.len();
    }
    len
}

/// Mask each PEM private key's body, including one cut off before its
/// `END` line.
fn redact_private_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    // Once no END follows, none follows any later BEGIN either.
    let mut end_ahead = true;
    while let Some(begin) = pem_begin_re().find(rest) {
        let (head, tail) = rest.split_at(begin.end());
        out.push_str(head);
        let end = if end_ahead {
            pem_end_re().find(tail)
        } else {
            None
        };
        if let Some(end) = end {
            out.push_str(&format!("\n{REDACTED_MARKER}\n{}", end.as_str()));
            rest = &tail[end.end()..];
        } else {
            end_ahead = false;
            let len = cut_key_len(tail);
            if len > 0 {
                out.push_str(&format!("\n{REDACTED_MARKER}"));
            }
            rest = &tail[len..];
        }
    }
    out.push_str(rest);
    out
}

/// Whether the key at `start` is part of a path or URL, whose `:` separates
/// path segments, a tag, or a port rather than a key from its value: the
/// middle of `a::key::b`, or a path component ([`is_path_component`]). A `=`, or a
/// `:` followed by a space, still reads as an assignment.
fn is_path_segment(text: &str, start: usize, separator: &str, value: usize) -> bool {
    separator == ":"
        && ((text[..start].ends_with("::") && text[value..].starts_with(':'))
            || is_path_component(text, start))
}

/// Whether the bare key at `start` ends a component of a path or URL
/// (`/tmp/token`, `https://host/token`, `/certs/server.key`). One slash
/// between plain words is not enough: `user/password:…` and the option
/// `/password:…` carry a value.
fn is_path_component(text: &str, start: usize) -> bool {
    if text[start..].starts_with(['"', '\'']) {
        return false;
    }
    let component = text[..start]
        .trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '@'));
    let Some(parent) = component.strip_suffix('/') else {
        return false;
    };
    if parent.ends_with('/') {
        return parent.ends_with(":/");
    }
    parent
        .chars()
        .rev()
        .find(|&c| !(c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '@' | '%' | '+')))
        .is_some_and(|c| matches!(c, '/' | '.' | '~' | '$'))
}

/// Mask the value of every credential-shaped key. After any other key the
/// search resumes at the start of its value, so `error: password=…` and
/// `url=https://host/?token=…` are still examined.
///
/// `glued` also accepts a key right after a single-letter flag or an escape.
/// That takes a second pass over the output of the first: in `\npassword: token: x` the
/// value of the outer key ends before `x`, which only `token` masks.
fn redact_assignments(text: &str, glued: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search_at = 0;
    while search_at < text.len() {
        let Some(caps) = assignment_key_re().captures_at(text, search_at) else {
            break;
        };
        let m = caps.get(0).expect("match always has group 0");
        let escape = caps
            .get(2)
            .or_else(|| caps.get(4))
            .map_or("", |run| run.as_str());
        // An escaped quote is its own boundary: the letter before it may
        // belong to another escape, as in `\n\"password\"`.
        let boundary_ok = if escape.is_empty() {
            leading_ident_ok(text, m.start()) || (glued && follows_escape(text, m.start()))
        } else {
            text[..m.start()].ends_with(escape)
        };
        if !boundary_ok {
            search_at = next_char_index(text, m.start());
            continue;
        }
        let key = caps
            .get(1)
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(5))
            .expect("assignment regex always has a key group")
            .as_str();
        let is_credential = is_credential_key(key)
            || caps
                .get(5)
                .filter(|_| glued)
                .and_then(|bare| unprefixed_key(text, bare.start(), bare.as_str()))
                .is_some_and(is_credential_key);
        let value_at = m.end();
        if !is_credential || is_path_segment(text, m.start(), &caps[6], value_at) {
            search_at = value_at;
            continue;
        }
        let (len, quote) = value_span(&text[..value_at], &text[value_at..], !escape.is_empty());
        out.push_str(&text[last..value_at]);
        out.push_str(&format!("{quote}{REDACTED_MARKER}{quote}"));
        last = value_at + len;
        search_at = last;
    }
    out.push_str(&text[last..]);
    out
}

/// Whether `text`, which follows an option and a blank, starts with a value to
/// mask: not a dash alone, a separator, a shell operator, or a token masked
/// down to its prefix. A word that reads as prose or as another option may still
/// be the credential, so it counts.
fn is_option_value(text: &str) -> bool {
    let word = text[..bare_value_len(text)].trim_end_matches(['.', ':', '!', '?', ')']);
    !word.trim_start_matches('-').is_empty()
        && !text.starts_with(['=', ':'])
        && !SHELL_OPERATORS.contains(&word)
        && !masked_token_re().is_match(text)
}

/// Mask the value of every credential-shaped option separated by blanks,
/// shell continuations, or a JSON argv element boundary. Runs after
/// [`redact_assignments`], so it only adds to what that masks. `--no-…` and
/// `--…-stdin` take no value.
/// A masked value that starts with a dash is still searched, because it may be
/// an option with a credential of its own (`--password --token hunter2`).
fn redact_option_values(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search_at = 0;
    while let Some(caps) = option_re().captures_at(text, search_at) {
        let key = caps.get(1).expect("option regex always has a key group");
        let name = key.as_str();
        let value_at = caps.get(0).expect("match always has group 0").end();
        let argv_quote = caps.get(2).map(|quote| quote.as_str());
        if let Some(quote) = argv_quote {
            let before = text[..key.start() - 1].trim_end_matches('-');
            if !before
                .strip_suffix(quote)
                .is_some_and(|head| head.trim_end().ends_with(['[', ',']))
                || !text[value_at..].starts_with(quote)
            {
                search_at = key.start();
                continue;
            }
        }
        if !(leading_ident_ok(text, key.start()) || follows_escape(text, key.start()))
            || !is_credential_key(name)
            || name.starts_with("no-")
            || name.ends_with("-stdin")
            || is_path_component(text, key.start())
            || (argv_quote.is_none() && !is_option_value(&text[value_at..]))
            || (argv_quote.is_some() && masked_token_re().is_match(&text[value_at..]))
        {
            search_at = key.start();
            continue;
        }
        let (len, quote) = value_span(
            &text[..value_at],
            &text[value_at..],
            argv_quote.is_some_and(|quote| quote.starts_with('\\')),
        );
        out.push_str(&text[last..value_at]);
        out.push_str(&format!("{quote}{REDACTED_MARKER}{quote}"));
        last = value_at + len;
        search_at = if text[value_at..].starts_with('-') {
            value_at
        } else {
            last
        };
    }
    out.push_str(&text[last..]);
    out
}

/// Mask common credentials while leaving identifiers and ordinary text intact.
///
/// The patterns intentionally require credential-specific prefixes or key
/// names; generic hex strings such as git SHAs, task ids, and UUIDs are not
/// secrets. Key names may be bare, colon- or equals-separated, quoted (as in
/// JSON), and compound (`SECRET_TOKEN=`, `X-Api-Key:`, `client_secret=`,
/// `clientSecret=`) when a credential stem is delimited or ends a camelCase
/// key, may be a command-line option (`--api-token=`, `--api-token …`), follow
/// a single-letter flag or an escaped newline (`-Ppassword=`), or sit inside another
/// key's value, including JSON escaped into a string, but not when they name
/// part of a path or URL (`/tmp/token:…`). Private keys that were cut short are
/// masked as far as they go. Applying this function again is safe: its own
/// redaction marker is not a credential-shaped value, so the result is
/// idempotent.
pub fn redact_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    let text = redact_private_keys(text);
    let text = replace_bounded(&text, prefix_re(), leading_ascii_alnum_ok, replace_prefix);
    let text = replace_bounded(
        &text,
        long_prefix_re(),
        leading_ascii_alnum_ok,
        replace_prefix,
    );
    let text = replace_bounded(&text, aws_re(), aws_boundary_ok, replace_aws);
    let text = userinfo_re().replace_all(&text, |caps: &Captures| {
        format!("{}:{REDACTED_MARKER}@", &caps[1])
    });
    let text = replace_bounded(&text, bearer_re(), bearer_boundary_ok, replace_bearer);
    let text = basic_auth_re().replace_all(&text, |caps: &Captures| {
        format!("{}{REDACTED_MARKER}", &caps[1])
    });
    // After `Bearer`, which already masks the whole of a JWT it introduces.
    let text = replace_bounded(&text, jwt_re(), leading_ascii_alnum_ok, |_: &Captures| {
        format!("eyJ{REDACTED_MARKER}")
    });
    let text = redact_assignments(&text, false);
    let text = redact_assignments(&text, true);
    redact_option_values(&text)
}

/// Alias matching the Python module's `redact = redact_text`.
pub fn redact(text: &str) -> String {
    redact_text(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_additional_token_prefixes_without_touching_identifiers() {
        let identifiers = "0123456789abcdef0123456789abcdef01234567 20261016-fixer-abcdef";
        for token in [
            concat!("glpat-", "abcdefghijklmnop"),
            concat!("ASIA", "1234567890ABCD"),
            concat!("ASIA", "1234567890ABCDEF"),
        ] {
            let text = format!("{token} {identifiers}");
            let redacted = redact_text(&text);
            assert!(
                !redacted.contains(token),
                "{token:?} leaked into {redacted:?}"
            );
            assert!(redacted.contains(REDACTED_MARKER));
            assert!(redacted.contains(identifiers));
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    #[test]
    fn masks_camel_case_credentials_but_not_ordinary_camel_case_fields() {
        for key in [
            "apiKey",
            "accessToken",
            "refreshToken",
            "clientSecret",
            "dbPassword",
            "clientAPIKey",
            "myApiKey",
            "awsSecretAccessKey",
        ] {
            let text = format!(r#"{key}=supersecretvalue "{key}": "supersecretvalue""#);
            let redacted = redact_text(&text);
            assert!(!redacted.contains("supersecretvalue"));
            assert!(redacted.contains(&format!("{key}={REDACTED_MARKER}")));
            assert!(redacted.contains(&format!(r#""{key}": "{REDACTED_MARKER}""#)));
            assert_eq!(redact_text(&redacted), redacted);
        }

        let ordinary = "passwordlessEnabled=true tokenizerCount=500 apiKeyboard=standard";
        assert_eq!(redact_text(ordinary), ordinary);
    }

    #[test]
    fn masks_generic_key_credential_stems_without_touching_identifiers() {
        for key in [
            "PRIVATE_KEY",
            "SSH_KEY",
            "ACCESS_KEY",
            "DEPLOY_KEY",
            "SIGNING_KEY",
            "ENCRYPTION_KEY",
        ] {
            let text = format!("{key}=fake1234567890abcdef");
            let redacted = redact_text(&text);
            assert!(!redacted.contains("fake1234567890abcdef"));
            assert!(redacted.contains(&format!("{key}={REDACTED_MARKER}")));
            assert_eq!(redact_text(&redacted), redacted);
        }

        for key in ["privateKey", "accessKey"] {
            let text = format!(r#"{key}=fake1234567890abcdef "{key}": "fake1234567890abcdef""#);
            let redacted = redact_text(&text);
            assert!(!redacted.contains("fake1234567890abcdef"));
            assert!(redacted.contains(&format!("{key}={REDACTED_MARKER}")));
            assert!(redacted.contains(&format!(r#""{key}": "{REDACTED_MARKER}""#)));
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    #[test]
    fn preserves_non_credential_key_suffixed_names() {
        // Every value below is the same credential-shaped string
        // `masks_generic_key_credential_stems_without_touching_identifiers`
        // uses to prove the generic `key` stem redacts it; here each name is
        // paired with that value to pin that the denylist, not an
        // innocuous-looking value, is what keeps these names untouched.
        let text = concat!(
            "foreign_key=fake1234567890abcdef primary_key=fake1234567890abcdef ",
            "sort_key=fake1234567890abcdef cache_key=fake1234567890abcdef ",
            "partition_key=fake1234567890abcdef key_count=fake1234567890abcdef ",
            "FOREIGN_KEY=fake1234567890abcdef PRIMARY_KEY=fake1234567890abcdef ",
            "SORT_KEY=fake1234567890abcdef CACHE_KEY=fake1234567890abcdef ",
            "PARTITION_KEY=fake1234567890abcdef KEY_COUNT=fake1234567890abcdef ",
            "foreignKey=fake1234567890abcdef primaryKey=fake1234567890abcdef"
        );
        assert_eq!(redact_text(text), text);
    }

    #[test]
    fn preserves_ordinary_camel_case_fields_that_merely_contain_credential_letters() {
        for key in [
            "secretName",
            "tokenSupply",
            "secretSauce",
            "passwordPolicy",
            "accessTokenCount",
            "clientSecretName",
            "apiKeyDescription",
            "passwordlessEnabled",
            "tokenizerCount",
            "apiKeyboard",
        ] {
            let text = format!(r#"{key}: ordinary-value "{key}"="ordinary-value""#);
            assert_eq!(redact_text(&text), text);
        }
    }

    #[test]
    fn masks_supported_credentials_without_touching_identifiers() {
        let text = concat!(
            "sk-",
            "fake-1234567890 ",
            "ghp_",
            "fake1234567890 ",
            "xoxb-",
            "fake1234567890 ",
            "AKIA",
            "1234567890ABCDEF ",
            "Bearer ",
            "fake-bearer-token ",
            "password=supersecret api_key='key-secret'\n",
            "-----BEGIN RSA ",
            "PRIVATE KEY-----\nprivate-material\n",
            "-----END RSA ",
            "PRIVATE KEY-----",
        );
        let redacted = redact_text(text);

        for leaked in [
            "fake-1234567890",
            "fake1234567890",
            "1234567890ABCDEF",
            "fake-bearer-token",
            "supersecret",
            "key-secret",
            "private-material",
        ] {
            assert!(
                !redacted.contains(leaked),
                "{leaked:?} leaked into {redacted:?}"
            );
        }
        assert!(redacted.contains(&format!("sk-{REDACTED_MARKER}")));
        assert!(redacted.contains(&format!("AKIA{REDACTED_MARKER}")));
        assert!(redacted.contains(&format!("Bearer {REDACTED_MARKER}")));

        let identifiers = [
            "20261016-fixer-abcdef",
            "0123456789abcdef0123456789abcdef01234567",
            "550e8400-e29b-41d4-a716-446655440000",
        ]
        .join(" ");
        assert_eq!(redact_text(&identifiers), identifiers);
    }

    #[test]
    fn masks_compound_and_colon_credential_assignments() {
        let text = concat!(
            "SECRET_TOKEN=abc123xyz API_TOKEN=abc123xyz AWS_SECRET_ACCESS_KEY=",
            "abc123xyzdef DB_PASSWORD=hunter2hunter2 client_secret=abc123xyzdef\n",
            "password: hunter2hunter2\n",
            "\"password\": \"hunter2hunter2\"\n",
            "X-Api-Key: abc123xyzdef\n",
            "passwordless=notasecret tokenizer_count=500",
        );
        let redacted = redact_text(text);

        for leaked in ["abc123xyz", "abc123xyzdef", "hunter2hunter2"] {
            assert!(!redacted.contains(leaked));
        }
        for expected in [
            "SECRET_TOKEN=…[redacted]",
            "API_TOKEN=…[redacted]",
            "AWS_SECRET_ACCESS_KEY=…[redacted]",
            "DB_PASSWORD=…[redacted]",
            "client_secret=…[redacted]",
            "password: …[redacted]",
            "\"password\": \"…[redacted]\"",
            "X-Api-Key: …[redacted]",
        ] {
            assert!(
                redacted.contains(expected),
                "missing {expected:?} in {redacted:?}"
            );
        }

        assert!(redacted.contains("passwordless=notasecret"));
        assert!(redacted.contains("tokenizer_count=500"));
        assert_eq!(redact_text(&redacted), redacted);
    }

    #[test]
    fn is_idempotent_and_counts_each_masked_occurrence() {
        let value = concat!(
            "sk-",
            "fake-1234567890 token=supersecret and ",
            "sk-",
            "other-0987654321",
        );
        let redacted = redact_text(value);
        assert_eq!(redact_text(&redacted), redacted);
        assert_eq!(redacted.matches("sk-…[redacted]").count(), 2);
    }

    #[test]
    fn masks_short_or_empty_values_for_credential_keys() {
        let text = r#"token=x password="no" api_key='' ordinary=x"#;
        let redacted = redact_text(text);
        assert!(redacted.contains("token=…[redacted]"));
        assert!(redacted.contains(r#"password="…[redacted]""#));
        assert!(redacted.contains("api_key='…[redacted]'"));
        assert!(redacted.contains("ordinary=x"));
    }

    /// Finding A1: a credential inside an ordinary key's value.
    #[test]
    fn masks_credentials_that_follow_an_ordinary_key() {
        for (text, expected) in [
            ("error: password=hunter2", "error: password=…[redacted]"),
            ("env: DB_PASSWORD=hunter2", "env: DB_PASSWORD=…[redacted]"),
            (
                "url=https://x/?token=abc123",
                "url=https://x/?token=…[redacted]",
            ),
            (
                "a: b: c=d: password: hunter2 done",
                "a: b: c=d: password: …[redacted] done",
            ),
            (
                r#"{"env": {"API_TOKEN": "abc 123"}}"#,
                r#"{"env": {"API_TOKEN": "…[redacted]"}}"#,
            ),
            (
                r#"note="password=hunter2 and more""#,
                r#"note="password=…[redacted] and more""#,
            ),
            (
                "error:\n  password=hunter2\n",
                "error:\n  password=…[redacted]\n",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// Resuming inside an ordinary key's value must not start treating the
    /// middle of a path as an assignment.
    #[test]
    fn preserves_paths_and_ordinary_nested_assignments() {
        for text in [
            "see mv_core::token::Grant and crate::key::Name",
            "url=https://host:8080/path?page=2&sort_key=name",
            "at 10:30: status: done, count=3",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// A credential-named component of a path or URL is not a key.
    #[test]
    fn preserves_credential_named_path_and_url_components() {
        for text in [
            "url=https://host/token:latest",
            "url=https://host:8080/v1/token:latest",
            "url=http://localhost:8080/token:latest",
            "https://token:8080/path",
            "url=https://auth.token:8080/path",
            "path=/tmp/token:value",
            "/tmp/token:value",
            "path: /tmp/api_key:12:5",
            r#"{"path":"/tmp/token:value"}"#,
            "path=./token:value path=~/token:value path=$HOME/token:value",
            "image=ghcr.io/org/token:v1",
            "volume=/certs/server.key:/certs/server.key:ro",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// The path check must not swallow an assignment that sits next to a
    /// slash, or one in a URL's query or fragment.
    #[test]
    fn masks_assignments_beside_paths_and_in_url_queries() {
        for (text, expected) in [
            (
                "url=https://x/token:latest?token=abc123",
                "url=https://x/token:latest?token=…[redacted]",
            ),
            (
                "url=https://x/a?b=1&api_key=abc123",
                "url=https://x/a?b=1&api_key=…[redacted]",
            ),
            (
                "url=https://x/cb#access_token=abc123",
                "url=https://x/cb#access_token=…[redacted]",
            ),
            (
                "path=/tmp/token:value password=hunter2",
                "path=/tmp/token:value password=…[redacted]",
            ),
            (
                "login user/password:hunter2",
                "login user/password:…[redacted]",
            ),
            (
                "run /user:bob /password:hunter2",
                "run /user:bob /password:…[redacted]",
            ),
            ("//password:hunter2", "//password:…[redacted]"),
            (
                "example.com/token: hunter2",
                "example.com/token: …[redacted]",
            ),
            ("/prod/db/password=hunter2", "/prod/db/password=…[redacted]"),
            (
                "spring.datasource.password:hunter2",
                "spring.datasource.password:…[redacted]",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// A long chain of ordinary keys is one pass, not one pass per key.
    #[test]
    fn nested_ordinary_keys_stay_linear() {
        let mut text = "a=".repeat(50_000);
        text.push_str("password=hunter2");
        let redacted = redact_text(&text);
        assert!(redacted.ends_with("a=password=…[redacted]"));
    }

    /// Finding A20: a private key with no `END` line.
    #[test]
    fn masks_private_keys_cut_off_before_their_end_line() {
        let begin = concat!("-----BEGIN RSA ", "PRIVATE KEY-----");
        let line = "MIIEfakefakefakefakefakefakefakefakefake";
        for (body, rest) in [
            (format!("\n{line}\n{line}\nMIIEfa"), ""),
            (format!("\r\n{line}\r\n{line}"), "\r\n"),
            (
                format!("\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\n{line}"),
                "\n",
            ),
            (format!("\n 2 | {line}\n 3 | MIIEfa"), "\n"),
            (format!(r"\n{line}\nMIIEfa"), ""),
            (
                format!("\n{line}\nMIIEfa"),
                "\nthe next report line stays\n",
            ),
        ] {
            let redacted = redact_text(&format!("key {begin}{body}{rest}"));
            assert_eq!(redacted, format!("key {begin}\n{REDACTED_MARKER}{rest}"));
            assert_eq!(redact_text(&redacted), redacted);
        }

        // A cut-off key does not hide a later complete one, and naming the
        // marker in prose masks nothing.
        let end = concat!("-----END RSA ", "PRIVATE KEY-----");
        let both = format!("{begin}\n{line}\n{end}\nthen again\n{begin}\n{line}");
        assert_eq!(
            redact_text(&both),
            format!("{begin}\n{REDACTED_MARKER}\n{end}\nthen again\n{begin}\n{REDACTED_MARKER}")
        );
        let prose = format!("a file with {begin} in it is refused\nsee the docs for more");
        assert_eq!(redact_text(&prose), prose);
    }

    /// Finding A20: `user:password@` in a URL.
    #[test]
    fn masks_url_userinfo_passwords() {
        for (text, expected) in [
            (
                "clone https://user:hunter2@host/repo failed",
                "clone https://user:…[redacted]@host/repo failed",
            ),
            (
                "postgres://app:hun@ter2@db:5432/x",
                "postgres://app:…[redacted]@db:5432/x",
            ),
            ("redis://:hunter2@cache", "redis://:…[redacted]@cache"),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        for text in [
            "https://host:8080/@scope/pkg",
            "ssh://git@host:22/repo",
            "git@host:owner/repo",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// Finding A20: `Authorization: Basic`.
    #[test]
    fn masks_basic_authorization_headers() {
        for (text, expected) in [
            (
                "> Authorization: Basic dXNlcjpwYXNz",
                "> Authorization: Basic …[redacted]",
            ),
            (
                r#"{"authorization": "basic dXNlcjpwYXNz"}"#,
                r#"{"authorization": "basic …[redacted]"}"#,
            ),
            (
                "-H 'Proxy-Authorization: Basic YTpi'",
                "-H 'Proxy-Authorization: Basic …[redacted]'",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        let ordinary = "Basic checks passed; authorization: basic";
        assert_eq!(redact_text(ordinary), ordinary);
    }

    /// Finding A20: the prefixes the original list left out.
    #[test]
    fn masks_the_remaining_token_prefixes() {
        let body = "fake1234567890fake1234567890";
        for prefix in ["ghs_", "ghu_", "ghr_", "xai-", "AIza", "npm_", "xapp-"] {
            let redacted = redact_text(&format!("got {prefix}{body} here"));
            assert_eq!(redacted, format!("got {prefix}{REDACTED_MARKER} here"));
            assert_eq!(redact_text(&redacted), redacted);
        }
        let ordinary = "npm_config_registry npm_lifecycle_event xai-org/some-long-repository-name";
        assert_eq!(redact_text(ordinary), ordinary);
    }

    /// Finding A20: JWTs.
    #[test]
    fn masks_json_web_tokens() {
        let header = concat!("eyJ", "fakefakefakefake1");
        let payload = concat!("eyJ", "bodybodybody");
        for token in [
            format!("{header}.{payload}.sig-nature_1"),
            format!("{header}.{payload}.s"),
            format!("{header}.{payload}.sig.more"),
        ] {
            let redacted = redact_text(&format!("cookie {token} end"));
            assert_eq!(redacted, format!("cookie eyJ{REDACTED_MARKER} end"));
            assert_eq!(redact_text(&redacted), redacted);
            assert_eq!(
                redact_text(&format!("Bearer {token}")),
                format!("Bearer {REDACTED_MARKER}")
            );
        }
    }

    /// `{}` encodes to `e30`, which does not start with `eyJ`.
    #[test]
    fn masks_a_signed_json_web_token_with_an_empty_payload() {
        let header = concat!("eyJ", "fakefakefakefake1");
        let signature = "s".repeat(43);
        let redacted = redact_text(&format!("cookie {header}.e30.{signature} end"));
        assert_eq!(redacted, format!("cookie eyJ{REDACTED_MARKER} end"));
        assert_eq!(redact_text(&redacted), redacted);
    }

    /// Whitespace before the claims object shifts the whole encoding.
    #[test]
    fn masks_json_web_tokens_whose_payload_starts_with_whitespace() {
        let header = concat!("eyJ", "fakefakefakefake1");
        let signature = "s".repeat(43);
        for payload in [
            // ` {"sub":"fake"}`
            concat!("IHsi", "c3ViIjoiZmFrZSJ9"),
            // `\n{"sub":"fake"}`
            concat!("Cnsi", "c3ViIjoiZmFrZSJ9"),
            // `\r\n{"sub":"fake"}`
            concat!("DQp7", "InN1YiI6ImZha2UifQ"),
            // `\t{}`
            "CXt9",
        ] {
            let redacted = redact_text(&format!("cookie {header}.{payload}.{signature} end"));
            assert_eq!(redacted, format!("cookie eyJ{REDACTED_MARKER} end"));
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// `eyJ` also starts ordinary names; only header, payload and signature
    /// together make a JWT.
    #[test]
    fn preserves_dotted_names_that_only_start_like_a_json_web_token() {
        for text in [
            "https://eyJenkins.example/path",
            "url=https://eyJenkins.example.com:8080/job/build.xml",
            "eyJenkins.internal.example.com",
            "eyJenkinsBuildController.internal.example.com",
            "eyJavaPackageNameLong.ClassName.methodName",
            "eyJenkinsBuildController.eyJenkinsAgentNode",
            "eyJenkins. Then more.",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// Finding A20: a quoted value holding the other quote character.
    #[test]
    fn masks_quoted_values_containing_the_other_quote() {
        for (text, expected) in [
            (
                r#"password="it's a secret" next"#,
                r#"password="…[redacted]" next"#,
            ),
            (
                r#"'token': 'say "hi" now', x"#,
                r#"'token': '…[redacted]', x"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// Card `20261224-b-f51438`: a key preceded by a dash.
    #[test]
    fn masks_credentials_in_command_line_options() {
        for (text, expected) in [
            (
                "run --password=hunter2 --verbose",
                "run --password=…[redacted] --verbose",
            ),
            ("--api-token=abc123", "--api-token=…[redacted]"),
            ("run -password=hunter2", "run -password=…[redacted]"),
            (
                r#"run --client-secret="two words" --user=bob"#,
                r#"run --client-secret="…[redacted]" --user=bob"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// An option is judged by the same key rules as a bare key.
    #[test]
    fn options_follow_the_existing_key_rules() {
        for key in ["token-limit", "api-key", "key"] {
            let bare = redact_text(&format!("{key}=5"));
            assert_eq!(bare, format!("{key}={REDACTED_MARKER}"));
            assert_eq!(redact_text(&format!("--{key}=5")), format!("--{bare}"));
        }
        for text in [
            "--passwords-file=path/to/x",
            "--tokenizer-count=5",
            "--sort-key=name --cache-key=v1",
            "--passwordless=true",
            "path=/tmp/--token:5",
            // Dashes that join the key to a longer name are not an option.
            "9--password=x",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    #[test]
    fn preserves_prose_containing_the_word_password() {
        for text in [
            "the password was rotated, and the token is unchanged",
            "pass --password, on the command line - password rules apply",
            r#"the \"password\" field is required; "password" is not a label"#,
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// Card `20261224-b-f51438`: JSON held inside a JSON string.
    #[test]
    fn masks_credentials_in_escaped_json() {
        for (text, expected) in [
            (
                r#"{\"password\":\"x\"}"#,
                r#"{\"password\":\"…[redacted]\"}"#,
            ),
            (
                r#"{"body":"{\"user\":\"bob\",\"api_key\": \"a, b\",\"n\":1}"}"#,
                r#"{"body":"{\"user\":\"bob\",\"api_key\": \"…[redacted]\",\"n\":1}"}"#,
            ),
            // The key follows an escaped newline.
            (
                r#""{\n\"password\":\"x\"\n}""#,
                r#""{\n\"password\":\"…[redacted]\"\n}""#,
            ),
            // Escaped twice.
            (
                r#"{\\\"token\\\":\\\"x y\\\",\\\"n\\\":1}"#,
                r#"{\\\"token\\\":\\\"…[redacted]\\\",\\\"n\\\":1}"#,
            ),
            // The value holds a quote, then ends in a backslash.
            (
                r#"{\"token\":\"a\\\"b c\",\"n\":1}"#,
                r#"{\"token\":\"…[redacted]\",\"n\":1}"#,
            ),
            (
                r#"{\"token\":\"a b\\\\\",\"n\":1}"#,
                r#"{\"token\":\"…[redacted]\",\"n\":1}"#,
            ),
            // The outer string ends before the value does.
            (
                r#"{"body":"{\"token\":\"a b","n":1}"#,
                r#"{"body":"{\"token\":\"…[redacted]\"","n":1}"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        for text in [
            r#"{\"passwordPolicy\":\"strict\",\"sort_key\":\"name\"}"#,
            r#"{\"note\":\"a password\",\"n\":1}"#,
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// Card `20261224-b-f51438`: an escaped quote does not end the value.
    #[test]
    fn masks_quoted_values_containing_an_escaped_quote() {
        for (text, expected) in [
            (
                r#"{"password": "ab\"cd ef", "n": 1}"#,
                r#"{"password": "…[redacted]", "n": 1}"#,
            ),
            (r"token='it\'s a secret' next", r"token='…[redacted]' next"),
            // An even run of backslashes escapes itself, not the quote.
            (
                r#"password="ab\\" user="bob""#,
                r#"password="…[redacted]" user="bob""#,
            ),
            // No closing quote: cut short, or a literal final backslash.
            (r#"password="ab\"cd"#, r#"password="…[redacted]""#),
            (
                r#"password="C:\dir\" is set"#,
                r#"password="…[redacted]" is set"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// Card `20261225-b-c1b376`, shape 1: an option and a blank before the
    /// value.
    #[test]
    fn masks_option_values_that_follow_a_blank() {
        for (text, expected) in [
            (
                "run --password hunter2 --verbose",
                "run --password …[redacted] --verbose",
            ),
            ("--password VALUE", "--password …[redacted]"),
            ("--api-key \t abc123", "--api-key \t …[redacted]"),
            (
                "run -password hunter2; next",
                "run -password …[redacted]; next",
            ),
            (
                r#"run --client-secret "two words" --user bob"#,
                r#"run --client-secret "…[redacted]" --user bob"#,
            ),
            (
                r#"{"cmd":"run --token \"two words\" --user bob"}"#,
                r#"{"cmd":"run --token …[redacted] --user bob"}"#,
            ),
            (
                "run --password 'two words\nnext line",
                "run --password …[redacted]\nnext line",
            ),
            (
                r"usage:\n--password hunter2 --verbose",
                r"usage:\n--password …[redacted] --verbose",
            ),
            // The value holds an assignment of its own.
            (
                r#"--password token="two words" next"#,
                "--password …[redacted] next",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// Card `20261225-b-c1b376`: logged argv keeps options and values in
    /// separate JSON array elements, including JSON escaped into a string.
    #[test]
    fn masks_option_values_in_json_argv() {
        for (text, expected) in [
            (
                r#"["run", "--password", "two words", "--user", "bob"]"#,
                r#"["run", "--password", "…[redacted]", "--user", "bob"]"#,
            ),
            (
                r#"{"argv":["--api-key","a, b; c","--token","-value"]}"#,
                r#"{"argv":["--api-key","…[redacted]","--token","…[redacted]"]}"#,
            ),
            (
                r#"[\"--password\", \"two words\", \"--user\", \"bob\"]"#,
                r#"[\"--password\", \"…[redacted]\", \"--user\", \"bob\"]"#,
            ),
            (
                r#"[\\\"--client-secret\\\",\\\"two words\\\"]"#,
                r#"[\\\"--client-secret\\\",\\\"…[redacted]\\\"]"#,
            ),
            (
                "[\"--password\",\n  \"two words\", \"bob\"]",
                "[\"--password\",\n  \"…[redacted]\", \"bob\"]",
            ),
            (
                r#"["--token", "ghp_fake1234567890", "bob"]"#,
                r#"["--token", "ghp_…[redacted]", "bob"]"#,
            ),
            (
                r#"["--password", "|", "--user", "bob"]"#,
                r#"["--password", "…[redacted]", "--user", "bob"]"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        for text in [
            r#"["--user", "bob", "--passwords-file", "path"]"#,
            r#"["--password-stdin", "host", "--no-token", "true"]"#,
            r#"["--password"]"#,
            r#"["9--password", "two words"]"#,
            r#"the "--password", "field" is required"#,
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    #[test]
    fn masks_option_values_after_shell_continuations() {
        for (text, expected) in [
            (
                "run --password \\\n  hunter2 --user bob",
                "run --password \\\n  …[redacted] --user bob",
            ),
            (
                "run --token \t\\\r\n\t\"two words\" --user bob",
                "run --token \t\\\r\n\t\"…[redacted]\" --user bob",
            ),
            (
                "run --api-key \\\n \\\n value next",
                "run --api-key \\\n \\\n …[redacted] next",
            ),
            (
                "run --password \\\n --token value next",
                "run --password \\\n …[redacted] …[redacted] next",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        for text in [
            "run --user \\\n bob",
            r"run --password \",
            "run --password \\\n | next",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// Neither a leading dash nor an ordinary word shows that the value is not
    /// the credential.
    #[test]
    fn masks_option_values_that_look_like_options_or_prose() {
        for (text, expected) in [
            ("run --password -hunter2", "run --password …[redacted]"),
            (
                "run --password --hunter2 next",
                "run --password …[redacted] next",
            ),
            ("run --password on", "run --password …[redacted]"),
            (
                "run --password the --user bob",
                "run --password …[redacted] --user bob",
            ),
            // Prose that names an option reads the same, so it loses a word.
            (
                "pass --password on the command line",
                "pass --password …[redacted] the command line",
            ),
            // The word masked as a value is an option with its own value.
            (
                "run --password --token hunter2 next",
                "run --password …[redacted] …[redacted] next",
            ),
            (
                "run --password --verbose --token hunter2",
                "run --password …[redacted] --token …[redacted]",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    #[test]
    fn preserves_options_without_a_credential_value() {
        for text in [
            "pass --password, or --token; --api-key.",
            "run --password",
            "run --password | tee log",
            "run --password && next",
            "run --password - and --token -- file",
            "docker login --password-stdin ghcr.io",
            "run --no-password now",
            "run --passwords-file path --tokenizer-count 5 --sort-key name",
            "a well-known-token value and a 9--password x",
            "ls /tmp/x/--token now",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// An option value an earlier pass masks keeps the prefix it always had.
    #[test]
    fn option_values_with_a_known_prefix_keep_their_format() {
        let token = concat!("ghp_", "fake1234567890");
        for (text, expected) in [
            (
                format!("--token {token} next"),
                "--token ghp_…[redacted] next",
            ),
            (
                format!(r#"{{"cmd":"run --token {token}"}}"#),
                r#"{"cmd":"run --token ghp_…[redacted]"}"#,
            ),
            (
                format!("--token '{token}' next"),
                "--token 'ghp_…[redacted]' next",
            ),
            (
                concat!("--token Bearer ", "fake-bearer-token next").to_owned(),
                "--token Bearer …[redacted] next",
            ),
            (
                format!(r#"--password "my {token} words" next"#),
                r#"--password "…[redacted]" next"#,
            ),
        ] {
            let redacted = redact_text(&text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// Card `20261225-b-c1b376`, shape 2: a bare key whose quoted value is
    /// escaped.
    #[test]
    fn masks_escaped_quoted_values_of_bare_keys() {
        for (text, expected) in [
            (
                r#"{"cmd":"password=\"two words\" run"}"#,
                r#"{"cmd":"password=…[redacted] run"}"#,
            ),
            (
                r"echo token: \'a, b; c\' done",
                r"echo token: …[redacted] done",
            ),
            (
                r#"{\"cmd\":\"password=\\\"two words\\\" run\"}"#,
                r#"{\"cmd\":\"password=…[redacted] run\"}"#,
            ),
            // The outer string ends before the value does.
            (
                r#"{"cmd":"password=\"two words","n":1}"#,
                r#"{"cmd":"password=…[redacted],"n":1}"#,
            ),
            // One word: the format is the one it already had.
            (
                r#"{"cmd":"password=\"hunter2\" run"}"#,
                r#"{"cmd":"password=…[redacted] run"}"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        // Here the escaped quote closes the text around the key.
        assert_eq!(
            redact_text(r#"the \"password=\" field and the "user" field"#),
            r#"the \"password=…[redacted] field and the "user" field"#
        );
    }

    /// Card `20261225-b-c1b376`, shape 3: no closing quote on the line.
    #[test]
    fn masks_cut_off_quoted_values_to_the_end_of_the_line() {
        for (text, expected) in [
            (r#"password="two words"#, "password=…[redacted]"),
            (
                "password=\"two, more; words  \r\nnext line stays",
                "password=…[redacted]  \r\nnext line stays",
            ),
            (
                r#"{"n": 1, "token": "two words"#,
                r#"{"n": 1, "token": …[redacted]"#,
            ),
            (r#"{\"token\":\"two words"#, r#"{\"token\":…[redacted]"#),
            (r#"password=\"two words"#, "password=…[redacted]"),
            // Cut off after an escaped quote inside the value.
            (r#"password="ab\"cd ef"#, r#"password="…[redacted]""#),
            // One word: the format is the one it already had.
            (
                "password='hunter2\nnext line stays",
                "password=…[redacted]\nnext line stays",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        // A quote that closes the text around the key opens no value.
        for (text, expected) in [
            (
                "grep 'password=' notes.txt",
                "grep 'password=…[redacted] notes.txt",
            ),
            (
                "grep 'password=\"' notes.txt",
                "grep 'password=…[redacted] notes.txt",
            ),
            (r#"print("token: ", x)"#, r#"print("token: …[redacted], x)"#),
        ] {
            assert_eq!(redact_text(text), expected);
        }
        let ordinary = "note=\"two words\nsummary='it is cut off";
        assert_eq!(redact_text(ordinary), ordinary);
    }

    #[test]
    fn preserves_text_after_mixed_quote_closers() {
        for (text, expected) in [
            (
                r#"grep 'password="' notes.txt"#,
                "grep 'password=…[redacted] notes.txt",
            ),
            (
                r#"grep "password='" notes.txt"#,
                "grep \"password=…[redacted] notes.txt",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    /// Shapes 2 and 3 with a blank right after the opening quote.
    #[test]
    fn masks_quoted_values_that_start_with_a_blank() {
        for (text, expected) in [
            (r#"password=\" two words\""#, "password=…[redacted]"),
            (r#"password=\" two words"#, "password=…[redacted]"),
            (r#"password=" two words"#, "password=…[redacted]"),
            (
                "token: '\ttwo words\nnext line stays",
                "token: …[redacted]\nnext line stays",
            ),
            (
                r#"{"cmd":"run \"a b\" password=\" two words\" next"}"#,
                r#"{"cmd":"run \"a b\" password=…[redacted] next"}"#,
            ),
            (
                r#"{"cmd":"password=\" two words","n":1}"#,
                r#"{"cmd":"password=…[redacted],"n":1}"#,
            ),
            (
                r#"{"user": "bob", "password": " two words"#,
                r#"{"user": "bob", "password": …[redacted]"#,
            ),
            // An apostrophe opens no string.
            (
                "don't log password=' two words",
                "don't log password=…[redacted]",
            ),
            (
                r#"run --password \" two words\" next"#,
                "run --password …[redacted] next",
            ),
            (
                r#"run --password " two words"#,
                "run --password …[redacted]",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        // Here the quote closes a string opened before the key.
        for (text, expected) in [
            (
                r#"read -p "Enter password: " answer"#,
                r#"read -p "Enter password: …[redacted] answer"#,
            ),
            (
                r#"{"cmd":"echo \"the token: \" done"}"#,
                r#"{"cmd":"echo \"the token: …[redacted] done"}"#,
            ),
        ] {
            assert_eq!(redact_text(text), expected);
        }
    }

    #[test]
    fn masks_quoted_values_that_start_with_punctuation() {
        for prefix in [",", ";", ")", "]", "}", ">", "'"] {
            for text in [
                format!(r#"password=\"{prefix}two words\" next"#),
                format!(r#"password=\"{prefix}two words"#),
                format!(r#"password="{prefix}two words"#),
            ] {
                let expected = if text.ends_with(" next") {
                    "password=…[redacted] next"
                } else {
                    "password=…[redacted]"
                };
                let redacted = redact_text(&text);
                assert_eq!(redacted, expected, "prefix={prefix:?}");
                assert_eq!(redact_text(&redacted), redacted);
            }
        }
        for (text, expected) in [
            (r#"token=\'"two words\' next"#, "token=…[redacted] next"),
            (r#"token='"two words"#, "token=…[redacted]"),
            (r#"print("token: ", x)"#, r#"print("token: …[redacted], x)"#),
            (
                r#"print(\"token: \"; next)"#,
                r#"print(\"token: …[redacted]; next)"#,
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
    }

    #[test]
    fn masks_quoted_keys_after_an_unclosed_escaped_value() {
        for prefix in ["", ",", ";", "]", "'", "é"] {
            let text = format!(r#"token=\"{prefix} "password": "two words", "user": "bob""#);
            let redacted = redact_text(&text);
            assert_eq!(
                redacted, r#"token=…[redacted] "password": "…[redacted]", "user": "bob""#,
                "prefix={prefix:?}"
            );
            assert_eq!(redact_text(&redacted), redacted);
        }
        let text = r#"token=\' 'api_key': 'two words' next"#;
        let redacted = redact_text(text);
        assert_eq!(redacted, "token=…[redacted] 'api_key': '…[redacted]' next");
        assert_eq!(redact_text(&redacted), redacted);
    }

    #[test]
    fn masks_lowercase_keys_glued_to_other_single_letter_flags() {
        for (text, expected) in [
            (
                "gradle -Ppassword=hunter2 build",
                "gradle -Ppassword=…[redacted] build",
            ),
            (
                r#"gradle -Ptoken="two words" -Puser=bob"#,
                r#"gradle -Ptoken="…[redacted]" -Puser=bob"#,
            ),
            ("run -xapikey=value next", "run -xapikey=…[redacted] next"),
            (
                "-Ppassword: token: hunter2",
                "-Ppassword: …[redacted] …[redacted]",
            ),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        for text in [
            "gradle -Puser=bob -PpasswordPolicy=strict -Ptokens=5",
            "Ppassword=x xapikey=x foo-Ppassword=x",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    /// Card `20261225-b-c1b376`, shape 4: a letter that belongs to a `-D` flag
    /// or an escape, not to the key.
    #[test]
    fn masks_keys_after_an_escaped_newline_or_a_define_flag() {
        for (text, expected) in [
            (
                r"user=bob\npassword=hunter2 next",
                r"user=bob\npassword=…[redacted] next",
            ),
            (
                r"a\r\n\ttoken: hunter2 next",
                r"a\r\n\ttoken: …[redacted] next",
            ),
            (
                r"a\n--password=hunter2 next",
                r"a\n--password=…[redacted] next",
            ),
            (
                r#"'{\n"password": "two words"}'"#,
                r#"'{\n"password": "…[redacted]"}'"#,
            ),
            (
                "java -Dpassword=hunter2 -jar x.jar",
                "java -Dpassword=…[redacted] -jar x.jar",
            ),
            (
                r#"mvn -DPASSWORD="two words" test"#,
                r#"mvn -DPASSWORD="…[redacted]" test"#,
            ),
            // The value names a key of its own, whose value stays masked.
            (
                r"\npassword: token: hunter2",
                r"\npassword: …[redacted] …[redacted]",
            ),
            // Masked before this card too, and still.
            ("-DdbPassword=x", "-DdbPassword=…[redacted]"),
            (r"\ndb_password=x", r"\ndb_password=…[redacted]"),
        ] {
            let redacted = redact_text(text);
            assert_eq!(redacted, expected);
            assert_eq!(redact_text(&redacted), redacted);
        }
        for text in [
            r"a\nuser=bob\npasswordless=true\ntokenizer_count=5",
            "java -Duser=bob -DpasswordPolicy=strict -Dtokens=5",
            // No escape or flag: the letter is part of the name.
            "npassword=x Dpassword=x foo-Dpassword=x",
            r#"{\"nkey\":\"x\"}"#,
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    #[test]
    fn empty_input_round_trips_to_empty_output() {
        assert_eq!(redact_text(""), "");
    }

    #[test]
    fn redact_is_an_alias_for_redact_text() {
        assert_eq!(
            redact("token=supersecret"),
            redact_text("token=supersecret")
        );
    }

    #[test]
    fn preserves_boundary_characters_around_masked_tokens() {
        assert_eq!(
            redact_text("(sk-fake-1234567890)"),
            format!("(sk-{REDACTED_MARKER})")
        );
        assert_eq!(
            redact_text("(AKIA1234567890ABCDEF)"),
            format!("(AKIA{REDACTED_MARKER})")
        );
        assert_eq!(
            redact_text("see Bearer fake-bearer-token!"),
            format!("see Bearer {REDACTED_MARKER}!")
        );
    }

    /// Card `20261123-b-7f6462` fix-round: a consuming trailing
    /// `($|[^A-Za-z0-9])` stole the next token's leading boundary, so
    /// `redact_text("AKIA… AKIA…")` leaked the second key. Separators
    /// that main's fancy-regex version also treats as boundaries must
    /// mask both sides; a secret glued inside a longer alnum word must
    /// still not match.
    #[test]
    fn adjacent_secrets_mask_both_sides_of_a_shared_boundary() {
        let akia_a = concat!("AKIA", "ABCDEFGHIJKLMNOP");
        let akia_b = concat!("AKIA", "QRSTUVWXYZ234567");
        let asia_a = concat!("ASIA", "1234567890ABCD");
        let asia_b = concat!("ASIA", "1234567890ABCDEF");
        let bearer_a = concat!("Bearer ", "tok-aaaa-1111");
        let bearer_b = concat!("Bearer ", "tok-bbbb-2222");
        let sk_a = concat!("sk-", "aaaa1111bbbb");
        let sk_b = concat!("sk-", "cccc2222dddd");
        let ghp_a = concat!("ghp_", "aaaa1111bbbb");
        let ghp_b = concat!("ghp_", "cccc2222dddd");
        let xoxb_a = concat!("xoxb-", "aaaa1111bbbb");
        let xoxb_b = concat!("xoxb-", "cccc2222dddd");
        let assign_a = "password=secret1";
        let assign_b = "password=secret2";
        let assign_dq_a = r#""password"="secret1""#;
        let assign_dq_b = r#""password"="secret2""#;
        let assign_sq_a = "'password'='secret1'";
        let assign_sq_b = "'password'='secret2'";

        let masked_akia = format!("AKIA{REDACTED_MARKER}");
        let masked_asia = format!("ASIA{REDACTED_MARKER}");
        let masked_bearer = format!("Bearer {REDACTED_MARKER}");
        let masked_sk = format!("sk-{REDACTED_MARKER}");
        let masked_ghp = format!("ghp_{REDACTED_MARKER}");
        let masked_xoxb = format!("xoxb-{REDACTED_MARKER}");
        let masked_assign = format!("password={REDACTED_MARKER}");
        let masked_assign_dq = format!("\"password\"=\"{REDACTED_MARKER}\"");
        let masked_assign_sq = format!("'password'='{REDACTED_MARKER}'");

        for sep in [" ", ",", ";", "\n"] {
            assert_eq!(
                redact_text(&format!("{akia_a}{sep}{akia_b}")),
                format!("{masked_akia}{sep}{masked_akia}"),
                "AKIA sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{asia_a}{sep}{asia_b}")),
                format!("{masked_asia}{sep}{masked_asia}"),
                "ASIA sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{bearer_a}{sep}{bearer_b}")),
                format!("{masked_bearer}{sep}{masked_bearer}"),
                "Bearer sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{sk_a}{sep}{sk_b}")),
                format!("{masked_sk}{sep}{masked_sk}"),
                "sk- sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{ghp_a}{sep}{ghp_b}")),
                format!("{masked_ghp}{sep}{masked_ghp}"),
                "ghp_ sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{xoxb_a}{sep}{xoxb_b}")),
                format!("{masked_xoxb}{sep}{masked_xoxb}"),
                "xoxb- sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{assign_a}{sep}{assign_b}")),
                format!("{masked_assign}{sep}{masked_assign}"),
                "assignment unquoted sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{assign_dq_a}{sep}{assign_dq_b}")),
                format!("{masked_assign_dq}{sep}{masked_assign_dq}"),
                "assignment double-quoted sep={sep:?}"
            );
            assert_eq!(
                redact_text(&format!("{assign_sq_a}{sep}{assign_sq_b}")),
                format!("{masked_assign_sq}{sep}{masked_assign_sq}"),
                "assignment single-quoted sep={sep:?}"
            );
        }

        // No separator: AWS keys form one alnum word and must not match,
        // matching fancy-regex lookaround. Prefix/Bearer/unquoted
        // assignment greedily consume the second token as part of the
        // first value. Quoted assignments have explicit delimiters, so
        // both still mask.
        assert_eq!(
            redact_text(&format!("{akia_a}{akia_b}")),
            format!("{akia_a}{akia_b}")
        );
        assert_eq!(
            redact_text(&format!("{asia_a}{asia_b}")),
            format!("{asia_a}{asia_b}")
        );
        assert_eq!(redact_text(&format!("{sk_a}{sk_b}")), masked_sk);
        assert_eq!(redact_text(&format!("{ghp_a}{ghp_b}")), masked_ghp);
        assert_eq!(redact_text(&format!("{xoxb_a}{xoxb_b}")), masked_xoxb);
        assert_eq!(
            redact_text(&format!("{bearer_a}{bearer_b}")),
            format!("{masked_bearer} tok-bbbb-2222")
        );
        assert_eq!(
            redact_text(&format!("{assign_a}{assign_b}")),
            masked_assign.as_str()
        );
        assert_eq!(
            redact_text(&format!("{assign_dq_a}{assign_dq_b}")),
            format!("{masked_assign_dq}{masked_assign_dq}")
        );
        assert_eq!(
            redact_text(&format!("{assign_sq_a}{assign_sq_b}")),
            format!("{masked_assign_sq}{masked_assign_sq}")
        );

        // Embedded in a longer alnum/ident word: same negative as
        // fancy-regex lookbehind / lookahead.
        assert_eq!(redact_text(&format!("xx{akia_a}")), format!("xx{akia_a}"));
        assert_eq!(redact_text(&format!("{akia_a}xx")), format!("{akia_a}xx"));
        assert_eq!(redact_text(&format!("xx{asia_a}")), format!("xx{asia_a}"));
        assert_eq!(redact_text(&format!("{asia_b}xx")), format!("{asia_b}xx"));
        assert_eq!(redact_text(&format!("xx{sk_a}")), format!("xx{sk_a}"));
        assert_eq!(redact_text(&format!("xx{ghp_a}")), format!("xx{ghp_a}"));
        assert_eq!(redact_text(&format!("xx{xoxb_a}")), format!("xx{xoxb_a}"));
        assert_eq!(
            redact_text(&format!("xx{bearer_a}")),
            format!("xx{bearer_a}")
        );
        assert_eq!(
            redact_text(&format!("xx{assign_a}")),
            format!("xx{assign_a}")
        );
    }

    /// Card `20261123-b-7f6462`: `fancy-regex` `replace_all` panicked on
    /// this corpus (prefix / aws / bearer lookbehinds exceeded the
    /// 1_000_000 backtrack cap at ~832 KiB). After the linear rewrite
    /// the same input returns, and neither planted secret leaks.
    #[test]
    fn large_adversarial_input_masks_planted_secrets_without_panicking() {
        let block = concat!(
            "Role:        Builder\n",
            "Account:     grok\n",
            "Repo:        /tmp/repo\n",
            "let foo = bar;\n",
            "fn render() { let x = 1; }\n",
        );
        let mut text = block.repeat(8_000);
        text.push_str("password=planted-secret-value-abcdef\n");
        text.push_str("sk-plantedtoken1234567890\n");
        text.push_str("ordinary_field=keep-me\n");

        let redacted = redact_text(&text);
        assert!(
            !redacted.contains("planted-secret-value-abcdef"),
            "assignment secret leaked"
        );
        assert!(
            !redacted.contains("plantedtoken1234567890"),
            "prefix secret leaked"
        );
        assert!(redacted.contains("ordinary_field=keep-me"));
        assert!(redacted.contains(&format!("password={REDACTED_MARKER}")));
        assert!(redacted.contains(&format!("sk-{REDACTED_MARKER}")));
        assert!(redacted.contains("let foo = bar;"));
        assert_eq!(redact_text(&redacted), redacted);
    }
}
