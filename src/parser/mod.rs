//! Auto-detecting multi-format parser and multi-line stack folding.
//!
//! Each line is classified as JSON (including pino/bunyan numeric levels and
//! journald), logfmt, an nginx/apache access line, or plain text. Continuation
//! lines that belong to a traceback are folded into the parent event. ANSI
//! sequences are stripped for indexing; the raw bytes stay in the source buffer
//! for display.

mod access;
mod ansi;
mod jsonlog;
mod logfmt;

use crate::timeutil::leading_timestamp;
use crate::types::{FacetValue, Level, Origin};
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use memchr::memchr;
use std::sync::OnceLock;

pub use ansi::strip_ansi;

/// Maximum number of lines reassembled into one pretty-printed JSON object.
pub const MAX_MULTILINE_JSON_LINES: usize = 256;
/// Strictly below `Engine::chunk_end`'s 256 KiB chunk window so an incomplete
/// JSON object cannot stall chunked ingest.
const MAX_MULTILINE_JSON_BYTES: usize = 128 * 1024;

/// One folded event, described by a byte range in the source buffer.
#[derive(Debug, Clone)]
pub struct RawGroup {
    pub offset: u64,
    pub len: u32,
    pub line: u32,
    pub span_lines: u16,
    pub first: String,
    pub rest: String,
}

#[derive(Debug, Clone)]
pub struct ParsedEvent {
    pub level: Level,
    pub ts_ns: i64,
    pub message: String,
    pub facets: Vec<(String, FacetValue)>,
    pub format: &'static str,
}

struct LineRef {
    offset: u64,
    len: u32,
    line_no: u32,
    stripped: String,
}

/// Split `data` (an unindexed suffix starting at `base_offset`) into folded events.
///
/// When `streaming` is set, a trailing partial line and an unfinished stack are
/// left unconsumed so a later chunk can complete them. The returned offset is
/// the absolute byte position up to which events were committed.
pub fn extract_groups(data: &[u8], base_offset: u64, streaming: bool) -> (Vec<RawGroup>, u64) {
    if data.is_empty() {
        return (Vec::new(), base_offset);
    }
    let lines = split_lines(data, base_offset);
    if lines.is_empty() {
        return (Vec::new(), base_offset + data.len() as u64);
    }
    let partial = streaming && !data.ends_with(b"\n");
    let usable = if partial && !lines.is_empty() {
        lines.len() - 1
    } else {
        lines.len()
    };
    if usable == 0 {
        return (Vec::new(), base_offset);
    }
    let mut ranges = fold_ranges(&lines[..usable], streaming);
    if streaming {
        if let Some(last) = ranges.last().copied() {
            if !last.2 && group_is_open(&lines[last.0..last.1]) {
                ranges.pop();
            }
        }
    }
    if ranges.is_empty() {
        return (Vec::new(), base_offset);
    }
    let groups = ranges
        .into_iter()
        .map(|(start, end, _)| make_group(&lines[start..end]))
        .collect::<Vec<_>>();
    let last = groups.last().expect("ranges non-empty");
    let new_off = last.offset + u64::from(last.len);
    (groups, new_off)
}

fn make_group(lines: &[LineRef]) -> RawGroup {
    let first = &lines[0];
    let last = lines.last().expect("group has a line");
    let end_off = last.offset + u64::from(last.len);
    let mut rest = String::new();
    for line in lines.iter().skip(1) {
        if !rest.is_empty() {
            rest.push('\n');
        }
        rest.push_str(line.stripped.trim_end_matches(['\r', '\n']));
    }
    let span = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    RawGroup {
        offset: first.offset,
        len: u32::try_from(end_off - first.offset).unwrap_or(u32::MAX),
        line: first.line_no,
        span_lines: span,
        first: first.stripped.trim_end_matches(['\r', '\n']).to_string(),
        rest,
    }
}

fn split_lines(data: &[u8], base_offset: u64) -> Vec<LineRef> {
    let mut out = Vec::new();
    let mut start = 0usize;
    // Line numbers are 1-based within this suffix. The engine adds the count of
    // newlines before the suffix to make them absolute.
    let mut line_no = 1u32;
    while start <= data.len() {
        if start == data.len() {
            break;
        }
        let rel = memchr(b'\n', &data[start..]);
        let (end, next) = if let Some(rel) = rel {
            (start + rel + 1, start + rel + 1)
        } else {
            (data.len(), data.len() + 1)
        };
        let raw = &data[start..end.min(data.len())];
        let text_end = if raw.last() == Some(&b'\n') {
            raw.len() - 1
        } else {
            raw.len()
        };
        let text_end = if text_end > 0 && raw[text_end - 1] == b'\r' {
            text_end - 1
        } else {
            text_end
        };
        let text = String::from_utf8_lossy(&raw[..text_end]);
        let stripped = if memchr(0x1b, raw).is_some() {
            strip_ansi(&text)
        } else {
            text.into_owned()
        };
        out.push(LineRef {
            offset: base_offset + start as u64,
            len: (end - start) as u32,
            line_no,
            stripped,
        });
        line_no = line_no.saturating_add(1);
        if next > data.len() {
            break;
        }
        start = next;
    }
    out
}

