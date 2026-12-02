//! Default secret redaction for agent-facing outputs (CLI, MCP, and browser Copy as Markdown).
//!
//! Uses a SIMD-accelerated `aho-corasick` fast-path pre-filter so non-matching
//! strings incur zero regex work and zero allocations. Detected secrets are
//! replaced with `<redacted:<kind>>` and counted in `RedactionSummary`.
//!
//! Raw log bytes in the index, browser interactive views, TUI, and query
//! matching remain untouched. Opt out with `--no-redact` or `LOGFOG_REDACT=0`.

use crate::contract::{FacetValueCount, RedactionSummary, SummaryFacet};
use crate::engine::{ContextView, EventPreview, PatternRow, TemplateBrief, TemplateDelta};
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use regex::{Captures, Regex};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Resolve whether secret redaction is enabled given `--no-redact` and `LOGFOG_REDACT`.
pub fn redaction_enabled(no_redact_flag: bool) -> bool {
    if no_redact_flag {
        return false;
    }
    match std::env::var("LOGFOG_REDACT") {
        Ok(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

fn fast_ac() -> &'static AhoCorasick {
    static AC: OnceLock<AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        let triggers = [
            "eyj",
            "bearer ",
            "bearer\t",
            "authorization",
            "akia",
            "asia",
            "aws_secret",
            "awssecret",
            "ghp_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "github_pat_",
            "xoxb-",
            "xoxp-",
            "xoxa-",
            "xoxr-",
            "xoxs-",
            "sk_live_",
            "rk_live_",
            "whsec_",
            "sk-ant-",
            "sk-proj-",
            "sk-",
            "-----begin ",
            "://",
            "password",
            "passwd",
            "secret",
            "api_key",
            "apikey",
            "access_token",
            "accesstoken",
            "auth_token",
            "authtoken",
            "refresh_token",
            "refreshtoken",
            "private_key",
            "privatekey",
            "client_secret",
            "clientsecret",
            "token=",
            "\"token\"",
            "token:",
            "token ",
            "token\t",
        ];
        AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .match_kind(MatchKind::LeftmostFirst)
            .build(triggers)
            .expect("aho-corasick trigger automaton")
    })
}

struct Detectors {
    private_key: Regex,
    jwt: Regex,
    aws_key: Regex,
    github_token: Regex,
    slack_token: Regex,
    stripe_key: Regex,
    api_key: Regex,
    bearer: Regex,
    auth_header: Regex,
    url_creds: Regex,
    kv_json: Regex,
    kv_plain: Regex,
}

fn detectors() -> &'static Detectors {
    static CACHE: OnceLock<Detectors> = OnceLock::new();
    CACHE.get_or_init(|| {
        let kv_keys = r"(?:aws_secret_access_key|awsSecretAccessKey|client_secret|clientSecret|access_token|accessToken|refresh_token|refreshToken|auth_token|authToken|private_key|privateKey|api_key|apiKey|apikey|password|passwd|secret|token)";

        Detectors {
            private_key: Regex::new(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:.*?-----END [A-Z0-9 ]*PRIVATE KEY-----)?",
            )
            .unwrap(),
            jwt: Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
                .unwrap(),
            aws_key: Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
            github_token: Regex::new(
                r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{22,})\b",
            )
            .unwrap(),
            slack_token: Regex::new(r"\bxox[baprs]-[0-9A-Za-z<*>-]{10,}").unwrap(),
            stripe_key: Regex::new(
                r"\b(?:(?:sk|rk)_live_[0-9A-Za-z]{16,}|whsec_[0-9A-Za-z]{20,})\b",
            )
            .unwrap(),
            api_key: Regex::new(
                r"\bsk-(?:ant-[A-Za-z0-9_-]{20,}|proj-[A-Za-z0-9_-]{20,}|[A-Za-z0-9]{32,})\b",
            )
            .unwrap(),
            bearer: Regex::new(r"(?i)\b(Bearer[ \t]+)([A-Za-z0-9._~+/=-]{8,})").unwrap(),
            auth_header: Regex::new(
                r#"(?i)((?:"?Authorization"?)\s*[:=]\s*"?(?:(?:Basic|Token|Digest|ApiKey)[ \t]+)?)(?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^\s"',;}\]]+))"#,
            )
            .unwrap(),
            url_creds: Regex::new(
                r#"\b([a-zA-Z][a-zA-Z0-9+.-]{1,15}://)([^/\s:@"'<>]+:[^/\s@"'<>]+)@"#,
            )
            .unwrap(),
            kv_json: Regex::new(&format!(r#"(?i)("{kv_keys}"\s*:\s*")([^"\r\n]*)(")"#)).unwrap(),
            kv_plain: Regex::new(&format!(
                r#"(?i)\b({kv_keys})\s*([=:])\s*(?:"([^"\r\n]*)"|'([^'\r\n]*)'|([^\s&"',;}}\]]+))"#
            ))
            .unwrap(),
        }
    })
}

