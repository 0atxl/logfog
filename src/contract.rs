//! Unified agent contract shared by CLI (`--json` and text) and MCP
//! (`structuredContent`, `outputSchema`, and `content`).
//!
//! Every agent-facing response carries `schema_version`, deterministic
//! `truncated`/`remaining`/`estimated_tokens` fields, and `redactions` counts.
//! Event-producing and aggregate commands also carry cursor fields (`seq`,
//! `next_cursor`, `cursor_reset`) for duplicate-free incremental polling.

use crate::engine::{
    self, ContextView, Engine, EventPreview, PageQuery, PatternRow, TemplateBrief, TemplateDelta,
};
use crate::redact;
use crate::timeutil::format_ns;
use crate::types::{clip_str, estimate_tokens};
use anyhow::Result;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Monotonic contract version emitted on every CLI `--json` and MCP
/// `structuredContent` payload.
pub const SCHEMA_VERSION: u32 = 1;

/// Default token budget for `logfog summary` text output and MCP `logfog_summary`.
pub const DEFAULT_SUMMARY_BUDGET: usize = 500;

/// Default token budget for MCP tools other than `logfog_summary`.
pub const DEFAULT_MCP_TOOL_BUDGET: usize = 2_000;

/// How token budgets are measured for a given transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetMode {
    /// CLI plain text: caps rendered text output.
    Text,
    /// CLI `--json`: caps actual serialized JSON output (never emits invalid JSON).
    Json,
    /// MCP tool call: caps `content` text and aligns `structuredContent` to the exact same kept items.
    Mcp,
}

/// Summary of secret redactions performed on a response payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct RedactionSummary {
    pub total: u64,
    pub by_kind: BTreeMap<String, u64>,
}

impl RedactionSummary {
    pub fn record(&mut self, kind: &str, count: u64) {
        if count == 0 {
            return;
        }
        self.total = self.total.saturating_add(count);
        *self.by_kind.entry(kind.to_string()).or_insert(0) += count;
    }

    pub fn merge(&mut self, other: &Self) {
        if other.total == 0 {
            return;
        }
        self.total = self.total.saturating_add(other.total);
        for (k, &v) in &other.by_kind {
            *self.by_kind.entry(k.clone()).or_insert(0) += v;
        }
    }

    fn sum_prefix(items: &[Self], count: usize) -> Self {
        let mut out = Self::default();
        for item in items.iter().take(count) {
            out.merge(item);
        }
        out
    }
}

