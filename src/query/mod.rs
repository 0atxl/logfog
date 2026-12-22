//! Query language.
//!
//! ```text
//! (level:error OR status:>=500) service:api -service:healthcheck "timeout" /disk/ since:1h
//! ```
//!
//! Boolean operators `OR`/`||`, `AND`/`&&`, and `NOT` (plus `-(...)`) must be
//! uppercase; lowercase words remain literal substring terms. Precedence from
//! lowest to highest is `OR` < `AND` (explicit or implicit juxtaposition) < `NOT` < `(...)`.
//!
//! Relative durations (`since:1h`, `until:5m`) are measured from the anchor
//! timestamp supplied by the engine: wall-clock time for live sources (`stdin`,
//! `run`/`--attach`, `--follow`), and the newest event timestamp for static files.

pub mod plan;

use crate::timeutil::parse_time_str;
use crate::types::{Level, NumOp};
use anyhow::{anyhow, Result};
use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmp {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

impl Cmp {
    fn from_prefix(value: &str) -> (Self, &str) {
        if let Some(rest) = value.strip_prefix(">=") {
            (Self::Gte, rest)
        } else if let Some(rest) = value.strip_prefix("<=") {
            (Self::Lte, rest)
        } else if let Some(rest) = value.strip_prefix('>') {
            (Self::Gt, rest)
        } else if let Some(rest) = value.strip_prefix('<') {
            (Self::Lt, rest)
        } else {
            (Self::Eq, value)
        }
    }
}

#[derive(Debug)]
pub enum FieldOp {
    Eq(String),
    Num(NumOp, f64),
    Range(f64, f64),
}

#[derive(Debug)]
pub enum Pred {
    Level { cmp: Cmp, level: Level, neg: bool },
    Field { key: String, op: FieldOp, neg: bool },
    Text { needle: String, neg: bool },
    Regex { re: Regex, neg: bool },
    Template { id: u32, neg: bool },
    TimeGte(i64),
    TimeLte(i64),
}

const MAX_PARSE_DEPTH: usize = 64;

#[derive(Debug)]
pub enum Expr {
    Pred(Pred),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
}

#[derive(Debug)]
pub struct Query {
    pub expr: Option<Expr>,
}

impl Query {
    pub fn is_empty(&self) -> bool {
        self.expr.is_none()
    }

    pub fn from_pred(pred: Pred) -> Self {
        Self {
            expr: Some(Expr::Pred(pred)),
        }
    }
}

pub fn parse(input: &str, newest_ns: i64) -> Result<Query> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Ok(Query { expr: None });
    }
    let mut parser = Parser {
        tokens: tokens.into_iter().map(Some).collect(),
        pos: 0,
        depth: 0,
        newest_ns,
    };
    let expr = parser.parse_or()?;
    if let Some(tok) = parser.peek() {
        return Err(match tok {
            Tok::RParen => anyhow!("unexpected ')'"),
            Tok::Or => anyhow!("unexpected OR"),
            Tok::And => anyhow!("unexpected AND"),
            _ => anyhow!("unexpected token in query"),
        });
    }
    Ok(Query { expr: Some(expr) })
}