/// Fold pretty-printed JSON objects and stack continuations.
/// Returns `(start, end, is_complete_json)` half-open ranges into `lines`.
fn fold_ranges(lines: &[LineRef], streaming: bool) -> Vec<(usize, usize, bool)> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].stripped.trim().is_empty()
            || lines[i].stripped.starts_with("@@@LOGFOG-STREAM ")
            || lines[i].stripped.starts_with("@@@LOGFOG-FILE ")
        {
            i += 1;
            continue;
        }
        match try_fold_multiline_json(lines, i, streaming) {
            JsonFoldOutcome::Complete(end) => {
                groups.push((i, end, true));
                i = end;
                continue;
            }
            JsonFoldOutcome::HoldOpen => break,
            JsonFoldOutcome::NotJson => {}
        }
        let start = i;
        let mut stack = StackFold::from_line(&lines[i].stripped);
        i += 1;
        while i < lines.len() {
            if !stack.absorb(&lines[i].stripped) {
                break;
            }
            i += 1;
            if stack.finished {
                break;
            }
        }
        groups.push((start, i, false));
    }
    groups
}

#[derive(Default)]
struct JsonBraceScanner {
    depth: i32,
    in_string: bool,
    escape: bool,
    saw_open: bool,
    closed: bool,
    invalid: bool,
}

impl JsonBraceScanner {
    fn feed_line(&mut self, line: &str) {
        if self.invalid {
            return;
        }
        for &b in line.as_bytes() {
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            if self.closed {
                if !b.is_ascii_whitespace() {
                    self.invalid = true;
                    return;
                }
                continue;
            }
            match b {
                b'"' => self.in_string = true,
                b'{' => {
                    self.saw_open = true;
                    self.depth += 1;
                }
                b'}' => {
                    self.depth -= 1;
                    if self.depth < 0 {
                        self.invalid = true;
                        return;
                    }
                    if self.depth == 0 {
                        self.closed = true;
                    }
                }
                _ => {}
            }
        }
        // RFC 8259 forbids raw unescaped newlines inside JSON strings.
        if self.in_string {
            self.invalid = true;
        }
    }
}

fn starts_multiline_json_candidate(body: &str) -> Option<JsonBraceScanner> {
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let after_brace = trimmed[1..].trim_start_matches(|c: char| c.is_ascii_whitespace());
    if let Some(&next) = after_brace.as_bytes().first() {
        if next != b'"' {
            return None;
        }
    }
    let mut scanner = JsonBraceScanner::default();
    scanner.feed_line(trimmed);
    if !scanner.invalid && scanner.saw_open && scanner.depth > 0 {
        Some(scanner)
    } else {
        None
    }
}

enum JsonFoldOutcome {
    Complete(usize),
    HoldOpen,
    NotJson,
}