/// Paired structured payload and concise text rendering produced by one shared path.
#[derive(Debug, Clone)]
pub struct ContractOutput<T> {
    pub data: T,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct FacetValueCount {
    pub value: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct SummaryFacet {
    pub key: String,
    pub values: Vec<FacetValueCount>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct SummaryResponse {
    pub schema_version: u32,
    pub total: usize,
    pub files: usize,
    pub payload_bytes: u64,
    pub index_bytes: u64,
    /// Process resident set at summary time (`/proc/self/statm` on Linux).
    pub resident_bytes: u64,
    pub tmin_ns: Option<i64>,
    pub tmax_ns: Option<i64>,
    pub levels: BTreeMap<String, u64>,
    pub top_error_templates: Vec<TemplateBrief>,
    pub anomalies: Vec<String>,
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_facets: Option<Vec<SummaryFacet>>,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub next_cursor: u64,
    pub cursor_reset: bool,
    pub redactions: RedactionSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PatternsResponse {
    pub schema_version: u32,
    pub total: usize,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub next_cursor: u64,
    pub cursor_reset: bool,
    pub redactions: RedactionSummary,
    pub patterns: Vec<PatternRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct QueryResponse {
    pub schema_version: u32,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub next_cursor: u64,
    pub cursor_reset: bool,
    pub redactions: RedactionSummary,
    pub events: Vec<EventPreview>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct TraceResponse {
    pub schema_version: u32,
    pub id: String,
    pub total: usize,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub redactions: RedactionSummary,
    pub events: Vec<EventPreview>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ContextResponse {
    pub schema_version: u32,
    pub event: EventPreview,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub stack: String,
    pub event_text: String,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub redactions: RedactionSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct MarkdownResponse {
    pub schema_version: u32,
    pub id: u32,
    pub seq: u64,
    pub file_id: u32,
    pub line: u32,
    pub offset: u64,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub redactions: RedactionSummary,
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct DiffResponse {
    pub schema_version: u32,
    pub left: String,
    pub right: String,
    pub total: usize,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub redactions: RedactionSummary,
    pub diffs: Vec<TemplateDelta>,
}

/// Generate a JSON Schema 2020-12 root object for MCP `outputSchema`.
///
/// Rewrites nullable `"type": ["<t>", "null"]` arrays emitted by `schemars` into
/// portable `"anyOf": [{"type": "<t>", ...}, {"type": "null"}]` branches and
/// strips Rust-specific integer `format` hints so single-type schema dialects
/// (and `inspector --strict` / Ajv) validate with zero warnings.
pub fn output_schema<T: JsonSchema>() -> Arc<JsonObject> {
    let schema = schemars::schema_for!(T);
    let mut val = serde_json::to_value(&schema).expect("serialize JSON schema");
    normalize_nullable_types(&mut val);
    match val {
        serde_json::Value::Object(map) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    }
}

fn normalize_nullable_types(val: &mut serde_json::Value) {
    let Some(obj) = val.as_object_mut() else {
        if let Some(arr) = val.as_array_mut() {
            for item in arr {
                normalize_nullable_types(item);
            }
        }
        return;
    };
    for v in obj.values_mut() {
        normalize_nullable_types(v);
    }
    if obj.get("format").and_then(|f| f.as_str()).is_some_and(|f| {
        matches!(
            f,
            "uint" | "uint8" | "uint16" | "uint32" | "uint64" | "int" | "int32" | "int64"
        )
    }) {
        obj.remove("format");
    }
    let types = obj.get("type").and_then(|t| t.as_array()).cloned();
    if let Some(types) = types {
        if types.len() == 2 && types.iter().any(|t| t.as_str() == Some("null")) {
            if let Some(non_null) = types.iter().find(|t| t.as_str() != Some("null")).cloned() {
                obj.remove("type");
                let mut primary = serde_json::Map::new();
                primary.insert("type".into(), non_null);
                for key in ["format", "minimum", "maximum", "items", "properties"] {
                    if let Some(v) = obj.remove(key) {
                        primary.insert(key.into(), v);
                    }
                }
                let mut null_branch = serde_json::Map::new();
                null_branch.insert("type".into(), serde_json::Value::String("null".into()));
                obj.insert(
                    "anyOf".into(),
                    serde_json::Value::Array(vec![
                        serde_json::Value::Object(primary),
                        serde_json::Value::Object(null_branch),
                    ]),
                );
            }
        }
    }
}

/// Pretty-print a contract payload as JSON (exact bytes emitted by CLI `--json`).
pub fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)?)
}

fn pretty_json_tokens<T: Serialize>(value: &T) -> usize {
    serde_json::to_string_pretty(value)
        .map(|s| estimate_tokens(&s))
        .unwrap_or(usize::MAX)
}

/// Binary-search the largest `k` in `0..=max_k` whose measured token count is `<= budget`.
fn max_fitting_count(
    max_k: usize,
    budget: usize,
    mut measure: impl FnMut(usize) -> usize,
) -> usize {
    if measure(max_k) <= budget {
        return max_k;
    }
    if max_k == 0 || measure(0) > budget {
        return 0;
    }
    let mut lo = 0usize;
    let mut hi = max_k;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if measure(mid) <= budget {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

fn cap_text_hard(text: &str, max_tokens: usize) -> String {
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }
    let suffix = "\n…truncated";
    let max_bytes = max_tokens.saturating_mul(4);
    if max_bytes <= suffix.len() {
        return clip_str(text, max_bytes);
    }
    let body_budget = max_bytes - suffix.len();
    let mut clipped = clip_str(text, body_budget);
    clipped.push_str(suffix);
    clipped
}

// ---------------------------------------------------------------------------
// Summary
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct SummaryOpts<'a> {
    pub query: &'a str,
    pub after: Option<u64>,
    pub include_facets: bool,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_summary(
    engine: &Engine,
    opts: SummaryOpts<'_>,
) -> Result<ContractOutput<SummaryResponse>> {
    let (mut summary, cursor) = engine.summary_since(opts.query, opts.after)?;
    let mut top_facets: Option<Vec<SummaryFacet>> = if opts.include_facets {
        let raw = engine.facets_since(opts.query, opts.after, 8)?;
        let mut list: Vec<SummaryFacet> = raw
            .into_iter()
            .map(|fc| SummaryFacet {
                key: fc.key,
                values: fc
                    .values
                    .into_iter()
                    .map(|(value, count)| FacetValueCount { value, count })
                    .collect(),
            })
            .collect();
        list.truncate(12);
        Some(list)
    } else {
        None
    };
    let mut tpl_red: Vec<RedactionSummary> = Vec::with_capacity(summary.top_error_templates.len());
    let mut anom_red: Vec<RedactionSummary> = Vec::with_capacity(summary.anomalies.len());
    let mut src_red: Vec<RedactionSummary> = Vec::with_capacity(summary.sources.len());
    let mut facet_red: Vec<RedactionSummary> = Vec::new();

    if opts.redact {
        for brief in &mut summary.top_error_templates {
            tpl_red.push(redact::redact_template_brief(brief));
        }
        for anom in &mut summary.anomalies {
            let mut s = RedactionSummary::default();
            redact::redact_string_in_place(anom, &mut s);
            anom_red.push(s);
        }
        for src in &mut summary.sources {
            let mut s = RedactionSummary::default();
            redact::redact_string_in_place(src, &mut s);
            src_red.push(s);
        }
        if let Some(facets) = top_facets.as_mut() {
            for facet in facets.iter_mut() {
                facet_red.push(redact::redact_summary_facet(facet));
            }
        }
    }

    let recompute_red = |tpls: &[RedactionSummary],
                         anoms: &[RedactionSummary],
                         srcs: &[RedactionSummary],
                         facets: &[RedactionSummary]| {
        let mut out = RedactionSummary::default();
        for r in tpls
            .iter()
            .chain(anoms.iter())
            .chain(srcs.iter())
            .chain(facets.iter())
        {
            out.merge(r);
        }
        out
    };

    let mut resp = SummaryResponse {
        schema_version: SCHEMA_VERSION,
        total: summary.total,
        files: summary.files,
        payload_bytes: summary.payload_bytes,
        index_bytes: summary.index_bytes,
        resident_bytes: summary.resident_bytes,
        tmin_ns: summary.tmin_ns,
        tmax_ns: summary.tmax_ns,
        levels: summary.levels,
        top_error_templates: summary.top_error_templates,
        anomalies: summary.anomalies,
        sources: summary.sources,
        top_facets,
        truncated: false,
        remaining: 0,
        estimated_tokens: 0,
        next_cursor: cursor.next_cursor,
        cursor_reset: cursor.cursor_reset,
        redactions: recompute_red(&tpl_red, &anom_red, &src_red, &facet_red),
    };

    if let Some(budget) = opts.budget {
        if opts.mode == BudgetMode::Json {
            resp.estimated_tokens = budget;
        }
        loop {
            let cur = match opts.mode {
                BudgetMode::Json => pretty_json_tokens(&resp),
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&render_summary_text(&resp)),
            };
            if cur <= budget {
                break;
            }
            let dropped = if resp.top_facets.as_mut().and_then(Vec::pop).is_some() {
                facet_red.pop();
                true
            } else if resp.anomalies.pop().is_some() {
                anom_red.pop();
                true
            } else if resp.top_error_templates.pop().is_some() {
                tpl_red.pop();
                true
            } else if opts.mode == BudgetMode::Json
                && resp.sources.len() > 1
                && resp.sources.pop().is_some()
            {
                src_red.pop();
                true
            } else {
                false
            };
            if dropped {
                resp.truncated = true;
                resp.remaining += 1;
                resp.redactions = recompute_red(&tpl_red, &anom_red, &src_red, &facet_red);
            } else {
                break;
            }
        }
    }

    let mut text = render_summary_text(&resp);
    if matches!(opts.mode, BudgetMode::Text | BudgetMode::Mcp) {
        if let Some(budget) = opts.budget {
            if estimate_tokens(&text) > budget {
                resp.truncated = true;
                resp.remaining = resp.remaining.max(1);
                text = cap_text_hard(&text, budget);
            }
        }
    }
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&text),
    };
    Ok(ContractOutput { data: resp, text })
}

pub fn render_summary_text(summary: &SummaryResponse) -> String {
    let span = match (
        summary.tmin_ns.and_then(format_ns),
        summary.tmax_ns.and_then(format_ns),
    ) {
        (Some(a), Some(b)) => format!("{a} .. {b}"),
        _ => "n/a".into(),
    };
    let levels = summary
        .levels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut header = format!(
        "events {} next_cursor={}",
        summary.total, summary.next_cursor
    );
    if summary.cursor_reset {
        header.push_str(" cursor_reset=true");
    }
    let mut lines = vec![
        header,
        format!("span {span}"),
        format!("levels {levels}"),
        format!(
            "sources {}",
            summary
                .sources
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        ),
        format!(
            "index {} bytes / payload {} bytes / rss {} bytes",
            summary.index_bytes, summary.payload_bytes, summary.resident_bytes
        ),
        "top_error_templates:".into(),
    ];
    if summary.top_error_templates.is_empty() {
        lines.push("  (none)".into());
    } else {
        for (i, t) in summary.top_error_templates.iter().enumerate() {
            lines.push(format!("  {}. ({}) {}", i + 1, t.error_count, t.template));
        }
    }
    lines.push("anomalies:".into());
    if summary.anomalies.is_empty() {
        lines.push("  (none)".into());
    } else {
        for a in &summary.anomalies {
            lines.push(format!("  - {a}"));
        }
    }
    if let Some(facets) = &summary.top_facets {
        lines.push("top_facets:".into());
        if facets.is_empty() {
            lines.push("  (none)".into());
        } else {
            for f in facets {
                let vals = f
                    .values
                    .iter()
                    .take(5)
                    .map(|v| format!("{}={}", v.value, v.count))
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("  {}: {vals}", f.key));
            }
        }
    }
    if summary.truncated {
        lines.push(format!("truncated, {} more", summary.remaining));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Patterns
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct PatternsOpts<'a> {
    pub query: &'a str,
    pub sort: &'a str,
    pub after: Option<u64>,
    pub limit: Option<usize>,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_patterns(
    engine: &Engine,
    opts: PatternsOpts<'_>,
) -> Result<ContractOutput<PatternsResponse>> {
    let (all_rows, cursor) = engine.patterns_since(opts.query, opts.sort, opts.after)?;
    let total = all_rows.len();
    let cap = opts.limit.unwrap_or(total).min(total);
    let mut rows: Vec<PatternRow> = all_rows.into_iter().take(cap).collect();
    let item_reds: Vec<RedactionSummary> = if opts.redact {
        rows.iter_mut().map(redact::redact_pattern_row).collect()
    } else {
        Vec::new()
    };
    let mut truncated = rows.len() < total;
    let mut remaining = total.saturating_sub(rows.len());

    if let Some(budget) = opts.budget {
        let best_k = max_fitting_count(rows.len(), budget, |k| {
            let cand = PatternsResponse {
                schema_version: SCHEMA_VERSION,
                total,
                truncated: k < total,
                remaining: total.saturating_sub(k),
                estimated_tokens: budget,
                next_cursor: cursor.next_cursor,
                cursor_reset: cursor.cursor_reset,
                redactions: RedactionSummary::sum_prefix(&item_reds, k),
                patterns: rows[..k].to_vec(),
            };
            match opts.mode {
                BudgetMode::Json => pretty_json_tokens(&cand),
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&render_patterns_text(&cand)),
            }
        });
        if best_k < rows.len() {
            rows.truncate(best_k);
            truncated = true;
            remaining = total.saturating_sub(best_k);
        }
    }

    let kept = rows.len();
    let mut resp = PatternsResponse {
        schema_version: SCHEMA_VERSION,
        total,
        truncated,
        remaining,
        estimated_tokens: 0,
        next_cursor: cursor.next_cursor,
        cursor_reset: cursor.cursor_reset,
        redactions: RedactionSummary::sum_prefix(&item_reds, kept),
        patterns: rows,
    };

    let mut text = render_patterns_text(&resp);
    if matches!(opts.mode, BudgetMode::Text | BudgetMode::Mcp) {
        if let Some(budget) = opts.budget {
            if estimate_tokens(&text) > budget {
                resp.truncated = true;
                resp.remaining = resp.remaining.max(1);
                text = cap_text_hard(&text, budget);
            }
        }
    }
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&text),
    };
    Ok(ContractOutput { data: resp, text })
}

pub fn render_patterns_text(resp: &PatternsResponse) -> String {
    let mut lines = vec!["count\terrors\ttemplate".into()];
    for row in &resp.patterns {
        let errors = row.levels.get("error").copied().unwrap_or(0)
            + row.levels.get("fatal").copied().unwrap_or(0);
        let spike = row.spike.as_deref().unwrap_or("");
        lines.push(format!(
            "{}\t{}\t{}{}",
            row.count,
            errors,
            row.template,
            if spike.is_empty() {
                String::new()
            } else {
                format!("  [{spike}]")
            }
        ));
    }
    if resp.patterns.is_empty() && !resp.truncated {
        lines.push("(no templates)".into());
    }
    if resp.cursor_reset {
        lines.push(format!(
            "cursor_reset=true next_cursor={}",
            resp.next_cursor
        ));
    }
    if resp.truncated {
        lines.push(format!("truncated, {} more", resp.remaining));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Query
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct QueryOpts<'a> {
    pub query: &'a str,
    pub after: Option<u64>,
    pub offset: usize,
    pub limit: usize,
    pub dedup: bool,
    pub newest_first: bool,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_query(engine: &Engine, opts: QueryOpts<'_>) -> Result<ContractOutput<QueryResponse>> {
    let page = engine.query_page(PageQuery {
        query: opts.query,
        from_ns: None,
        to_ns: None,
        after: opts.after,
        offset: opts.offset,
        limit: opts.limit,
        token_budget: None,
        dedup: opts.dedup,
        newest_first: opts.newest_first,
    })?;

    let mut events = page.events;
    let item_reds: Vec<RedactionSummary> = if opts.redact {
        events
            .iter_mut()
            .map(redact::redact_event_preview)
            .collect()
    } else {
        Vec::new()
    };
    let orig_len = events.len();
    let base_truncated = page.truncated;
    let base_remaining = page.remaining;
    let mut truncated = base_truncated;
    let mut remaining = base_remaining;

    if let Some(budget) = opts.budget {
        let best_k = max_fitting_count(orig_len, budget, |k| {
            let dropped = orig_len.saturating_sub(k);
            let cand = QueryResponse {
                schema_version: SCHEMA_VERSION,
                total: page.total,
                offset: page.offset,
                limit: page.limit,
                truncated: base_truncated || dropped > 0,
                remaining: base_remaining.saturating_add(dropped),
                estimated_tokens: budget,
                next_cursor: page.next_cursor,
                cursor_reset: page.cursor_reset,
                redactions: RedactionSummary::sum_prefix(&item_reds, k),
                events: events[..k].to_vec(),
            };
            match opts.mode {
                BudgetMode::Json => pretty_json_tokens(&cand),
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&render_query_text(&cand)),
            }
        });
        if best_k < orig_len {
            let dropped = orig_len - best_k;
            events.truncate(best_k);
            truncated = true;
            remaining = base_remaining.saturating_add(dropped);
        }
    }

    let kept = events.len();
    let mut resp = QueryResponse {
        schema_version: SCHEMA_VERSION,
        total: page.total,
        offset: page.offset,
        limit: page.limit,
        truncated,
        remaining,
        estimated_tokens: 0,
        next_cursor: page.next_cursor,
        cursor_reset: page.cursor_reset,
        redactions: RedactionSummary::sum_prefix(&item_reds, kept),
        events,
    };

    let mut text = render_query_text(&resp);
    if matches!(opts.mode, BudgetMode::Text | BudgetMode::Mcp) {
        if let Some(budget) = opts.budget {
            if estimate_tokens(&text) > budget {
                resp.truncated = true;
                resp.remaining = resp.remaining.max(1);
                text = cap_text_hard(&text, budget);
            }
        }
    }
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => {
            resp.estimated_tokens = estimate_tokens(&text);
            let updated = render_query_text(&resp);
            if opts.budget.is_none_or(|b| estimate_tokens(&updated) <= b) {
                text = updated;
            }
            estimate_tokens(&text)
        }
    };
    Ok(ContractOutput { data: resp, text })
}

pub fn render_query_text(page: &QueryResponse) -> String {
    let mut header = format!(
        "total={} returned={} truncated={} tokens={} next_cursor={}",
        page.total,
        page.events.len(),
        page.truncated,
        page.estimated_tokens,
        page.next_cursor
    );
    if page.cursor_reset {
        header.push_str(" cursor_reset=true");
    }
    let mut lines = vec![header];
    for ev in &page.events {
        lines.push(format_event_line(ev));
    }
    if page.truncated {
        lines.push(format!(
            "truncated, {} more. Narrow the query or raise budget.",
            page.remaining
        ));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Trace
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct TraceOpts<'a> {
    pub id: &'a str,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_trace(engine: &Engine, opts: TraceOpts<'_>) -> Result<ContractOutput<TraceResponse>> {
    let mut events = engine.trace(opts.id);
    let item_reds: Vec<RedactionSummary> = if opts.redact {
        events
            .iter_mut()
            .map(redact::redact_event_preview)
            .collect()
    } else {
        Vec::new()
    };
    let total = events.len();
    let mut truncated = false;
    let mut remaining = 0usize;

    if let Some(budget) = opts.budget {
        let best_k = max_fitting_count(total, budget, |k| {
            let cand = TraceResponse {
                schema_version: SCHEMA_VERSION,
                id: opts.id.to_string(),
                total,
                truncated: k < total,
                remaining: total.saturating_sub(k),
                estimated_tokens: budget,
                redactions: RedactionSummary::sum_prefix(&item_reds, k),
                events: events[..k].to_vec(),
            };
            match opts.mode {
                BudgetMode::Json => pretty_json_tokens(&cand),
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&render_trace_text(&cand)),
            }
        });
        if best_k < total {
            events.truncate(best_k);
            truncated = true;
            remaining = total.saturating_sub(best_k);
        }
    }

    let kept = events.len();
    let mut resp = TraceResponse {
        schema_version: SCHEMA_VERSION,
        id: opts.id.to_string(),
        total,
        truncated,
        remaining,
        estimated_tokens: 0,
        redactions: RedactionSummary::sum_prefix(&item_reds, kept),
        events,
    };

    let mut text = render_trace_text(&resp);
    if matches!(opts.mode, BudgetMode::Text | BudgetMode::Mcp) {
        if let Some(budget) = opts.budget {
            if estimate_tokens(&text) > budget {
                resp.truncated = true;
                resp.remaining = resp.remaining.max(1);
                text = cap_text_hard(&text, budget);
            }
        }
    }
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&text),
    };
    Ok(ContractOutput { data: resp, text })
}