struct Parser {
    tokens: Vec<Option<Tok>>,
    pos: usize,
    depth: usize,
    newest_ns: i64,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos).and_then(|t| t.as_ref())
    }

    fn take_next(&mut self) -> Option<Tok> {
        let tok = self.tokens.get_mut(self.pos)?.take();
        self.pos += 1;
        tok
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut items = vec![self.parse_and()?];
        while matches!(self.peek(), Some(Tok::Or)) {
            self.pos += 1;
            if self.peek().is_none() {
                return Err(anyhow!("expected expression after OR"));
            }
            items.push(self.parse_and()?);
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Expr::Or(items))
        }
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut items = vec![self.parse_unary()?];
        loop {
            match self.peek() {
                Some(Tok::And) => {
                    self.pos += 1;
                    if self.peek().is_none() {
                        return Err(anyhow!("expected expression after AND"));
                    }
                    items.push(self.parse_unary()?);
                }
                Some(Tok::Not | Tok::LParen | Tok::Atom { .. }) => {
                    items.push(self.parse_unary()?);
                }
                _ => break,
            }
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Expr::And(items))
        }
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        match self.peek() {
            Some(Tok::Not) => {
                self.pos += 1;
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(anyhow!("query nesting too deep (max {MAX_PARSE_DEPTH})"));
                }
                if self.peek().is_none() {
                    return Err(anyhow!("expected expression after NOT"));
                }
                let inner = self.parse_unary()?;
                self.depth -= 1;
                Ok(Expr::Not(Box::new(inner)))
            }
            Some(Tok::LParen) => {
                self.pos += 1;
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(anyhow!("query nesting too deep (max {MAX_PARSE_DEPTH})"));
                }
                if matches!(self.peek(), Some(Tok::RParen)) {
                    return Err(anyhow!("empty parentheses ()"));
                }
                let inner = self.parse_or()?;
                match self.peek() {
                    Some(Tok::RParen) => {
                        self.pos += 1;
                        self.depth -= 1;
                        Ok(inner)
                    }
                    _ => Err(anyhow!("unclosed '('")),
                }
            }
            Some(Tok::Atom { .. }) => match self.take_next() {
                Some(Tok::Atom { neg, kind }) => expr_from(neg, kind, self.newest_ns),
                _ => unreachable!(),
            },
            Some(Tok::RParen) => Err(anyhow!("unexpected ')'")),
            Some(Tok::Or) => Err(anyhow!("unexpected OR")),
            Some(Tok::And) => Err(anyhow!("unexpected AND")),
            None => Err(anyhow!("expected expression")),
        }
    }
}

enum Tok {
    LParen,
    RParen,
    Or,
    And,
    Not,
    Atom { neg: bool, kind: AtomKind },
}

enum AtomKind {
    Quoted(String),
    Regex { pat: String, flags: String },
    Bare(String),
}

fn expr_from(neg: bool, kind: AtomKind, newest_ns: i64) -> Result<Expr> {
    let pred = match kind {
        AtomKind::Quoted(s) => Pred::Text { needle: s, neg },
        AtomKind::Regex { pat, flags } => {
            let mut builder = regex::RegexBuilder::new(&pat);
            if flags.contains('i') {
                builder.case_insensitive(true);
            }
            let re = builder
                .build()
                .map_err(|e| anyhow!("bad regex /{pat}/: {e}"))?;
            Pred::Regex { re, neg }
        }
        AtomKind::Bare(s) => bare_pred(&s, neg, newest_ns)?,
    };
    if neg && matches!(pred, Pred::TimeGte(_) | Pred::TimeLte(_)) {
        Ok(Expr::Not(Box::new(Expr::Pred(pred))))
    } else {
        Ok(Expr::Pred(pred))
    }
}

