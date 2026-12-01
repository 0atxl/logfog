//! External MCP client conformance tests using the official `rmcp` Rust SDK
//! client over stdio (`TokioChildProcess`) against the compiled `logfog` binary.
//!
//! Exercises modern (`2026-07-28` via `server/discover`), legacy (`2025-06-18`
//! and `2024-11-05` via `initialize`), and `Auto` lifecycle negotiation across
//! every tool exported by `logfog mcp`.

use logfog::contract::{
    ContextResponse, MarkdownResponse, PatternsResponse, QueryResponse, SummaryResponse,
    TraceResponse, SCHEMA_VERSION,
};
use logfog::types::estimate_tokens;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    JsonObject, ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, Peer, RoleClient};
use rmcp::transport::TokioChildProcess;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::process::Command;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn spawn_logfog_mcp(fixture_name: &str) -> TokioChildProcess {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_logfog"));
    cmd.arg("mcp").arg(fixture(fixture_name));
    TokioChildProcess::new(cmd).expect("spawn logfog mcp child")
}

fn args_obj(val: serde_json::Value) -> JsonObject {
    val.as_object().cloned().expect("JSON object args")
}

fn first_text(res: &CallToolResult) -> &str {
    res.content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
        .expect("expected text content block")
}

fn parse_first_event_id(text: &str) -> u64 {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("id=") {
            if let Some(num) = rest.split_whitespace().next() {
                if let Ok(id) = num.parse::<u64>() {
                    return id;
                }
            }
        }
    }
    panic!("no event id= found in output:\n{text}");
}

/// Validates a JSON value against a Draft 2020-12 JSON Schema emitted by `outputSchema`
/// (`$defs`/`$ref`, `type`, `anyOf`, `properties`, `required`, `additionalProperties`,
/// `items`, `minimum`, `maximum`, `enum`).
fn validate_against_schema(root: &Value, schema: &Value, value: &Value, path: &str) {
    let resolved = if let Some(ref_str) = schema.get("$ref").and_then(|v| v.as_str()) {
        let name = ref_str
            .strip_prefix("#/$defs/")
            .unwrap_or_else(|| panic!("{path}: unsupported $ref {ref_str}"));
        root.get("$defs")
            .and_then(|d| d.get(name))
            .unwrap_or_else(|| panic!("{path}: missing $defs/{name}"))
    } else {
        schema
    };

    if let Some(branches) = resolved.get("anyOf").and_then(|v| v.as_array()) {
        let ok = branches.iter().any(|b| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                validate_against_schema(root, b, value, path);
            }))
            .is_ok()
        });
        assert!(
            ok,
            "{path}: value {value} matched none of anyOf branches {branches:?}"
        );
        return;
    }

    if let Some(expected_type) = resolved.get("type") {
        let allowed: Vec<&str> = match expected_type {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(|v| v.as_str()).collect(),
            other => panic!("{path}: unexpected schema type {other}"),
        };
        let actual_ok = allowed.iter().any(|t| match *t {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "null" => value.is_null(),
            _ => false,
        });
        assert!(actual_ok, "{path}: expected type {allowed:?}, got {value}");
    }

    if let Some(enum_vals) = resolved.get("enum").and_then(|v| v.as_array()) {
        assert!(
            enum_vals.contains(value),
            "{path}: value {value} not in enum {enum_vals:?}"
        );
    }

    if let Some(min) = resolved.get("minimum").and_then(|v| v.as_f64()) {
        if let Some(n) = value.as_f64() {
            assert!(n >= min, "{path}: {n} < minimum {min}");
        }
    }
    if let Some(max) = resolved.get("maximum").and_then(|v| v.as_f64()) {
        if let Some(n) = value.as_f64() {
            assert!(n <= max, "{path}: {n} > maximum {max}");
        }
    }

    if let Some(obj) = value.as_object() {
        if let Some(reqs) = resolved.get("required").and_then(|v| v.as_array()) {
            for r in reqs {
                let key = r.as_str().unwrap();
                assert!(
                    obj.contains_key(key),
                    "{path}: missing required property '{key}' in {value}"
                );
            }
        }
        let props = resolved.get("properties").and_then(|v| v.as_object());
        let addl = resolved.get("additionalProperties");
        for (k, v) in obj {
            let child_path = format!("{path}.{k}");
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                validate_against_schema(root, prop_schema, v, &child_path);
            } else if let Some(addl_schema) = addl {
                if addl_schema == &Value::Bool(false) {
                    panic!("{child_path}: additional property not allowed");
                } else if addl_schema.is_object() {
                    validate_against_schema(root, addl_schema, v, &child_path);
                }
            }
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(item_schema) = resolved.get("items") {
            for (idx, item) in arr.iter().enumerate() {
                validate_against_schema(root, item_schema, item, &format!("{path}[{idx}]"));
            }
        }
    }
}