pub fn render_trace_text(resp: &TraceResponse) -> String {
    let mut lines = vec![format!("trace {} events={}", resp.id, resp.total)];
    for ev in &resp.events {
        lines.push(format_event_line(ev));
    }
    if resp.total == 0 {
        lines.push("no events carried that trace, request, or correlation id".into());
    }
    if resp.truncated {
        lines.push(format!("truncated, {} more", resp.remaining));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct ContextOpts {
    pub id: Option<u32>,
    pub file_id: Option<u32>,
    pub offset: Option<u64>,
    pub line: Option<u32>,
    pub lines: u32,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_context(
    engine: &Engine,
    opts: ContextOpts,
) -> Result<ContractOutput<ContextResponse>> {
    let mut ctx = engine.context(opts.id, opts.file_id, opts.offset, opts.line, opts.lines)?;

    let mut base_red = RedactionSummary::default();
    let mut before_reds: Vec<RedactionSummary> = Vec::with_capacity(ctx.before.len());
    let mut after_reds: Vec<RedactionSummary> = Vec::with_capacity(ctx.after.len());
    let mut stack_lines: Vec<String> = if ctx.stack.is_empty() {
        Vec::new()
    } else {
        ctx.stack.lines().map(ToOwned::to_owned).collect()
    };
    let mut stack_reds: Vec<RedactionSummary> = Vec::with_capacity(stack_lines.len());

    if opts.redact {
        base_red.merge(&redact::redact_event_preview(&mut ctx.event));
        redact::redact_string_in_place(&mut ctx.event_text, &mut base_red);
        for line in &mut ctx.before {
            let mut r = RedactionSummary::default();
            redact::redact_string_in_place(line, &mut r);
            before_reds.push(r);
        }
        for line in &mut ctx.after {
            let mut r = RedactionSummary::default();
            redact::redact_string_in_place(line, &mut r);
            after_reds.push(r);
        }
        for line in &mut stack_lines {
            let mut r = RedactionSummary::default();
            redact::redact_string_in_place(line, &mut r);
            stack_reds.push(r);
        }
        ctx.stack = stack_lines.join("\n");
    }

    let recompute_red = |base: &RedactionSummary,
                         b: &[RedactionSummary],
                         a: &[RedactionSummary],
                         st: &[RedactionSummary]| {
        let mut out = base.clone();
        for r in b.iter().chain(a.iter()).chain(st.iter()) {
            out.merge(r);
        }
        out
    };

    let mut resp = ContextResponse {
        schema_version: SCHEMA_VERSION,
        event: ctx.event,
        before: ctx.before,
        after: ctx.after,
        stack: ctx.stack,
        event_text: ctx.event_text,
        truncated: false,
        remaining: 0,
        estimated_tokens: 0,
        redactions: recompute_red(&base_red, &before_reds, &after_reds, &stack_reds),
    };

    if let Some(budget) = opts.budget {
        if opts.mode == BudgetMode::Json {
            resp.estimated_tokens = budget;
        }
        let mut pop_after_next = true;
        loop {
            let cur = match opts.mode {
                BudgetMode::Json => pretty_json_tokens(&resp),
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&render_context_text(&resp)),
            };
            if cur <= budget {
                break;
            }
            let removed = if pop_after_next && !resp.after.is_empty() {
                resp.after.pop();
                if !after_reds.is_empty() {
                    after_reds.pop();
                }
                pop_after_next = false;
                true
            } else if !resp.before.is_empty() {
                resp.before.remove(0);
                if !before_reds.is_empty() {
                    before_reds.remove(0);
                }
                pop_after_next = true;
                true
            } else if !resp.after.is_empty() {
                resp.after.pop();
                if !after_reds.is_empty() {
                    after_reds.pop();
                }
                true
            } else if !stack_lines.is_empty() {
                stack_lines.pop();
                if !stack_reds.is_empty() {
                    stack_reds.pop();
                }
                resp.stack = stack_lines.join("\n");
                true
            } else {
                false
            };
            if removed {
                resp.truncated = true;
                resp.remaining += 1;
                resp.redactions = recompute_red(&base_red, &before_reds, &after_reds, &stack_reds);
            } else {
                break;
            }
        }
    }

    let mut text = render_context_text(&resp);
    if matches!(opts.mode, BudgetMode::Text | BudgetMode::Mcp) {
        if let Some(budget) = opts.budget {
            if estimate_tokens(&text) > budget {
                resp.truncated = true;
                resp.remaining = resp.remaining.max(1);
                text = cap_text_hard(&text, budget);
            }
        }
    }
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&text),
    };
    Ok(ContractOutput { data: resp, text })
}

