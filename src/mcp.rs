//! Dual-era MCP server (`2026-07-28` + legacy `initialize`) over stdio (`logfog mcp`).
//!
//! Built on the official `rmcp` SDK. Tools are read-only and share the unified
//! `crate::contract` response structs (`structuredContent` + JSON Schema 2020-12
//! `outputSchema` + concise text `content`). `logfog_summary` defaults to under
//! 500 tokens so an agent can orient itself before pulling raw lines.

use crate::contract::{
    self, BudgetMode, ContextOpts, ContextResponse, MarkdownOpts, MarkdownResponse, PatternsOpts,
    PatternsResponse, QueryOpts, QueryResponse, SummaryOpts, SummaryResponse, TraceOpts,
    TraceResponse, DEFAULT_MCP_TOOL_BUDGET, DEFAULT_SUMMARY_BUDGET,
};
use crate::engine::Engine;
use crate::types::estimate_tokens;
use crate::SharedEngine;
use anyhow::{anyhow, Result};
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    DiscoverResult, Implementation, JsonObject, ListToolsResult, MetaObject,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Clone)]
pub struct LogFogMcp {
    engine: SharedEngine,
    redact: bool,
}

impl LogFogMcp {
    pub fn new(engine: SharedEngine) -> Self {
        Self::with_redact(engine, crate::redact::redaction_enabled(false))
    }

    pub fn with_redact(engine: SharedEngine, redact: bool) -> Self {
        Self { engine, redact }
    }
}

/// Structured outcome returned by a single MCP tool execution.
#[derive(Debug, Clone)]
pub struct McpToolOutcome {
    pub text: String,
    pub structured: Value,
    pub redactions: u64,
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
        let redact = self.redact;
        let name = request.name.into_owned();
        let args = Value::Object(request.arguments.unwrap_or_default());
        let outcome = tokio::task::spawn_blocking(move || {
            let guard = engine.read();
            call_tool_structured_with_redact(&guard, &name, &args, redact)
        })
        .await
        .map_err(|err| McpError::internal_error(format!("tool worker failed: {err}"), None))?;

        let result = match outcome {
            Ok(out) => {
                let tokens = estimate_tokens(&out.text);
                let mut meta = MetaObject::new();
                meta.insert("estimated_tokens".into(), json!(tokens));
                meta.insert("redactions".into(), json!(out.redactions));
                let mut res = CallToolResult::success(vec![ContentBlock::text(out.text)]);
                res.structured_content = Some(out.structured);
                res.meta = Some(meta);
                res
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
        };
        Ok(CallToolResponse::Complete(result))
    }
}

/// Serve MCP over stdio using a dedicated Tokio runtime.
pub fn serve(engine: SharedEngine) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(serve_async(engine))
}

/// Serve MCP over stdio inside an existing Tokio runtime.
pub async fn serve_async(engine: SharedEngine) -> Result<()> {
    serve_async_with_redact(engine, crate::redact::redaction_enabled(false)).await
}

/// Serve MCP over stdio with explicit secret redaction setting.
pub async fn serve_async_with_redact(engine: SharedEngine, redact: bool) -> Result<()> {
    serve_io_with_redact(engine, rmcp::transport::stdio(), redact).await
}

/// Build a stateless Streamable HTTP MCP Tower service (`2026-07-28` + legacy JSON-RPC)
/// bound to the given loopback port and sharing `engine` with the browser explorer.
pub fn http_service(
    engine: SharedEngine,
    redact: bool,
    port: u16,
) -> StreamableHttpService<LogFogMcp, NeverSessionManager> {
    let mut cfg = StreamableHttpServerConfig::default();
    cfg.legacy_session_mode = false;
    cfg.json_response = true;
    cfg.allowed_hosts = vec![
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    cfg.allowed_origins = vec![
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        format!("http://[::1]:{port}"),
    ];
    StreamableHttpService::new(
        move || Ok(LogFogMcp::with_redact(engine.clone(), redact)),
        Arc::new(NeverSessionManager::default()),
        cfg,
    )
}

/// Serve MCP over any async reader/writer pair (used by stdio and tests).
pub async fn serve_io<R, W>(engine: SharedEngine, transport: (R, W)) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    serve_io_with_redact(engine, transport, crate::redact::redaction_enabled(false)).await
}