fn assert_structured<T: serde::de::DeserializeOwned>(
    res: &CallToolResult,
    schemas: &HashMap<String, Value>,
    tool_name: &str,
) -> T {
    let schema = schemas
        .get(tool_name)
        .unwrap_or_else(|| panic!("missing outputSchema for {tool_name}"));
    let structured = res
        .structured_content
        .as_ref()
        .unwrap_or_else(|| panic!("missing structuredContent on {tool_name}: {res:?}"));
    assert_eq!(
        structured["schema_version"], SCHEMA_VERSION,
        "{tool_name} structuredContent missing schema_version"
    );
    validate_against_schema(schema, schema, structured, tool_name);
    serde_json::from_value(structured.clone())
        .unwrap_or_else(|e| panic!("{tool_name} structuredContent deserialize failed: {e}"))
}

async fn exercise_all_tools(peer: &Peer<RoleClient>) {
    // 1. tools/list: deterministic order, read-only annotations, and Draft 2020-12 outputSchema on all 6 tools.
    let listed1 = peer.list_tools(None).await.expect("list_tools #1");
    let listed2 = peer.list_tools(None).await.expect("list_tools #2");
    let names1: Vec<&str> = listed1.tools.iter().map(|t| t.name.as_ref()).collect();
    let names2: Vec<&str> = listed2.tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names1, names2, "tools/list order must be deterministic");
    assert_eq!(
        names1,
        vec![
            "logfog_summary",
            "logfog_patterns",
            "logfog_query",
            "logfog_trace",
            "logfog_context",
            "logfog_markdown",
        ]
    );
    let mut schemas = HashMap::new();
    for tool in &listed1.tools {
        let ann = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("missing annotations on {}", tool.name));
        assert_eq!(ann.read_only_hint, Some(true), "{}", tool.name);
        assert_eq!(ann.open_world_hint, Some(false), "{}", tool.name);
        let out_schema = tool
            .output_schema
            .as_ref()
            .unwrap_or_else(|| panic!("missing outputSchema on {}", tool.name));
        let out_val = Value::Object(out_schema.as_ref().clone());
        assert_eq!(out_val["type"], "object", "{}", tool.name);
        assert!(
            out_val["$schema"]
                .as_str()
                .is_some_and(|s| s.contains("2020-12")),
            "expected Draft 2020-12 schema on {}: {out_val}",
            tool.name
        );
        schemas.insert(tool.name.to_string(), out_val);
    }

    // 2. logfog_summary (< 500 tokens + structuredContent validated against outputSchema)
    let summary = peer
        .call_tool(CallToolRequestParams::new("logfog_summary").with_arguments(args_obj(json!({}))))
        .await
        .expect("call logfog_summary");
    assert_ne!(summary.is_error, Some(true), "{summary:?}");
    let summary_text = first_text(&summary);
    assert!(summary_text.contains("events 242"), "{summary_text}");
    assert!(
        summary_text.contains("top_error_templates"),
        "{summary_text}"
    );
    assert!(
        estimate_tokens(summary_text) < 500,
        "summary exceeded 500 tokens: {}",
        estimate_tokens(summary_text)
    );
    let summary_data: SummaryResponse = assert_structured(&summary, &schemas, "logfog_summary");
    assert_eq!(summary_data.total, 242);
    assert_eq!(summary_data.next_cursor, 242);

    // 3. logfog_patterns
    let patterns = peer
        .call_tool(
            CallToolRequestParams::new("logfog_patterns")
                .with_arguments(args_obj(json!({"sort": "rare", "limit": 5}))),
        )
        .await
        .expect("call logfog_patterns");
    assert_ne!(patterns.is_error, Some(true), "{patterns:?}");
    let patterns_text = first_text(&patterns);
    assert!(
        patterns_text.contains("count\terrors\ttemplate"),
        "{patterns_text}"
    );
    let patterns_data: PatternsResponse = assert_structured(&patterns, &schemas, "logfog_patterns");
    assert!(patterns_data.patterns.len() <= 5);
    assert_eq!(patterns_data.next_cursor, 242);

    // 4. logfog_query (valid + after cursor + token_budget)
    let query = peer
        .call_tool(
            CallToolRequestParams::new("logfog_query")
                .with_arguments(args_obj(json!({"q": "level:error", "limit": 10}))),
        )
        .await
        .expect("call logfog_query");
    assert_ne!(query.is_error, Some(true), "{query:?}");
    let query_text = first_text(&query);
    assert!(query_text.contains("total=31"), "{query_text}");
    let event_id = parse_first_event_id(query_text);
    let query_data: QueryResponse = assert_structured(&query, &schemas, "logfog_query");
    assert_eq!(query_data.total, 31);
    assert_eq!(query_data.next_cursor, 242);
    assert_eq!(query_data.events[0].id as u64, event_id);
    assert_eq!(query_data.events[0].seq, event_id + 1);

    let budgeted_query = peer
        .call_tool(
            CallToolRequestParams::new("logfog_query").with_arguments(args_obj(json!({
                "q": "level:error",
                "limit": 40,
                "token_budget": 120,
                "after": 100
            }))),
        )
        .await
        .expect("call budgeted logfog_query");
    assert_ne!(budgeted_query.is_error, Some(true), "{budgeted_query:?}");
    let bq_text = first_text(&budgeted_query);
    assert!(
        estimate_tokens(bq_text) <= 125,
        "budgeted query exceeded budget: {}",
        estimate_tokens(bq_text)
    );
    let bq_data: QueryResponse = assert_structured(&budgeted_query, &schemas, "logfog_query");
    assert!(bq_data.events.iter().all(|e| e.seq > 100));
    assert_eq!(bq_data.next_cursor, 242);

    // 5. logfog_trace
    let trace = peer
        .call_tool(
            CallToolRequestParams::new("logfog_trace")
                .with_arguments(args_obj(json!({"id": "tr-0"}))),
        )
        .await
        .expect("call logfog_trace");
    assert_ne!(trace.is_error, Some(true), "{trace:?}");
    let trace_text = first_text(&trace);
    assert!(trace_text.contains("trace tr-0 events=2"), "{trace_text}");
    assert!(trace_text.contains("id="), "{trace_text}");
    let trace_data: TraceResponse = assert_structured(&trace, &schemas, "logfog_trace");
    assert_eq!(trace_data.total, 2);

    // 6. logfog_context
    let ctx = peer
        .call_tool(
            CallToolRequestParams::new("logfog_context")
                .with_arguments(args_obj(json!({"id": event_id, "lines": 3}))),
        )
        .await
        .expect("call logfog_context");
    assert_ne!(ctx.is_error, Some(true), "{ctx:?}");
    let ctx_text = first_text(&ctx);
    assert!(ctx_text.contains("--- event"), "{ctx_text}");
    assert!(ctx_text.contains(&format!("id={event_id} ")), "{ctx_text}");
    let ctx_data: ContextResponse = assert_structured(&ctx, &schemas, "logfog_context");
    assert_eq!(ctx_data.event.id as u64, event_id);

    // 7. logfog_markdown
    let md = peer
        .call_tool(
            CallToolRequestParams::new("logfog_markdown")
                .with_arguments(args_obj(json!({"id": event_id, "lines": 3}))),
        )
        .await
        .expect("call logfog_markdown");
    assert_ne!(md.is_error, Some(true), "{md:?}");
    let md_text = first_text(&md);
    assert!(md_text.starts_with("## "), "{md_text}");
    assert!(md_text.contains("### context"), "{md_text}");
    let md_data: MarkdownResponse = assert_structured(&md, &schemas, "logfog_markdown");
    assert_eq!(md_data.id as u64, event_id);
    assert_eq!(md_data.markdown, md_text);

    // 8. Tool failures must return isError: true (not a JSON-RPC protocol error).
    let invalid = peer
        .call_tool(
            CallToolRequestParams::new("logfog_query")
                .with_arguments(args_obj(json!({"q": "status:>=notanum"}))),
        )
        .await
        .expect("invalid query should return tool result, not JSON-RPC error");
    assert_eq!(invalid.is_error, Some(true), "{invalid:?}");

    let unknown = peer
        .call_tool(
            CallToolRequestParams::new("logfog_does_not_exist").with_arguments(args_obj(json!({}))),
        )
        .await
        .expect("unknown tool should return tool result, not JSON-RPC error");
    assert_eq!(unknown.is_error, Some(true), "{unknown:?}");
}