fn is_placeholder_or_benign(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.is_empty()
        || trimmed.starts_with("<redacted:")
        || trimmed.contains("<redacted:")
        || trimmed == "<*>"
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("none")
}

/// Redact secrets in `input`, recording every replacement in `summary`.
///
/// Fast-paths cleanly with `Cow::Borrowed` when no trigger literal is present.
pub fn redact_str<'a>(input: &'a str, summary: &mut RedactionSummary) -> Cow<'a, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }
    if fast_ac().find(input).is_none() {
        return Cow::Borrowed(input);
    }
    let det = detectors();

    let mut cur: Cow<'a, str> = Cow::Borrowed(input);

    cur = replace_simple(cur, &det.private_key, "private_key", summary);
    cur = replace_simple(cur, &det.jwt, "jwt", summary);
    cur = replace_simple(cur, &det.aws_key, "aws_key", summary);
    cur = replace_simple(cur, &det.github_token, "github_token", summary);
    cur = replace_simple(cur, &det.slack_token, "slack_token", summary);
    cur = replace_simple(cur, &det.stripe_key, "stripe_key", summary);
    cur = replace_simple(cur, &det.api_key, "api_key", summary);

    // Bearer <token> -> Bearer <redacted:bearer>
    cur = replace_cow(
        cur,
        &det.bearer,
        |caps: &Captures<'_>, s: &mut RedactionSummary| {
            let prefix = &caps[1];
            let val = &caps[2];
            if is_placeholder_or_benign(val) {
                return None;
            }
            s.record("bearer", 1);
            Some(format!("{prefix}<redacted:bearer>"))
        },
        summary,
    );

    // Authorization: Basic/Token/... <val>
    cur = replace_cow(
        cur,
        &det.auth_header,
        |caps: &Captures<'_>, s: &mut RedactionSummary| {
            let prefix = &caps[1];
            let (quote, val) = if let Some(m) = caps.get(2) {
                ("\"", m.as_str())
            } else if let Some(m) = caps.get(3) {
                ("'", m.as_str())
            } else {
                let m = caps.get(4)?;
                ("", m.as_str())
            };
            // Skip `Authorization: Bearer ...` (already handled by `jwt`/`bearer` detectors).
            if val.eq_ignore_ascii_case("bearer") || is_placeholder_or_benign(val) {
                return None;
            }
            s.record("auth_header", 1);
            Some(format!("{prefix}{quote}<redacted:auth_header>{quote}"))
        },
        summary,
    );

    // URL embedded credentials: scheme://user:pass@host -> scheme://<redacted:url_creds>@host
    cur = replace_cow(
        cur,
        &det.url_creds,
        |caps: &Captures<'_>, s: &mut RedactionSummary| {
            let scheme = &caps[1];
            let creds = &caps[2];
            if is_placeholder_or_benign(creds) {
                return None;
            }
            s.record("url_creds", 1);
            Some(format!("{scheme}<redacted:url_creds>@"))
        },
        summary,
    );

    // JSON sensitive key/value pairs: "password": "secret"
    cur = replace_cow(
        cur,
        &det.kv_json,
        |caps: &Captures<'_>, s: &mut RedactionSummary| {
            let prefix = &caps[1];
            let val = &caps[2];
            let suffix = &caps[3];
            if is_placeholder_or_benign(val) {
                return None;
            }
            let kind = kv_kind_for_prefix(prefix);
            s.record(kind, 1);
            Some(format!("{prefix}<redacted:{kind}>{suffix}"))
        },
        summary,
    );

    // Logfmt / query-string / plain sensitive k=v pairs: password=foo, api_key="bar"
    cur = replace_cow(
        cur,
        &det.kv_plain,
        |caps: &Captures<'_>, s: &mut RedactionSummary| {
            let key = &caps[1];
            let sep = &caps[2];
            let (quote, val) = if let Some(m) = caps.get(3) {
                ("\"", m.as_str())
            } else if let Some(m) = caps.get(4) {
                ("'", m.as_str())
            } else {
                let m = caps.get(5)?;
                ("", m.as_str())
            };
            if is_placeholder_or_benign(val) {
                return None;
            }
            let kind = kv_kind_for_key(key);
            s.record(kind, 1);
            Some(format!("{key}{sep}{quote}<redacted:{kind}>{quote}"))
        },
        summary,
    );

    cur
}