fn try_fold_multiline_json(lines: &[LineRef], start: usize, streaming: bool) -> JsonFoldOutcome {
    let (compose_svc, first_body) = match split_compose_preserve_indent(&lines[start].stripped) {
        Some((svc, body)) => (Some(svc), body),
        None => (None, lines[start].stripped.as_str()),
    };
    let Some(mut scanner) = starts_multiline_json_candidate(first_body) else {
        return JsonFoldOutcome::NotJson;
    };
    let mut buf = String::from(first_body.trim());
    let mut total_bytes = first_body.len();
    let mut j = start + 1;
    while j < lines.len() && j - start < MAX_MULTILINE_JSON_LINES {
        let raw = &lines[j].stripped;
        if raw.starts_with("@@@LOGFOG-STREAM ") || raw.starts_with("@@@LOGFOG-FILE ") {
            return JsonFoldOutcome::NotJson;
        }
        let body = match (compose_svc, split_compose_preserve_indent(raw)) {
            (Some(expected), Some((svc, b))) if svc == expected => b,
            (Some(_), _) => return JsonFoldOutcome::NotJson,
            (None, Some(_)) => return JsonFoldOutcome::NotJson,
            (None, None) => raw.as_str(),
        };
        total_bytes = total_bytes.saturating_add(body.len() + 1);
        if total_bytes > MAX_MULTILINE_JSON_BYTES {
            return JsonFoldOutcome::NotJson;
        }
        scanner.feed_line(body);
        if scanner.invalid {
            return JsonFoldOutcome::NotJson;
        }
        buf.push('\n');
        buf.push_str(body);
        if scanner.closed && scanner.depth == 0 {
            return if serde_json::from_str::<serde::de::IgnoredAny>(buf.trim()).is_ok() {
                JsonFoldOutcome::Complete(j + 1)
            } else {
                JsonFoldOutcome::NotJson
            };
        }
        j += 1;
    }
    if streaming
        && (lines.len() - start) < MAX_MULTILINE_JSON_LINES
        && total_bytes <= MAX_MULTILINE_JSON_BYTES
    {
        JsonFoldOutcome::HoldOpen
    } else {
        JsonFoldOutcome::NotJson
    }
}

/// Returns `true` if `text` (after optional ANSI and Docker Compose prefix
/// stripping) parses as a complete JSON object.
pub fn is_multiline_json_text(text: &str) -> bool {
    let stripped = if text.as_bytes().contains(&0x1b) {
        std::borrow::Cow::Owned(strip_ansi(text))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let mut lines = stripped.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    let body = if let Some((svc, first_body)) = split_compose_preserve_indent(first) {
        let mut out = String::from(first_body);
        for l in lines {
            out.push('\n');
            match split_compose_preserve_indent(l) {
                Some((s, b)) if s == svc => out.push_str(b),
                _ => out.push_str(l),
            }
        }
        std::borrow::Cow::Owned(out)
    } else {
        stripped
    };
    let trimmed = body.trim();
    trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
}

struct StackFold {
    active: bool,
    saw_frame: bool,
    soft_left: u8,
    finished: bool,
    /// Python tracebacks end at `RuntimeError: ...`. Other stacks must not
    /// swallow a following `Error: ...` line from Node.
    python: bool,
    /// Docker Compose service prefix if the opening line carried one.
    compose_svc: Option<String>,
}

impl StackFold {
    fn from_line(raw_line: &str) -> Self {
        let (compose_svc, line) = match split_compose_preserve_indent(raw_line) {
            Some((svc, body)) => (Some(svc.to_string()), body),
            None => (None, raw_line),
        };
        let head = head_slice(line, 256);
        Self {
            active: is_stack_header(line),
            saw_frame: false,
            soft_left: 4,
            finished: false,
            python: head.contains("Traceback"),
            compose_svc,
        }
    }

    fn absorb(&mut self, raw_line: &str) -> bool {
        let line = match (&self.compose_svc, split_compose_preserve_indent(raw_line)) {
            (Some(expected), Some((svc, body))) if svc == expected => body,
            (Some(_), _) => return false,
            (None, Some(_)) => return false,
            (None, None) => raw_line,
        };
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            return self.active;
        }
        if head_slice(trimmed, 256).contains("Traceback") {
            self.python = true;
        }
        if is_stack_header(line) {
            // A traceback continues the log line above it. A panic or a
            // goroutine header starts its own event unless a stack is already open.
            let continues_log = trimmed.starts_with("Traceback")
                || trimmed.starts_with("stack backtrace:")
                || trimmed.starts_with("Stack trace:");
            if self.active || continues_log {
                self.active = true;
                return true;
            }
            return false;
        }
        if is_hard_continuation(line) {
            self.active = true;
            if trimmed.starts_with("File \"") || trimmed.starts_with("File '") {
                self.python = true;
            }
            self.saw_frame = true;
            return true;
        }
        if self.active && self.python && is_python_exception_line(line) {
            self.finished = true;
            return true;
        }
        if self.active && (line.starts_with(' ') || line.starts_with('\t')) {
            self.saw_frame = true;
            return true;
        }
        if self.active && !self.saw_frame && self.soft_left > 0 && !is_fresh_event(line) {
            self.soft_left -= 1;
            return true;
        }
        false
    }
}

fn unwrap_compose_body(line: &str) -> &str {
    split_compose_preserve_indent(line)
        .map(|(_, body)| body)
        .unwrap_or(line)
}