#[tokio::test]
async fn rmcp_client_modern_2026_07_28_discover_and_all_tools() {
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("logfog-conformance-modern", "1.0.0"),
    );
    let transport = spawn_logfog_mcp("demo.log");
    let service = config
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("modern discover handshake");

    let peer_info = service.peer().peer_info().expect("server info");
    assert_eq!(peer_info.protocol_version, ProtocolVersion::V_2026_07_28);
    assert_eq!(
        peer_info.server_info.as_ref().map(|s| s.name.as_str()),
        Some("logfog")
    );

    exercise_all_tools(service.peer()).await;
    service.cancel().await.expect("shutdown modern client");
}

#[tokio::test]
async fn rmcp_client_legacy_2025_06_18_initialize_and_all_tools() {
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("logfog-conformance-legacy", "1.0.0"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_06_18);
    let transport = spawn_logfog_mcp("demo.log");
    let service = config
        .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize)
        .await
        .expect("legacy 2025-06-18 initialize handshake");

    let peer_info = service.peer().peer_info().expect("server info");
    assert_eq!(peer_info.protocol_version, ProtocolVersion::V_2025_06_18);
    assert_eq!(
        peer_info.server_info.as_ref().map(|s| s.name.as_str()),
        Some("logfog")
    );

    exercise_all_tools(service.peer()).await;
    service.cancel().await.expect("shutdown legacy client");
}