fn bare_pred(s: &str, neg: bool, newest_ns: i64) -> Result<Pred> {
    let Some((key, value)) = split_field(s) else {
        return Ok(Pred::Text {
            needle: s.to_string(),
            neg,
        });
    };
    let key_l = key.to_ascii_lowercase();
    if key_l == "since" || key_l == "from" {
        let ns = bound(value, newest_ns)?;
        return Ok(Pred::TimeGte(ns));
    }
    if key_l == "until" || key_l == "to" {
        let ns = bound(value, newest_ns)?;
        return Ok(Pred::TimeLte(ns));
    }
    if key_l == "level" || key_l == "severity" {
        let (cmp, name) = Cmp::from_prefix(value);
        let level = Level::parse_name(name).ok_or_else(|| anyhow!("unknown level `{name}`"))?;
        return Ok(Pred::Level { cmp, level, neg });
    }
    if key_l == "template" {
        let id: u32 = value
            .parse()
            .map_err(|_| anyhow!("template id must be an integer"))?;
        return Ok(Pred::Template { id, neg });
    }
    if key_l == "ts" || key_l == "time" || key_l == "timestamp" {
        let (cmp, rest) = Cmp::from_prefix(value);
        let ns = parse_time_str(rest)
            .or_else(|| bound(rest, newest_ns).ok())
            .ok_or_else(|| anyhow!("bad timestamp `{rest}`"))?;
        return match cmp {
            Cmp::Eq => Ok(Pred::TimeGte(ns)),
            Cmp::Gt | Cmp::Gte => Ok(Pred::TimeGte(ns)),
            Cmp::Lt | Cmp::Lte => Ok(Pred::TimeLte(ns)),
        };
    }
    if let Some((lo, hi)) = value.split_once("..") {
        if let (Ok(lo), Ok(hi)) = (lo.parse::<f64>(), hi.parse::<f64>()) {
            return Ok(Pred::Field {
                key: key.to_string(),
                op: FieldOp::Range(lo, hi),
                neg,
            });
        }
    }
    let (cmp, rest) = Cmp::from_prefix(value);
    if cmp == Cmp::Eq {
        return Ok(Pred::Field {
            key: key.to_string(),
            op: FieldOp::Eq(rest.to_string()),
            neg,
        });
    }
    let n: f64 = rest
        .parse()
        .map_err(|_| anyhow!("`{key}:{value}` needs a number"))?;
    let op = match cmp {
        Cmp::Gt => NumOp::Gt,
        Cmp::Gte => NumOp::Gte,
        Cmp::Lt => NumOp::Lt,
        Cmp::Lte => NumOp::Lte,
        Cmp::Eq => NumOp::Eq,
    };
    Ok(Pred::Field {
        key: key.to_string(),
        op: FieldOp::Num(op, n),
        neg,
    })
}

fn bound(value: &str, newest_ns: i64) -> Result<i64> {
    if let Some(ns) = parse_time_str(value) {
        return Ok(ns);
    }
    let dur = humantime::parse_duration(value)
        .map_err(|_| anyhow!("bad duration or timestamp `{value}`"))?;
    let sub = i64::try_from(dur.as_nanos()).unwrap_or(i64::MAX);
    Ok(newest_ns.saturating_sub(sub))
}

fn split_field(s: &str) -> Option<(&str, &str)> {
    let (key, value) = s.split_once(':')?;
    if key.is_empty() || value.is_empty() {
        return None;
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '@')
    {
        return None;
    }
    Some((key, value))
}

fn tokenize(input: &str) -> Result<Vec<Tok>> {
    let b = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'(' {
            out.push(Tok::LParen);
            i += 1;
            continue;
        }
        if b[i] == b')' {
            out.push(Tok::RParen);
            i += 1;
            continue;
        }
        let mut neg = false;
        if b[i] == b'-' && i + 1 < b.len() {
            let n = b[i + 1];
            if n == b'(' {
                out.push(Tok::Not);
                i += 1;
                continue;
            }
            if n == b'"' || n == b'/' || n.is_ascii_alphabetic() || n == b'_' {
                neg = true;
                i += 1;
            }
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'"' {
            let (s, ni) = parse_quoted(input, i)?;
            out.push(Tok::Atom {
                neg,
                kind: AtomKind::Quoted(s),
            });
            i = ni;
            continue;
        }
        if b[i] == b'/' {
            let (pat, flags, ni) = parse_regex_lit(input, i)?;
            out.push(Tok::Atom {
                neg,
                kind: AtomKind::Regex { pat, flags },
            });
            i = ni;
            continue;
        }
        let start = i;
        i += 1;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'(' && b[i] != b')' {
            if b[i] == b':' && i + 1 < b.len() && b[i + 1] == b'"' {
                let (_s, ni) = parse_quoted(input, i + 1)?;
                i = ni;
                break;
            }
            i += 1;
        }
        let mut bare = input[start..i].to_string();
        if !neg {
            if bare == "OR" || bare == "||" {
                out.push(Tok::Or);
                continue;
            }
            if bare == "AND" || bare == "&&" {
                out.push(Tok::And);
                continue;
            }
            if bare == "NOT" {
                out.push(Tok::Not);
                continue;
            }
        }
        // Collapse msg:"hello world" into msg:hello world without the quotes.
        if let Some((key, value)) = bare.split_once(':') {
            if let Some(inner) = unquote_full(value) {
                bare = format!("{key}:{inner}");
            }
        }
        out.push(Tok::Atom {
            neg,
            kind: AtomKind::Bare(bare),
        });
    }
    Ok(out)
}