fn group_is_open(lines: &[LineRef]) -> bool {
    let Some(last) = lines.last() else {
        return false;
    };
    let last_body = unwrap_compose_body(&last.stripped);
    let text = last_body.trim();
    if text.is_empty() {
        return false;
    }
    if is_stack_header(text) || is_hard_continuation(last_body) {
        return true;
    }
    // `Error: ...` / `RuntimeError: ...` often gains frames on the next line.
    // Follow mode flushes the hold after a short quiet period.
    if is_python_exception_line(text) {
        return true;
    }
    if last_body.starts_with(' ') || last_body.starts_with('\t') {
        return true;
    }
    let saw_header = lines
        .iter()
        .any(|l| is_stack_header(unwrap_compose_body(&l.stripped)));
    let saw_end = lines
        .iter()
        .any(|l| is_python_exception_line(unwrap_compose_body(&l.stripped)));
    saw_header && !saw_end
}

fn is_fresh_event(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with('{') {
        return true;
    }
    if is_access_line(t) {
        return true;
    }
    if logfmt::is_full_logfmt(t) {
        return true;
    }
    if leading_timestamp(t).is_some() {
        return true;
    }
    // A level token only counts at the start. "explicit panic" is a panic
    // message, not a new ERROR/PANIC log line.
    level_token_at_start(t).is_some()
}

pub fn interpret(first: &str, rest: &str, origin: &Origin) -> ParsedEvent {
    let first = if first.as_bytes().contains(&0x1b) {
        strip_ansi(first)
    } else {
        first.to_string()
    };
    let rest = if rest.as_bytes().contains(&0x1b) {
        strip_ansi(rest)
    } else {
        rest.to_string()
    };
    let mut line = first;
    let mut compose: Option<String> = None;
    if let Some((svc, remainder)) = split_compose(&line) {
        compose = Some(svc.to_string());
        line = remainder.to_string();
    }
    let mut ts_hint = None;
    if origin.docker_timestamps {
        if let Some((ts, remainder)) = split_docker_ts(&line) {
            ts_hint = Some(ts);
            line = remainder.to_string();
        }
    }
    let rest_clean = if let Some(ref svc) = compose {
        rest.lines()
            .map(|l| match split_compose_preserve_indent(l) {
                Some((s, body)) if s == svc => body,
                _ => l,
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        rest
    };
    let mut parsed_multiline_json = false;
    let mut parsed = if !rest_clean.is_empty() && line.trim_start().starts_with('{') {
        let combined = format!("{line}\n{rest_clean}");
        if let Some(ev) = jsonlog::parse_json_line(combined.trim()) {
            parsed_multiline_json = true;
            ev
        } else {
            parse_one(&line)
        }
    } else {
        parse_one(&line)
    };
    if parsed.ts_ns == 0 {
        if let Some(ts) = ts_hint {
            parsed.ts_ns = ts;
        }
    }
    if let Some(svc) = compose {
        parsed
            .facets
            .push(("compose_service".into(), FacetValue::Str(svc.clone())));
        if !has_key(&parsed.facets, "service") {
            parsed.facets.push(("service".into(), FacetValue::Str(svc)));
        }
    }
    if !parsed_multiline_json {
        refine_stack_message(&mut parsed, &rest_clean);
        if parsed.level == Level::Unknown && failure_text(&line, &rest_clean) {
            parsed.level = Level::Error;
        }
    }
    apply_origin(&mut parsed, origin);
    parsed.message = crate::types::clip_str(&parsed.message, 4_000);
    parsed
}

fn parse_one(line: &str) -> ParsedEvent {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        if let Some(ev) = jsonlog::parse_json_line(trimmed) {
            return ev;
        }
    }
    if let Some(ev) = access::parse_access(trimmed) {
        return ev;
    }
    if let Some(ev) = logfmt::parse_logfmt_line(trimmed) {
        return ev;
    }
    parse_plain(trimmed)
}

fn parse_plain(line: &str) -> ParsedEvent {
    let (ts_ns, consumed) = match leading_timestamp(line) {
        Some((ns, n)) => (ns, n),
        None => (0, 0),
    };
    let body = line.get(consumed..).unwrap_or(line);
    let level = level_word(line, 64).unwrap_or(Level::Unknown);
    let message = strip_level_token(body);
    let mut facets = logfmt::inline_pairs(line);
    // A leading level word is not a facet; inline pairs still are.
    facets.retain(|(k, _)| !k.eq_ignore_ascii_case("level"));
    ParsedEvent {
        level,
        ts_ns,
        message: {
            let m = message.trim();
            if m.is_empty() {
                line.to_string()
            } else {
                m.to_string()
            }
        },
        facets,
        format: "text",
    }
}

fn strip_level_token(body: &str) -> String {
    let t = body.trim_start();
    if let Some((level, len)) = level_token_at_start(t) {
        let _ = level;
        let rest = t[len..].trim_start();
        let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
        return rest.to_string();
    }
    // [ERROR] or <INFO>
    let bytes = t.as_bytes();
    if bytes.first() == Some(&b'[') || bytes.first() == Some(&b'<') {
        if let Some(end) = t.find([']', '>']) {
            let inside = &t[1..end];
            if Level::parse_name(inside).is_some() {
                return t[end + 1..].trim_start().to_string();
            }
        }
    }
    t.to_string()
}

fn level_token_at_start(t: &str) -> Option<(Level, usize)> {
    let bytes = t.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let word = &t[..i];
    let level = Level::parse_name(word)?;
    // Require a boundary so "information" can match fully via parse_name,
    // but "errors" does not become error.
    let boundary = bytes.get(i).is_none_or(|c| !c.is_ascii_alphanumeric());
    if !boundary {
        return None;
    }
    Some((level, i))
}

fn refine_stack_message(parsed: &mut ParsedEvent, rest: &str) {
    if rest.is_empty() {
        return;
    }
    let head = parsed.message.trim().to_string();
    let replace = head.starts_with("Traceback (most recent call last)")
        || head.starts_with("stack backtrace:")
        || head.starts_with("panic:");
    if let Some(line) = exception_summary(rest).filter(|_| replace) {
        parsed.message = line;
    }
    let panic_like = (head.starts_with("thread '") && head.contains(" panicked at"))
        || head.starts_with("panic:")
        || head.starts_with("Traceback");
    if panic_like && matches!(parsed.level, Level::Unknown | Level::Info) {
        parsed.level = Level::Error;
    }
}

fn exception_summary(rest: &str) -> Option<String> {
    let mut last_exc = None;
    for line in rest.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if is_python_exception_line(t) || t.starts_with("panic:") {
            last_exc = Some(t.to_string());
        }
    }
    if last_exc.is_some() {
        return last_exc;
    }
    rest.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !is_hard_continuation(l) && !is_stack_header(l))
        .map(str::to_string)
}