#[tokio::test]
async fn rmcp_client_legacy_2024_11_05_initialize() {
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("logfog-conformance-legacy-2024", "1.0.0"),
    )
    .with_protocol_version(ProtocolVersion::V_2024_11_05);
    let transport = spawn_logfog_mcp("demo.log");
    let service = config
        .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize)
        .await
        .expect("legacy 2024-11-05 initialize handshake");

    let peer_info = service.peer().peer_info().expect("server info");
    assert_eq!(peer_info.protocol_version, ProtocolVersion::V_2024_11_05);
    let listed = service.peer().list_tools(None).await.expect("list_tools");
    assert_eq!(listed.tools.len(), 6);
    service.cancel().await.expect("shutdown 2024-11-05 client");
}

#[tokio::test]
async fn rmcp_client_auto_probe_selects_2026_07_28() {
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("logfog-conformance-auto", "1.0.0"),
    );
    let transport = spawn_logfog_mcp("demo.log");
    let service = config
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        )
        .await
        .expect("auto discover handshake");

    let peer_info = service.peer().peer_info().expect("server info");
    assert_eq!(peer_info.protocol_version, ProtocolVersion::V_2026_07_28);
    exercise_all_tools(service.peer()).await;
    service.cancel().await.expect("shutdown auto client");
}