/// Serve MCP over any async reader/writer pair with explicit secret redaction setting.
pub async fn serve_io_with_redact<R, W>(
    engine: SharedEngine,
    transport: (R, W),
    redact: bool,
) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let handler = LogFogMcp::with_redact(engine, redact);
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
    Ok(call_tool_structured(engine, name, args)?.text)
}

pub fn call_tool_structured(engine: &Engine, name: &str, args: &Value) -> Result<McpToolOutcome> {
    call_tool_structured_with_redact(engine, name, args, crate::redact::redaction_enabled(false))
}

pub fn call_tool_structured_with_redact(
    engine: &Engine,
    name: &str,
    args: &Value,
    redact: bool,
) -> Result<McpToolOutcome> {
    match name {
        "logfog_summary" => summary_call(engine, args, redact),
        "logfog_patterns" => patterns_call(engine, args, redact),
        "logfog_query" => query_call(engine, args, redact),
        "logfog_trace" => trace_call(engine, args, redact),
        "logfog_context" => context_call(engine, args, redact),
        "logfog_markdown" => markdown_call(engine, args, redact),
        other => Err(anyhow!("unknown tool {other}")),
    }
}

fn summary_call(engine: &Engine, args: &Value, redact: bool) -> Result<McpToolOutcome> {
    let q = args.get("q").and_then(|v| v.as_str()).unwrap_or("");
    let after = args.get("after").and_then(|v| v.as_u64());
    let include_facets = args
        .get("include_facets")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_SUMMARY_BUDGET);
    let out = contract::build_summary(
        engine,
        SummaryOpts {
            query: q,
            after,
            include_facets,
            budget: Some(budget),
            mode: BudgetMode::Mcp,
            redact,
        },
    )?;
    let redactions = out.data.redactions.total;
    Ok(McpToolOutcome {
        text: out.text,
        structured: serde_json::to_value(&out.data)?,
        redactions,
    })
}

fn patterns_call(engine: &Engine, args: &Value, redact: bool) -> Result<McpToolOutcome> {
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
    let after = args.get("after").and_then(|v| v.as_u64());
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MCP_TOOL_BUDGET);
    let query = parts.join(" ");
    let out = contract::build_patterns(
        engine,
        PatternsOpts {
            query: &query,
            sort,
            after,
            limit: Some(limit),
            budget: Some(budget),
            mode: BudgetMode::Mcp,
            redact,
        },
    )?;
    let redactions = out.data.redactions.total;
    Ok(McpToolOutcome {
        text: out.text,
        structured: serde_json::to_value(&out.data)?,
        redactions,
    })
}

fn query_call(engine: &Engine, args: &Value, redact: bool) -> Result<McpToolOutcome> {
    let q = args.get("q").and_then(|v| v.as_str()).unwrap_or("");
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(40) as usize;
    let after = args.get("after").and_then(|v| v.as_u64());
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MCP_TOOL_BUDGET);
    let newest_first = args
        .get("newest_first")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let out = contract::build_query(
        engine,
        QueryOpts {
            query: q,
            after,
            offset: 0,
            limit: limit.min(200),
            dedup: true,
            newest_first,
            budget: Some(budget),
            mode: BudgetMode::Mcp,
            redact,
        },
    )?;
    let redactions = out.data.redactions.total;
    Ok(McpToolOutcome {
        text: out.text,
        structured: serde_json::to_value(&out.data)?,
        redactions,
    })
}

fn trace_call(engine: &Engine, args: &Value, redact: bool) -> Result<McpToolOutcome> {
    let id = args
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("logfog_trace requires id"))?;
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MCP_TOOL_BUDGET);
    let out = contract::build_trace(
        engine,
        TraceOpts {
            id,
            budget: Some(budget),
            mode: BudgetMode::Mcp,
            redact,
        },
    )?;
    let redactions = out.data.redactions.total;
    Ok(McpToolOutcome {
        text: out.text,
        structured: serde_json::to_value(&out.data)?,
        redactions,
    })
}

fn context_call(engine: &Engine, args: &Value, redact: bool) -> Result<McpToolOutcome> {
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
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MCP_TOOL_BUDGET);
    let out = contract::build_context(
        engine,
        ContextOpts {
            id,
            file_id,
            offset,
            line,
            lines: n,
            budget: Some(budget),
            mode: BudgetMode::Mcp,
            redact,
        },
    )?;
    let redactions = out.data.redactions.total;
    Ok(McpToolOutcome {
        text: out.text,
        structured: serde_json::to_value(&out.data)?,
        redactions,
    })
}