fn failure_text(first: &str, rest: &str) -> bool {
    is_stack_header(first)
        || is_stack_header(rest)
        || rest
            .lines()
            .any(|l| is_stack_header(l) || is_hard_continuation(l))
}

fn apply_origin(parsed: &mut ParsedEvent, origin: &Origin) {
    if !has_key(&parsed.facets, "source") {
        parsed
            .facets
            .push(("source".into(), FacetValue::Str(origin.name.clone())));
    } else if facet_str(parsed, "source") != Some(origin.name.as_str()) {
        if let Some(existing) = take_facet(parsed, "source") {
            parsed.facets.push(("log_source".into(), existing));
        }
        parsed
            .facets
            .push(("source".into(), FacetValue::Str(origin.name.clone())));
    }
    if !has_key(&parsed.facets, "host") {
        parsed
            .facets
            .push(("host".into(), FacetValue::Str(origin.host.clone())));
    }
    if !has_key(&parsed.facets, "service") && !origin.service.is_empty() {
        parsed
            .facets
            .push(("service".into(), FacetValue::Str(origin.service.clone())));
    }
    // Drop duplicate keys, keeping the last write (origin overrides above were pushes).
    dedup_facets(&mut parsed.facets);
}

fn dedup_facets(facets: &mut Vec<(String, FacetValue)>) {
    let mut seen = Vec::new();
    let mut out = Vec::with_capacity(facets.len());
    for (k, v) in facets.drain(..).rev() {
        if seen.iter().any(|s: &String| s == &k) {
            continue;
        }
        seen.push(k.clone());
        out.push((k, v));
    }
    out.reverse();
    *facets = out;
}

fn has_key(facets: &[(String, FacetValue)], key: &str) -> bool {
    facets.iter().any(|(k, _)| k == key)
}

fn facet_str<'a>(parsed: &'a ParsedEvent, key: &str) -> Option<&'a str> {
    parsed
        .facets
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| {
            if let FacetValue::Str(s) = v {
                Some(s.as_str())
            } else {
                None
            }
        })
}

fn take_facet(parsed: &mut ParsedEvent, key: &str) -> Option<FacetValue> {
    if let Some(pos) = parsed.facets.iter().position(|(k, _)| k == key) {
        Some(parsed.facets.remove(pos).1)
    } else {
        None
    }
}