pub fn render_context_text(ctx: &ContextResponse) -> String {
    let ev = &ctx.event;
    let mut lines = vec![
        format!(
            "id={} seq={} file={} line={} offset={} level={} service={}",
            ev.id, ev.seq, ev.file_id, ev.line, ev.offset, ev.level, ev.service
        ),
        format!("message {}", ev.message),
        "--- before".into(),
    ];
    lines.extend(ctx.before.iter().cloned());
    lines.push("--- event".into());
    lines.push(ctx.event_text.clone());
    lines.push("--- after".into());
    lines.extend(ctx.after.iter().cloned());
    if !ctx.stack.is_empty() {
        lines.push("--- stack".into());
        lines.push(ctx.stack.clone());
    }
    lines.push("--- facets".into());
    for (k, v) in &ev.facets {
        lines.push(format!("{k}={v}"));
    }
    if ctx.truncated {
        lines.push(format!("truncated, {} more", ctx.remaining));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct MarkdownOpts {
    pub id: Option<u32>,
    pub file_id: Option<u32>,
    pub offset: Option<u64>,
    pub line: Option<u32>,
    pub lines: u32,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_markdown(
    engine: &Engine,
    opts: MarkdownOpts,
) -> Result<ContractOutput<MarkdownResponse>> {
    let mut ctx: ContextView =
        engine.context(opts.id, opts.file_id, opts.offset, opts.line, opts.lines)?;
    let mut trace: Option<(String, Vec<EventPreview>)> = engine::correlation_id_for(&ctx.event)
        .map(|cid| {
            let events = engine.trace(&cid);
            (cid, events)
        });

    let mut base_red = RedactionSummary::default();
    let mut before_reds: Vec<RedactionSummary> = Vec::with_capacity(ctx.before.len());
    let mut after_reds: Vec<RedactionSummary> = Vec::with_capacity(ctx.after.len());
    let mut stack_lines: Vec<String> = if ctx.stack.is_empty() {
        Vec::new()
    } else {
        ctx.stack.lines().map(ToOwned::to_owned).collect()
    };
    let mut stack_reds: Vec<RedactionSummary> = Vec::with_capacity(stack_lines.len());
    let mut trace_reds: Vec<RedactionSummary> = Vec::new();

    if opts.redact {
        base_red.merge(&redact::redact_event_preview(&mut ctx.event));
        redact::redact_string_in_place(&mut ctx.event_text, &mut base_red);
        for line in &mut ctx.before {
            let mut r = RedactionSummary::default();
            redact::redact_string_in_place(line, &mut r);
            before_reds.push(r);
        }
        for line in &mut ctx.after {
            let mut r = RedactionSummary::default();
            redact::redact_string_in_place(line, &mut r);
            after_reds.push(r);
        }
        for line in &mut stack_lines {
            let mut r = RedactionSummary::default();
            redact::redact_string_in_place(line, &mut r);
            stack_reds.push(r);
        }
        ctx.stack = stack_lines.join("\n");
        if let Some((cid, events)) = trace.as_mut() {
            redact::redact_string_in_place(cid, &mut base_red);
            for ev in events.iter_mut() {
                trace_reds.push(redact::redact_event_preview(ev));
            }
        }
    }

    let recompute_red = |base: &RedactionSummary,
                         b: &[RedactionSummary],
                         a: &[RedactionSummary],
                         st: &[RedactionSummary],
                         tr: &[RedactionSummary]| {
        let mut out = base.clone();
        for r in b.iter().chain(a.iter()).chain(st.iter()).chain(tr.iter()) {
            out.merge(r);
        }
        out
    };

    let mut truncated = false;
    let mut remaining = 0usize;

    let render_md = |ctx: &ContextView,
                     trace: Option<&(String, Vec<EventPreview>)>,
                     truncated: bool,
                     remaining: usize| {
        let mut md = engine::format_markdown_parts(ctx, trace);
        if truncated {
            md.push_str(&format!("\n_truncated, {remaining} more_\n"));
        }
        md
    };

    let make_resp = |ctx: &ContextView,
                     md: String,
                     truncated: bool,
                     remaining: usize,
                     redactions: RedactionSummary| {
        MarkdownResponse {
            schema_version: SCHEMA_VERSION,
            id: ctx.event.id,
            seq: ctx.event.seq,
            file_id: ctx.event.file_id,
            line: ctx.event.line,
            offset: ctx.event.offset,
            truncated,
            remaining,
            estimated_tokens: 0,
            redactions,
            markdown: md,
        }
    };

    if let Some(budget) = opts.budget {
        let mut pop_after_next = true;
        loop {
            let md = render_md(&ctx, trace.as_ref(), truncated, remaining);
            let cur_red = recompute_red(
                &base_red,
                &before_reds,
                &after_reds,
                &stack_reds,
                &trace_reds,
            );
            let cur = match opts.mode {
                BudgetMode::Json => {
                    let mut cand = make_resp(&ctx, md, truncated, remaining, cur_red);
                    cand.estimated_tokens = budget;
                    pretty_json_tokens(&cand)
                }
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&md),
            };
            if cur <= budget {
                break;
            }
            let removed = if trace
                .as_mut()
                .is_some_and(|(_, events)| events.pop().is_some())
            {
                if !trace_reds.is_empty() {
                    trace_reds.pop();
                }
                if trace.as_ref().is_some_and(|(_, events)| events.is_empty()) {
                    trace = None;
                }
                true
            } else if pop_after_next && !ctx.after.is_empty() {
                ctx.after.pop();
                if !after_reds.is_empty() {
                    after_reds.pop();
                }
                pop_after_next = false;
                true
            } else if !ctx.before.is_empty() {
                ctx.before.remove(0);
                if !before_reds.is_empty() {
                    before_reds.remove(0);
                }
                pop_after_next = true;
                true
            } else if !ctx.after.is_empty() {
                ctx.after.pop();
                if !after_reds.is_empty() {
                    after_reds.pop();
                }
                true
            } else if !stack_lines.is_empty() {
                stack_lines.pop();
                if !stack_reds.is_empty() {
                    stack_reds.pop();
                }
                ctx.stack = stack_lines.join("\n");
                true
            } else {
                false
            };
            if removed {
                truncated = true;
                remaining += 1;
            } else {
                break;
            }
        }
    }

    let mut markdown = render_md(&ctx, trace.as_ref(), truncated, remaining);
    let mut final_red = recompute_red(
        &base_red,
        &before_reds,
        &after_reds,
        &stack_reds,
        &trace_reds,
    );
    if opts.redact {
        // Final belt-and-suspenders sweep across assembled markdown (idempotent on `<redacted:...>`).
        redact::redact_string_in_place(&mut markdown, &mut final_red);
    }

    if let Some(budget) = opts.budget {
        match opts.mode {
            BudgetMode::Text | BudgetMode::Mcp => {
                if estimate_tokens(&markdown) > budget {
                    truncated = true;
                    remaining = remaining.max(1);
                    markdown = cap_text_hard(&markdown, budget);
                }
            }
            BudgetMode::Json => {
                let mut empty_resp = make_resp(
                    &ctx,
                    String::new(),
                    true,
                    remaining.max(1),
                    final_red.clone(),
                );
                empty_resp.estimated_tokens = budget;
                let overhead = pretty_json_tokens(&empty_resp);
                let mut cur_resp = make_resp(
                    &ctx,
                    markdown.clone(),
                    truncated,
                    remaining,
                    final_red.clone(),
                );
                cur_resp.estimated_tokens = budget;
                if pretty_json_tokens(&cur_resp) > budget {
                    truncated = true;
                    remaining = remaining.max(1);
                    let avail_tokens = budget.saturating_sub(overhead);
                    markdown = cap_text_hard(&markdown, avail_tokens);
                }
            }
        }
    }

    let mut resp = make_resp(&ctx, markdown.clone(), truncated, remaining, final_red);
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&markdown),
    };
    Ok(ContractOutput {
        data: resp,
        text: markdown,
    })
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct DiffOpts<'a> {
    pub left_name: &'a str,
    pub right_name: &'a str,
    pub budget: Option<usize>,
    pub mode: BudgetMode,
    pub redact: bool,
}