fn unquote_full(value: &str) -> Option<String> {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        Some(value[1..value.len() - 1].to_string())
    } else {
        None
    }
}

fn parse_quoted(input: &str, start: usize) -> Result<(String, usize)> {
    let b = input.as_bytes();
    debug_assert_eq!(b[start], b'"');
    let mut i = start + 1;
    let mut out = String::new();
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            let Some(ch) = input[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b[i] == b'"' {
            return Ok((out, i + 1));
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    Err(anyhow!("unterminated quote"))
}

fn parse_regex_lit(input: &str, start: usize) -> Result<(String, String, usize)> {
    let b = input.as_bytes();
    let mut i = start + 1;
    let mut pat = String::new();
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            let Some(ch) = input[i..].chars().next() else {
                break;
            };
            if ch == '/' {
                pat.push('/');
            } else {
                pat.push('\\');
                pat.push(ch);
            }
            i += ch.len_utf8();
            continue;
        }
        if b[i] == b'/' {
            i += 1;
            let flag_start = i;
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
            return Ok((pat, input[flag_start..i].to_string(), i));
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        pat.push(ch);
        i += ch.len_utf8();
    }
    Err(anyhow!("unterminated regex"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANCHOR: i64 = 1_000_000_000_000;

    #[test]
    fn parses_the_showcase_query() {
        let q = parse(
            r#"level:error service:api status:>=500 -service:healthcheck "timeout" /disk/i since:1h"#,
            ANCHOR,
        )
        .unwrap();
        match q.expr {
            Some(Expr::And(items)) => assert!(items.len() >= 6),
            other => panic!("expected And expr, got {other:?}"),
        }
    }

    #[test]
    fn preserves_utf8_in_quoted_and_regex() {
        let q = parse(r#""café" /日本語/i"#, ANCHOR).unwrap();
        let Some(Expr::And(items)) = q.expr else {
            panic!("expected And expr");
        };
        assert_eq!(items.len(), 2);
        match &items[0] {
            Expr::Pred(Pred::Text { needle, .. }) => assert_eq!(needle, "café"),
            other => panic!("expected text pred, got {other:?}"),
        }
        match &items[1] {
            Expr::Pred(Pred::Regex { re, .. }) => assert!(re.is_match("テスト日本語テスト")),
            other => panic!("expected regex pred, got {other:?}"),
        }
    }

    #[test]
    fn operator_precedence_and_grouping() {
        // `a b OR c d` == `(a AND b) OR (c AND d)`
        let q = parse("a b OR c d", ANCHOR).unwrap();
        match q.expr {
            Some(Expr::Or(branches)) => {
                assert_eq!(branches.len(), 2);
                assert!(matches!(&branches[0], Expr::And(v) if v.len() == 2));
                assert!(matches!(&branches[1], Expr::And(v) if v.len() == 2));
            }
            other => panic!("expected Or(And, And), got {other:?}"),
        }

        // `(a OR b) c` == `(a OR b) AND c`
        let q = parse("(a OR b) c", ANCHOR).unwrap();
        match q.expr {
            Some(Expr::And(items)) => {
                assert_eq!(items.len(), 2);
                assert!(matches!(&items[0], Expr::Or(v) if v.len() == 2));
                assert!(
                    matches!(&items[1], Expr::Pred(Pred::Text { needle, .. }) if needle == "c")
                );
            }
            other => panic!("expected And(Or, c), got {other:?}"),
        }

        // Explicit AND / && / || operators.
        let q = parse("a AND b || c && d", ANCHOR).unwrap();
        match q.expr {
            Some(Expr::Or(branches)) => {
                assert_eq!(branches.len(), 2);
                assert!(matches!(&branches[0], Expr::And(v) if v.len() == 2));
                assert!(matches!(&branches[1], Expr::And(v) if v.len() == 2));
            }
            other => panic!("expected Or(And, And), got {other:?}"),
        }

        // `NOT (a OR b)` and `-(a OR b)`.
        for input in ["NOT (a OR b)", "-(a OR b)"] {
            let q = parse(input, ANCHOR).unwrap();
            match q.expr {
                Some(Expr::Not(inner)) => assert!(matches!(*inner, Expr::Or(v) if v.len() == 2)),
                other => panic!("{input}: expected Not(Or), got {other:?}"),
            }
        }

        // Nested parens without extra spaces, plus quoted/regex parens.
        let q = parse(
            "((level:error OR status:>=500) AND (service:api OR service:web))",
            ANCHOR,
        )
        .unwrap();
        match q.expr {
            Some(Expr::And(items)) => {
                assert_eq!(items.len(), 2);
                assert!(matches!(&items[0], Expr::Or(v) if v.len() == 2));
                assert!(matches!(&items[1], Expr::Or(v) if v.len() == 2));
            }
            other => panic!("expected And(Or, Or), got {other:?}"),
        }

        let q = parse(r#""foo (bar)" /(a|b)/ msg:"err (500)""#, ANCHOR).unwrap();
        match q.expr {
            Some(Expr::And(items)) => {
                assert_eq!(items.len(), 3);
                assert!(
                    matches!(&items[0], Expr::Pred(Pred::Text { needle, .. }) if needle == "foo (bar)")
                );
                assert!(
                    matches!(&items[1], Expr::Pred(Pred::Regex { re, .. }) if re.is_match("b"))
                );
                assert!(matches!(
                    &items[2],
                    Expr::Pred(Pred::Field {
                        key,
                        op: FieldOp::Eq(val),
                        neg: false
                    }) if key == "msg" && val == "err (500)"
                ));
            }
            other => panic!("expected 3 atoms, got {other:?}"),
        }

        // Negated time bound wraps in Expr::Not.
        let q = parse("-since:1h", ANCHOR).unwrap();
        assert!(
            matches!(q.expr, Some(Expr::Not(inner)) if matches!(*inner, Expr::Pred(Pred::TimeGte(_))))
        );
    }

    #[test]
    fn boolean_operators_are_case_sensitive_and_quotes_stay_literal() {
        let q = parse(r#""OR" or and not -OR"#, ANCHOR).unwrap();
        match q.expr {
            Some(Expr::And(items)) => {
                assert_eq!(items.len(), 5);
                let expected = [
                    ("OR", false),
                    ("or", false),
                    ("and", false),
                    ("not", false),
                    ("OR", true),
                ];
                for (item, (want_needle, want_neg)) in items.iter().zip(expected) {
                    match item {
                        Expr::Pred(Pred::Text { needle, neg }) => {
                            assert_eq!(needle, want_needle);
                            assert_eq!(*neg, want_neg);
                        }
                        other => panic!("expected Text pred, got {other:?}"),
                    }
                }
            }
            other => panic!("expected And of 5 text preds, got {other:?}"),
        }
    }

    #[test]
    fn rejects_malformed_boolean_queries() {
        let deep = format!("{}a{}", "(".repeat(70), ")".repeat(70));
        for bad in [
            "()",
            "(level:error",
            "level:error)",
            "OR level:error",
            "level:error OR",
            "level:error OR OR level:warn",
            "level:error AND",
            "NOT",
            "level:error OR )",
            deep.as_str(),
        ] {
            assert!(parse(bad, ANCHOR).is_err(), "expected error for `{bad}`");
        }
    }
}