/// Docker Compose prefix: `api_1 | message`. Requires a digit so ordinary
/// `WARN | note` lines are not treated as service names.
pub fn split_compose(line: &str) -> Option<(&str, &str)> {
    let (name, body) = split_compose_preserve_indent(line)?;
    let rest = body.trim_start();
    if rest.is_empty() {
        return None;
    }
    Some((name, rest))
}

/// Like `split_compose`, but peels only one separator space after `|` so
/// indented continuation lines keep their leading whitespace for stack folding.
pub fn split_compose_preserve_indent(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    // Service name is capped at 80 bytes plus optional surrounding spaces.
    let limit = bytes.len().min(96);
    let pipe = memchr(b'|', &bytes[..limit])?;
    if pipe == 0
        || !line
            .as_bytes()
            .get(pipe - 1)
            .is_some_and(|c| c.is_ascii_whitespace())
    {
        return None;
    }
    let name = line[..pipe].trim();
    if name.is_empty() || name.len() > 80 {
        return None;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return None;
    }
    if !name.chars().any(|c| c.is_ascii_digit()) || !name.chars().any(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let after = &line[pipe + 1..];
    let body = after.strip_prefix(' ').unwrap_or(after);
    Some((name, body))
}

pub fn split_docker_ts(line: &str) -> Option<(i64, &str)> {
    let bytes = line.as_bytes();
    if bytes.len() < 22 || bytes.get(4) != Some(&b'-') {
        return None;
    }
    let end = line.find(char::is_whitespace)?;
    let token = &line[..end];
    let ns = crate::timeutil::parse_time_str(token)?;
    let rest = line[end..].trim_start();
    if rest.is_empty() {
        return None;
    }
    Some((ns, rest))
}

fn is_access_line(line: &str) -> bool {
    access::parse_access(line).is_some()
}

fn head_slice(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn is_stack_header(s: &str) -> bool {
    let t = head_slice(s.trim_start(), 256);
    t.starts_with("Traceback (most recent call last)")
        || t.starts_with("stack backtrace:")
        || t.starts_with("Stack trace:")
        || t.starts_with("panic:")
        || t.starts_with("goroutine ")
        || (t.starts_with("thread '") && t.contains(" panicked at"))
        || t.contains("Exception in thread")
}

pub fn is_hard_continuation(s: &str) -> bool {
    let t = s.trim_start();
    if t.starts_with("at ") {
        return true;
    }
    if t.starts_with("...") && t.contains(" more") {
        return true;
    }
    if t.starts_with("Caused by:") || t.starts_with("Suppressed:") {
        return true;
    }
    if t.starts_with("File \"") || t.starts_with("File '") {
        return true;
    }
    if t.starts_with("created by ") || t.starts_with("goroutine ") {
        return true;
    }
    if t.starts_with("During handling of the above exception")
        || t.starts_with("The above exception was the direct cause")
    {
        return true;
    }
    if t.starts_with("note: ") && (t.contains("backtrace") || t.contains("omitted")) {
        return true;
    }
    if is_rust_frame(t) {
        return true;
    }
    if t.len() <= 512 && is_go_func_line(t.trim_end()) {
        return true;
    }
    let indented = s.starts_with([' ', '\t']);
    indented
        && (t.contains(".go:")
            || t.contains(".rs:")
            || t.contains(".java:")
            || t.contains(".py:")
            || t.contains(" +0x"))
}

fn is_rust_frame(t: &str) -> bool {
    let t = t.trim_start();
    let mut digits = 0usize;
    let bytes = t.as_bytes();
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    digits > 0 && bytes.get(digits) == Some(&b':') && bytes.get(digits + 1) == Some(&b' ')
}

fn is_go_func_line(t: &str) -> bool {
    if !t.ends_with(')') {
        return false;
    }
    let Some(open) = t.rfind('(') else {
        return false;
    };
    if open == 0 {
        return false;
    }
    let name = &t[..open];
    if !name.contains('.') {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '*' | '_' | '-'))
}

pub fn is_python_exception_line(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || s.starts_with(' ') || s.starts_with('\t') {
        return false;
    }
    let Some((head, _msg)) = t.split_once(':') else {
        return false;
    };
    if head.contains(' ') {
        return false;
    }
    // "ERROR:" / "WARN:" are log prefixes, not Python exceptions.
    if head.chars().all(|c| c.is_ascii_uppercase() || c == '_') && head.len() <= 12 {
        return false;
    }
    let base = head.rsplit('.').next().unwrap_or(head);
    base.ends_with("Error") || base.ends_with("Exception") || base == "Panic"
}

fn level_ac() -> &'static AhoCorasick {
    static AC: OnceLock<AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .match_kind(MatchKind::LeftmostLongest)
            .build([
                "trace",
                "debug",
                "information",
                "info",
                "warning",
                "warn",
                "error",
                "fatal",
                "critical",
                "panic",
            ])
            .expect("level automaton")
    })
}