fn kv_kind_for_prefix(prefix: &str) -> &'static str {
    let lower = prefix.to_ascii_lowercase();
    if lower.contains("aws_secret") || lower.contains("awssecret") {
        "aws_secret"
    } else {
        "kv_secret"
    }
}

fn kv_kind_for_key(key: &str) -> &'static str {
    if key.eq_ignore_ascii_case("aws_secret_access_key")
        || key.eq_ignore_ascii_case("awsSecretAccessKey")
    {
        "aws_secret"
    } else if key.eq_ignore_ascii_case("authorization") {
        "auth_header"
    } else {
        "kv_secret"
    }
}

fn replace_simple<'a>(
    input: Cow<'a, str>,
    re: &Regex,
    kind: &str,
    summary: &mut RedactionSummary,
) -> Cow<'a, str> {
    if !re.is_match(input.as_ref()) {
        return input;
    }
    let placeholder = format!("<redacted:{kind}>");
    let mut hits = 0u64;
    let out = re.replace_all(input.as_ref(), |_caps: &Captures<'_>| {
        hits += 1;
        placeholder.as_str()
    });
    if hits > 0 {
        summary.record(kind, hits);
        Cow::Owned(out.into_owned())
    } else {
        input
    }
}

fn replace_cow<'a>(
    input: Cow<'a, str>,
    re: &Regex,
    mut replacer: impl FnMut(&Captures<'_>, &mut RedactionSummary) -> Option<String>,
    summary: &mut RedactionSummary,
) -> Cow<'a, str> {
    if !re.is_match(input.as_ref()) {
        return input;
    }
    let mut changed = false;
    let out = re.replace_all(input.as_ref(), |caps: &Captures<'_>| {
        if let Some(replacement) = replacer(caps, summary) {
            changed = true;
            replacement
        } else {
            caps[0].to_string()
        }
    });
    if changed {
        Cow::Owned(out.into_owned())
    } else {
        input
    }
}

/// True if a facet key name itself denotes a secret (snake_case or camelCase).
pub fn is_sensitive_key(key: &str) -> bool {
    let mut norm = String::with_capacity(key.len());
    for c in key.chars() {
        if c.is_ascii_alphanumeric() {
            norm.push(c.to_ascii_lowercase());
        }
    }
    matches!(
        norm.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "awssecretaccesskey"
            | "apikey"
            | "accesstoken"
            | "authtoken"
            | "refreshtoken"
            | "clientsecret"
            | "privatekey"
            | "authorization"
            | "token"
    )
}

pub fn redact_string_in_place(s: &mut String, summary: &mut RedactionSummary) {
    if let Cow::Owned(replaced) = redact_str(s, summary) {
        *s = replaced;
    }
}

pub fn redact_facets(facets: &mut BTreeMap<String, String>, summary: &mut RedactionSummary) {
    for (k, v) in facets.iter_mut() {
        let before = summary.total;
        redact_string_in_place(v, summary);
        // If no inline token pattern fired but the key itself is a secret field,
        // redact the raw facet value directly.
        if summary.total == before && is_sensitive_key(k) && !is_placeholder_or_benign(v) {
            let kind = kv_kind_for_key(k);
            *v = format!("<redacted:{kind}>");
            summary.record(kind, 1);
        }
    }
}

pub fn redact_event_preview(ev: &mut EventPreview) -> RedactionSummary {
    let mut summary = RedactionSummary::default();
    redact_string_in_place(&mut ev.message, &mut summary);
    redact_string_in_place(&mut ev.template, &mut summary);
    redact_facets(&mut ev.facets, &mut summary);
    summary
}

pub fn redact_template_brief(brief: &mut TemplateBrief) -> RedactionSummary {
    let mut summary = RedactionSummary::default();
    redact_string_in_place(&mut brief.template, &mut summary);
    summary
}