pub fn build_diff(
    left: &Engine,
    right: &Engine,
    opts: DiffOpts<'_>,
) -> ContractOutput<DiffResponse> {
    let mut diffs = engine::diff_templates(left, right);
    let item_reds: Vec<RedactionSummary> = if opts.redact {
        diffs
            .iter_mut()
            .map(redact::redact_template_delta)
            .collect()
    } else {
        Vec::new()
    };
    let total = diffs.len();
    let mut truncated = false;
    let mut remaining = 0usize;

    if let Some(budget) = opts.budget {
        let best_k = max_fitting_count(total, budget, |k| {
            let cand = DiffResponse {
                schema_version: SCHEMA_VERSION,
                left: opts.left_name.to_string(),
                right: opts.right_name.to_string(),
                total,
                truncated: k < total,
                remaining: total.saturating_sub(k),
                estimated_tokens: budget,
                redactions: RedactionSummary::sum_prefix(&item_reds, k),
                diffs: diffs[..k].to_vec(),
            };
            match opts.mode {
                BudgetMode::Json => pretty_json_tokens(&cand),
                BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&render_diff_text(&cand)),
            }
        });
        if best_k < total {
            diffs.truncate(best_k);
            truncated = true;
            remaining = total.saturating_sub(best_k);
        }
    }

    let kept = diffs.len();
    let mut resp = DiffResponse {
        schema_version: SCHEMA_VERSION,
        left: opts.left_name.to_string(),
        right: opts.right_name.to_string(),
        total,
        truncated,
        remaining,
        estimated_tokens: 0,
        redactions: RedactionSummary::sum_prefix(&item_reds, kept),
        diffs,
    };

    let mut text = render_diff_text(&resp);
    if matches!(opts.mode, BudgetMode::Text | BudgetMode::Mcp) {
        if let Some(budget) = opts.budget {
            if estimate_tokens(&text) > budget {
                resp.truncated = true;
                resp.remaining = resp.remaining.max(1);
                text = cap_text_hard(&text, budget);
            }
        }
    }
    resp.estimated_tokens = match opts.mode {
        BudgetMode::Json => {
            let est = pretty_json_tokens(&resp);
            resp.estimated_tokens = est;
            pretty_json_tokens(&resp)
        }
        BudgetMode::Text | BudgetMode::Mcp => estimate_tokens(&text),
    };
    ContractOutput { data: resp, text }
}

pub fn render_diff_text(resp: &DiffResponse) -> String {
    let mut lines: Vec<String> = resp
        .diffs
        .iter()
        .map(|row| {
            format!(
                "{:>6} {:>6} {:+}  {}",
                row.left, row.right, row.delta, row.template
            )
        })
        .collect();
    if resp.truncated {
        lines.push(format!("truncated, {} more", resp.remaining));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Shared formatting helpers
// ---------------------------------------------------------------------------

pub fn format_event_line(ev: &EventPreview) -> String {
    let ts = ev.ts.as_deref().unwrap_or("-");
    let svc = if ev.service.is_empty() {
        "-"
    } else {
        ev.service.as_str()
    };
    format!(
        "id={} seq={} file={} line={} offset={} {ts} {} {svc} {}",
        ev.id, ev.seq, ev.file_id, ev.line, ev.offset, ev.level, ev.message
    )
}