fn markdown_call(engine: &Engine, args: &Value, redact: bool) -> Result<McpToolOutcome> {
    let id = args
        .get("id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("logfog_markdown requires id"))? as u32;
    let n = args.get("lines").and_then(|v| v.as_u64()).unwrap_or(20) as u32;
    let budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MCP_TOOL_BUDGET);
    let out = contract::build_markdown(
        engine,
        MarkdownOpts {
            id: Some(id),
            file_id: None,
            offset: None,
            line: None,
            lines: n,
            budget: Some(budget),
            mode: BudgetMode::Mcp,
            redact,
        },
    )?;
    let redactions = out.data.redactions.total;
    Ok(McpToolOutcome {
        text: out.text,
        structured: serde_json::to_value(&out.data)?,
        redactions,
    })
}

pub fn summary_token_guard(engine: &Engine) -> Result<(SummaryResponse, String)> {
    let out = contract::build_summary(
        engine,
        SummaryOpts {
            query: "",
            after: None,
            include_facets: false,
            budget: Some(DEFAULT_SUMMARY_BUDGET),
            mode: BudgetMode::Mcp,
            redact: true,
        },
    )?;
    Ok((out.data, out.text))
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
            "Totals, time span, severity breakdown, top 10 error templates, and anomaly windows. Under 500 tokens by default.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "q": { "type": "string", "description": "Optional filter using LogFog query syntax" },
                    "after": { "type": "integer", "minimum": 0, "description": "Only summarize events with monotonic seq > after" },
                    "include_facets": { "type": "boolean", "description": "Include Space-Saving heavy-hitter top facets (default false)" },
                    "token_budget": { "type": "integer", "minimum": 1, "description": "Maximum response token budget (default 500)" }
                },
                "additionalProperties": false
            })),
        )
        .with_raw_output_schema(contract::output_schema::<SummaryResponse>())
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_patterns",
            "Drain templates with counts, severity, and spike notes. Filter with level, service, q, or after cursor.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "level": { "type": "string" },
                    "service": { "type": "string" },
                    "q": { "type": "string" },
                    "sort": { "type": "string", "enum": ["count", "spike", "rare"] },
                    "limit": { "type": "integer", "minimum": 1 },
                    "after": { "type": "integer", "minimum": 0 },
                    "token_budget": { "type": "integer", "minimum": 1 }
                },
                "additionalProperties": false
            })),
        )
        .with_raw_output_schema(contract::output_schema::<PatternsResponse>())
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_query",
            "Facet, regex, and time query. Results are deduplicated and capped by line count and token budget.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "q": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1 },
                    "after": { "type": "integer", "minimum": 0 },
                    "token_budget": { "type": "integer", "minimum": 1 },
                    "newest_first": { "type": "boolean" }
                },
                "additionalProperties": false
            })),
        )
        .with_raw_output_schema(contract::output_schema::<QueryResponse>())
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_trace",
            "Chronological cross-service lifecycle for a trace_id, request_id, span_id, or correlation_id.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "token_budget": { "type": "integer", "minimum": 1 }
                },
                "required": ["id"],
                "additionalProperties": false
            })),
        )
        .with_raw_output_schema(contract::output_schema::<TraceResponse>())
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_context",
            "±N lines around an event plus the full folded stack. Address it by id, or by file_id plus line or offset.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "minimum": 0 },
                    "file_id": { "type": "integer", "minimum": 0 },
                    "line": { "type": "integer", "minimum": 1 },
                    "offset": { "type": "integer", "minimum": 0 },
                    "lines": { "type": "integer", "minimum": 0 },
                    "token_budget": { "type": "integer", "minimum": 1 }
                },
                "additionalProperties": false
            })),
        )
        .with_raw_output_schema(contract::output_schema::<ContextResponse>())
        .with_annotations(ann.clone()),
        Tool::new(
            "logfog_markdown",
            "Markdown for one event: folded stack, ±N context lines, and correlated trace lines. Use the id from logfog_query.",
            schema_obj(json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "minimum": 0 },
                    "lines": { "type": "integer", "minimum": 0 },
                    "token_budget": { "type": "integer", "minimum": 1 }
                },
                "required": ["id"],
                "additionalProperties": false
            })),
        )
        .with_raw_output_schema(contract::output_schema::<MarkdownResponse>())
        .with_annotations(ann),
    ]
}