pub fn redact_summary_facet(facet: &mut SummaryFacet) -> RedactionSummary {
    let mut summary = RedactionSummary::default();
    let sensitive = is_sensitive_key(&facet.key);
    let mut merged: BTreeMap<String, u64> = BTreeMap::new();
    for entry in &mut facet.values {
        let before = summary.total;
        redact_string_in_place(&mut entry.value, &mut summary);
        if summary.total == before && sensitive && !is_placeholder_or_benign(&entry.value) {
            let kind = kv_kind_for_key(&facet.key);
            entry.value = format!("<redacted:{kind}>");
            summary.record(kind, 1);
        }
        *merged.entry(entry.value.clone()).or_insert(0) += entry.count;
    }
    let mut out: Vec<FacetValueCount> = merged
        .into_iter()
        .map(|(value, count)| FacetValueCount { value, count })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.value.cmp(&b.value)));
    facet.values = out;
    summary
}

pub fn redact_pattern_row(row: &mut PatternRow) -> RedactionSummary {
    let mut summary = RedactionSummary::default();
    redact_string_in_place(&mut row.template, &mut summary);
    if let Some(spike) = row.spike.as_mut() {
        redact_string_in_place(spike, &mut summary);
    }
    summary
}

pub fn redact_template_delta(delta: &mut TemplateDelta) -> RedactionSummary {
    let mut summary = RedactionSummary::default();
    redact_string_in_place(&mut delta.template, &mut summary);
    summary
}

pub fn redact_context_view(ctx: &mut ContextView) -> RedactionSummary {
    let mut summary = redact_event_preview(&mut ctx.event);
    for line in &mut ctx.before {
        redact_string_in_place(line, &mut summary);
    }
    for line in &mut ctx.after {
        redact_string_in_place(line, &mut summary);
    }
    redact_string_in_place(&mut ctx.stack, &mut summary);
    redact_string_in_place(&mut ctx.event_text, &mut summary);
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_all_secret_kinds_and_is_idempotent() {
        // Assemble synthetic test tokens at runtime so secret scanners never flag the repo.
        let jwt = [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        ]
        .join(".");
        let gh = ["ghp", "1234567890abcdefghijklmnopqrstuvwxyzABCD"].join("_");
        let slack = ["xoxb", "1234567890", "1234567890", "abcdefghijklmnop"].join("-");
        let stripe = ["sk", "live", "51AbCdEfGhIjKlMnOpQrStUvWx"].join("_");
        let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
        let openai = ["sk", "proj", "abcdefghijklmnopqrstuvwxyz123456"].join("-");
        let pem = [
            "-----BEGIN ",
            "RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END ",
            "RSA PRIVATE KEY-----",
        ]
        .concat();
        let samples = [
            (format!("Authorization: Bearer {jwt}"), "jwt"),
            (
                "Authorization: Bearer myOpaqueSecretToken123".into(),
                "bearer",
            ),
            (
                "Authorization: Basic dXNlcjpzZWNyZXQ=".into(),
                "auth_header",
            ),
            (format!("aws_id={aws}"), "aws_key"),
            (format!("gh={gh}"), "github_token"),
            (format!("slack={slack}"), "slack_token"),
            (format!("stripe={stripe}"), "stripe_key"),
            (format!("openai={openai}"), "api_key"),
            (
                "postgres://admin:supersecret@db.internal:5432/prod".into(),
                "url_creds",
            ),
            ("password=hunter2 user=alice".into(), "kv_secret"),
            ("auth failed token = myval123456789".into(), "kv_secret"),
            ("auth failed token : myval987654321".into(), "kv_secret"),
            (pem, "private_key"),
        ];

        for (raw, expected_kind) in &samples {
            let mut s = RedactionSummary::default();
            let once = redact_str(raw, &mut s);
            assert!(
                once.contains(&format!("<redacted:{expected_kind}>")),
                "expected <redacted:{expected_kind}> for `{raw}`, got `{once}` ({s:?})"
            );
            assert!(s.total >= 1);

            // Idempotency: a second pass must record zero additional redactions.
            let mut s2 = RedactionSummary::default();
            let twice = redact_str(&once, &mut s2);
            assert_eq!(twice, once);
            assert_eq!(s2.total, 0, "second pass should be a no-op for `{once}`");
        }
    }

    #[test]
    fn preserves_benign_logs_ips_emails_and_urls() {
        let benign = [
            "INFO 10.0.0.1 alice@example.com GET https://api.example.com:8443/v1/items 200",
            "Failed password for alice from 10.0.0.8",
            "User <*> logged in from <*>",
            "invalid token count 42",
            r#"{"level":"info","msg":"health ok","status":200,"token":null}"#,
        ];
        for line in benign {
            let mut s = RedactionSummary::default();
            let out = redact_str(line, &mut s);
            assert_eq!(out, line, "false positive on `{line}` -> `{out}`");
            assert_eq!(s.total, 0);
        }
    }
}