fn level_word(line: &str, window: usize) -> Option<Level> {
    let slice = if line.len() > window {
        // Cut on a char boundary.
        let mut end = window.min(line.len());
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        &line[..end]
    } else {
        line
    };
    for mat in level_ac().find_iter(slice) {
        let start = mat.start();
        let end = mat.end();
        if !word_boundary(slice, start, end) {
            continue;
        }
        let word = &slice[start..end];
        if let Some(level) = Level::parse_name(word) {
            return Some(level);
        }
    }
    None
}

fn word_boundary(s: &str, start: usize, end: usize) -> bool {
    let b = s.as_bytes();
    let before = start == 0 || !b[start - 1].is_ascii_alphanumeric();
    let after = end >= b.len() || !b[end].is_ascii_alphanumeric();
    before && after
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Origin {
        Origin::file("fixture.log")
    }

    #[test]
    fn folds_python_rust_and_node() {
        let raw = "\
ERROR something broke in the handler
Traceback (most recent call last):
  File \"app.py\", line 10, in <module>
    main()
RuntimeError: boom
thread 'worker' panicked at src/main.rs:42:5:
explicit panic
stack backtrace:
   0: rust_begin_unwind
             at /rustc/library/std/src/panicking.rs:1:1
Error: connection reset
    at Socket.emit (node:net:123:1)
    at TCP.<anonymous> (node:net:456:7)
INFO next line
";
        let (groups, off) = extract_groups(raw.as_bytes(), 0, false);
        assert_eq!(off, raw.len() as u64);
        assert_eq!(groups.len(), 4, "groups: {groups:?}");
        assert!(groups[0].rest.contains("RuntimeError: boom"));
        assert!(groups[0].rest.contains("File \"app.py\""));
        assert!(groups[1].first.contains("panicked at"));
        assert!(groups[1].rest.contains("rust_begin_unwind"));
        assert!(groups[2].rest.contains("Socket.emit"));
        assert!(groups[3].first.starts_with("INFO"));
    }

    #[test]
    fn pino_numeric_levels() {
        for (n, level) in [
            (10, Level::Trace),
            (20, Level::Debug),
            (30, Level::Info),
            (40, Level::Warn),
            (50, Level::Error),
            (60, Level::Fatal),
        ] {
            let line = format!(r#"{{"level":{n},"msg":"m","service":"api"}}"#);
            let ev = interpret(&line, "", &origin());
            assert_eq!(ev.level, level, "pino {n}");
            assert_eq!(ev.message, "m");
        }
    }

    #[test]
    fn truncates_multibyte_text_on_a_char_boundary() {
        // U+4F60 is 3 bytes, so a 4000-byte cut falls inside a character.
        let mut msg = "你".repeat(2_000);
        msg.push_str(" tail");
        let line = format!(
            r#"{{"level":"error","msg":{}}}"#,
            serde_json::to_string(&msg).unwrap()
        );
        let ev = interpret(&line, "", &origin());
        assert!(ev.message.len() <= 4_000);
        assert!(ev.message.is_char_boundary(ev.message.len()));
        assert!(ev.message.starts_with('你'));
    }

    #[test]
    fn ansi_is_stripped_for_the_message() {
        let line = "\u{1b}[31mERROR\u{1b}[0m colored failure code=E42";
        let ev = interpret(line, "", &origin());
        assert_eq!(ev.level, Level::Error);
        assert!(ev.message.contains("colored failure"));
        assert!(!ev.message.contains('\u{1b}'));
    }

    #[test]
    fn folds_compose_prefixed_stacks_per_service() {
        let raw = "\
api_1 | ERROR handler broke
api_1 | Traceback (most recent call last):
api_1 |   File \"app.py\", line 10, in <module>
api_1 |     main()
api_1 | RuntimeError: boom
billing_1 | INFO unrelated service line
";
        let (groups, off) = extract_groups(raw.as_bytes(), 0, false);
        assert_eq!(off, raw.len() as u64);
        assert_eq!(groups.len(), 2, "groups: {groups:?}");
        assert_eq!(groups[0].span_lines, 5);
        assert!(groups[0].rest.contains("RuntimeError: boom"));
        assert!(groups[1].first.starts_with("billing_1 |"));
        let ev = interpret(&groups[0].first, &groups[0].rest, &origin());
        assert_eq!(ev.level, Level::Error);
        assert!(ev
            .facets
            .iter()
            .any(|(k, v)| k == "service" && v.display() == "api_1"));
    }

    #[test]
    fn reassembles_pretty_json_with_nested_objects_and_braces_in_strings() {
        let raw = "\
  {
    \"level\": \"info\",
    \"msg\": \"payload {not: a close} \\\"}\\nstill string\\\"\",
    \"nested\": {
      \"items\": [1, 2, {\"k\": \"v\"}]
    }
  }
INFO after json
";
        let (groups, off) = extract_groups(raw.as_bytes(), 0, false);
        assert_eq!(off, raw.len() as u64);
        assert_eq!(groups.len(), 2, "groups: {groups:?}");
        assert_eq!(groups[0].span_lines, 7);
        let ev = interpret(&groups[0].first, &groups[0].rest, &origin());
        assert_eq!(ev.format, "json");
        assert_eq!(ev.level, Level::Info);
        assert!(ev.message.starts_with("payload {not: a close}"));
        assert_eq!(groups[1].first, "INFO after json");
    }

    #[test]
    fn multiline_json_respects_line_cap_and_falls_back_on_malformed_or_unclosed() {
        // Exceed MAX_MULTILINE_JSON_LINES -> falls back to line-by-line with zero dropped lines.
        let mut too_long = String::from("{\n");
        for i in 0..MAX_MULTILINE_JSON_LINES + 5 {
            too_long.push_str(&format!("  \"k{i}\": {i},\n"));
        }
        too_long.push_str("  \"last\": true\n}\n");
        let (groups, off) = extract_groups(too_long.as_bytes(), 0, false);
        assert_eq!(off, too_long.len() as u64);
        assert!(
            groups.len() > 1,
            "expected fallback when exceeding line cap, got {} group",
            groups.len()
        );
        let total_lines: usize = groups.iter().map(|g| g.span_lines as usize).sum();
        assert_eq!(total_lines, MAX_MULTILINE_JSON_LINES + 8);

        // Unclosed `{` at EOF (streaming=false) falls back cleanly.
        let unclosed = "{\n  \"a\": 1\n";
        let (groups, off) = extract_groups(unclosed.as_bytes(), 0, false);
        assert_eq!(off, unclosed.len() as u64);
        assert_eq!(groups.len(), 2);

        // Malformed JSON between braces falls back cleanly.
        let malformed = "{\n  not valid json\n}\nINFO ok\n";
        let (groups, off) = extract_groups(malformed.as_bytes(), 0, false);
        assert_eq!(off, malformed.len() as u64);
        assert_eq!(groups.len(), 4);
    }

    #[test]
    fn multiline_json_holds_open_while_streaming_and_completes_on_close() {
        let part1 = "{\n  \"level\": \"warn\",\n";
        let (groups, off) = extract_groups(part1.as_bytes(), 0, true);
        assert!(groups.is_empty(), "expected hold while unclosed");
        assert_eq!(off, 0);

        let full = "{\n  \"level\": \"warn\",\n  \"msg\": \"done\"\n  }\n";
        let (groups, off) = extract_groups(full.as_bytes(), 0, true);
        assert_eq!(off, full.len() as u64);
        assert_eq!(groups.len(), 1);
        let ev = interpret(&groups[0].first, &groups[0].rest, &origin());
        assert_eq!(ev.level, Level::Warn);
        assert_eq!(ev.message, "done");
    }

    #[test]
    fn reassembles_compose_prefixed_pretty_json() {
        let raw = "\
api_1 | {
api_1 |   \"level\": \"error\",
api_1 |   \"msg\": \"compose boom\"
api_1 | }
worker_1 | INFO other
";
        let (groups, off) = extract_groups(raw.as_bytes(), 0, false);
        assert_eq!(off, raw.len() as u64);
        assert_eq!(groups.len(), 2, "groups: {groups:?}");
        assert_eq!(groups[0].span_lines, 4);
        let ev = interpret(&groups[0].first, &groups[0].rest, &origin());
        assert_eq!(ev.format, "json");
        assert_eq!(ev.level, Level::Error);
        assert_eq!(ev.message, "compose boom");
        assert!(ev
            .facets
            .iter()
            .any(|(k, v)| k == "service" && v.display() == "api_1"));
    }
}
