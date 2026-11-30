//! Dual-era MCP server (`2026-07-28` + legacy `initialize`) over stdio (`logfog mcp`).
//!
//! Built on the official `rmcp` SDK. Tools are read-only and return counts,
//! templates, and token-budgeted lines. `logfog_summary` stays under 500 tokens
//! so an agent can orient itself before pulling raw lines.

use crate::engine::{render_summary, ContextView, Engine, EventPreview, PatternRow, Summary};
use crate::types::estimate_tokens;
use anyhow::{anyhow, Result};
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    DiscoverResult, Implementation, JsonObject, ListToolsResult, MetaObject,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Clone)]
pub struct LogFogMcp {
    engine: Arc<RwLock<Engine>>,
}

impl LogFogMcp {
    pub fn new(engine: Arc<RwLock<Engine>>) -> Self {
        Self { engine }
    }
}

impl ServerHandler for LogFogMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("logfog", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Read-only structured log explorer. Start with logfog_summary, then logfog_patterns, then logfog_query or logfog_trace, and follow up with logfog_context or logfog_markdown using the event id.",
            )
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, McpError> {
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(3_600_000)
        .with_cache_scope(CacheScope::Public))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tool_defs())
            .with_ttl_ms(3_600_000)
            .with_cache_scope(CacheScope::Public))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let engine = self.engine.clone();
        let name = request.name.into_owned();
        let args = Value::Object(request.arguments.unwrap_or_default());
        let outcome = tokio::task::spawn_blocking(move || {
            let guard = engine.read().unwrap_or_else(|err| err.into_inner());
            call_tool_text(&guard, &name, &args)
        })
        .await
        .map_err(|err| McpError::internal_error(format!("tool worker failed: {err}"), None))?;

        let result = match outcome {
            Ok(text) => {
                let tokens = estimate_tokens(&text);
                let mut meta = MetaObject::new();
                meta.insert("estimated_tokens".into(), json!(tokens));
                let mut res = CallToolResult::success(vec![ContentBlock::text(text)]);
                res.meta = Some(meta);
                res
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
        };
        Ok(CallToolResponse::Complete(result))
    }
}

/// Serve MCP over stdio using a dedicated Tokio runtime.
pub fn serve(engine: Arc<RwLock<Engine>>) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(serve_async(engine))
}

/// Serve MCP over stdio inside an existing Tokio runtime.
pub async fn serve_async(engine: Arc<RwLock<Engine>>) -> Result<()> {
    serve_io(engine, rmcp::transport::stdio()).await
}

/// Serve MCP over any async reader/writer pair (used by stdio and tests).
pub async fn serve_io<R, W>(engine: Arc<RwLock<Engine>>, transport: (R, W)) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let handler = LogFogMcp::new(engine);
    match rmcp::serve_server(handler, transport).await {
        Ok(running) => {
            let _ = running.waiting().await;
            Ok(())
        }
        Err(ServerInitializeError::ConnectionClosed(_)) => Ok(()),
        Err(err) => Err(anyhow!("mcp server error: {err}")),
    }
}

pub fn call_tool_text(engine: &Engine, name: &str, args: &Value) -> Result<String> {
    match name {
        "logfog_summary" => {
            let q = args.get("q").and_then(|v| v.as_str()).unwrap_or("");
            engine.summary_text(q, 500)
        }
        "logfog_patterns" => patterns_text(engine, args),
        "logfog_query" => query_text(engine, args),
        "logfog_trace" => trace_text(engine, args),
        "logfog_context" => context_text(engine, args),
        "logfog_markdown" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow!("logfog_markdown requires id"))? as u32;
            let n = args.get("lines").and_then(|v| v.as_u64()).unwrap_or(20) as u32;
            crate::engine::to_markdown(engine, id, n)
        }
        other => Err(anyhow!("unknown tool {other}")),
    }
}

fn patterns_text(engine: &Engine, args: &Value) -> Result<String> {
    let level = args.get("level").and_then(|v| v.as_str());
    let service = args.get("service").and_then(|v| v.as_str());
    let mut parts = Vec::new();
    if let Some(level) = level {
        parts.push(format!("level:{level}"));
    }
    if let Some(service) = service {
        parts.push(format!("service:{service}"));
    }
    if let Some(q) = args.get("q").and_then(|v| v.as_str()) {
        parts.push(q.to_string());
    }
    let sort = args.get("sort").and_then(|v| v.as_str()).unwrap_or("count");
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
    let rows = engine.patterns(&parts.join(" "), sort)?;
    Ok(render_patterns(&rows, limit))
}

fn query_text(engine: &Engine, args: &Value) -> Result<String> {
    let q = args.get("q").and_then(|v| v.as_str()).unwrap_or("");
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(40) as usize;
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .unwrap_or(2_000) as usize;
    let page = engine.query_page(crate::engine::PageQuery {
        query: q,
        from_ns: None,
        to_ns: None,
        offset: 0,
        limit: limit.min(200),
        token_budget: Some(budget),
        dedup: true,
        newest_first: args
            .get("newest_first")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
    })?;
    let mut lines = vec![format!(
        "total={} returned={} truncated={} tokens={}",
        page.total,
        page.events.len(),
        page.truncated,
        page.estimated_tokens
    )];
    for ev in &page.events {
        lines.push(format_event_line(ev));
    }
    if page.truncated {
        lines.push(format!(
            "truncated, {} more. Narrow the query or raise token_budget.",
            page.remaining
        ));
    }
    Ok(cap_tokens(&lines.join("\n"), budget))
}

fn trace_text(engine: &Engine, args: &Value) -> Result<String> {
    let id = args
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("logfog_trace requires id"))?;
    let events = engine.trace(id);
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .unwrap_or(2_000) as usize;
    let mut lines = vec![format!("trace {id} events={}", events.len())];
    for ev in &events {
        lines.push(format_event_line(ev));
    }
    if events.is_empty() {
        lines.push("no events carried that trace, request, or correlation id".into());
    }
    Ok(cap_tokens(&lines.join("\n"), budget))
}

fn context_text(engine: &Engine, args: &Value) -> Result<String> {
    let id = args.get("id").and_then(|v| v.as_u64()).map(|n| n as u32);
    let file_id = args
        .get("file_id")
        .and_then(|v| v.as_u64())
        .map(|n| n as u32);
    let offset = args.get("offset").and_then(|v| v.as_u64());
    let line = args.get("line").and_then(|v| v.as_u64()).map(|n| n as u32);
    let n = args
        .get("lines")
        .or_else(|| args.get("n"))
        .and_then(|v| v.as_u64())
        .unwrap_or(20) as u32;
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .unwrap_or(2_000) as usize;
    let ctx = engine.context(id, file_id, offset, line, n)?;
    Ok(cap_tokens(&render_context(&ctx), budget))
}

fn format_event_line(ev: &EventPreview) -> String {
    let ts = ev.ts.clone().unwrap_or_else(|| "-".into());
    let svc = if ev.service.is_empty() {
        "-".into()
    } else {
        ev.service.clone()
    };
    format!(
        "id={} file={} line={} offset={} {ts} {} {svc} {}",
        ev.id, ev.file_id, ev.line, ev.offset, ev.level, ev.message
    )
}

fn render_patterns(rows: &[PatternRow], limit: usize) -> String {
    let mut lines = vec!["count\terrors\ttemplate".into()];
    for row in rows.iter().take(limit) {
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
    if rows.is_empty() {
        lines.push("(no templates)".into());
    }
    lines.join("\n")
}

fn render_context(ctx: &ContextView) -> String {
    let ev = &ctx.event;
    let mut lines = vec![
        format!(
            "id={} file={} line={} offset={} level={} service={}",
            ev.id, ev.file_id, ev.line, ev.offset, ev.level, ev.service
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
    lines.join("\n")
}

fn cap_tokens(text: &str, max_tokens: usize) -> String {
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }
    let mut end = max_tokens.saturating_mul(4).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = text[..end].to_string();
    clipped.push_str("\n…truncated");
    clipped
}

pub fn summary_token_guard(engine: &Engine) -> Result<(Summary, String)> {
    let summary = engine.summary("")?;
    let text = render_summary(&summary, 500);
    Ok((summary, text))
}

fn readonly_annotations() -> ToolAnnotations {
    ToolAnnotations::new().read_only(true).open_world(false)
}

fn schema_obj(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    }
}

pub fn tool_defs() -> Vec<Tool> {
    let ann = readonly_annotations();
    vec![
        Tool::new(
            "logfog_summary",
            "Totals, time span, severity breakdown, top 10 error templates, and anomaly windows. Under 500 tokens.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "q": { "type": "string", "description": "Optional filter using LogFog query syntax" }
                },
                "additionalProperties": false
            })),
        )
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_patterns",
            "Drain templates with counts, severity, and spike notes. Filter with level, service, or q.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "level": { "type": "string" },
                    "service": { "type": "string" },
                    "q": { "type": "string" },
                    "sort": { "type": "string", "enum": ["count", "spike", "rare"] },
                    "limit": { "type": "integer" }
                },
                "additionalProperties": false
            })),
        )
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_query",
            "Facet, regex, and time query. Results are deduplicated and capped by line count and token budget.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "q": { "type": "string" },
                    "limit": { "type": "integer" },
                    "token_budget": { "type": "integer" },
                    "newest_first": { "type": "boolean" }
                },
                "additionalProperties": false
            })),
        )
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_trace",
            "Chronological cross-service lifecycle for a trace_id, request_id, span_id, or correlation_id.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "token_budget": { "type": "integer" }
                },
                "required": ["id"],
                "additionalProperties": false
            })),
        )
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_context",
            "±N lines around an event plus the full folded stack. Address it by id, or by file_id plus line or offset.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "file_id": { "type": "integer" },
                    "line": { "type": "integer" },
                    "offset": { "type": "integer" },
                    "lines": { "type": "integer" },
                    "token_budget": { "type": "integer" }
                },
                "additionalProperties": false
            })),
        )
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_markdown",
            "Markdown for one event: folded stack, ±N context lines, and correlated trace lines. Use the id from logfog_query.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "lines": { "type": "integer" }
                },
                "required": ["id"],
                "additionalProperties": false
            })),
        )
        .with_annotations(ann),
    ]
}
