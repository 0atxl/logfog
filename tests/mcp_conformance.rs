//! External MCP client conformance tests using the official `rmcp` Rust SDK
//! client over stdio (`TokioChildProcess`) against the compiled `logfog` binary.
//!
//! Exercises modern (`2026-07-28` via `server/discover`), legacy (`2025-06-18`
//! and `2024-11-05` via `initialize`), and `Auto` lifecycle negotiation across
//! every tool exported by `logfog mcp`.

use logfog::types::estimate_tokens;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    JsonObject, ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, Peer, RoleClient};
use rmcp::transport::TokioChildProcess;
use serde_json::json;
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

async fn exercise_all_tools(peer: &Peer<RoleClient>) {
    // 1. tools/list: deterministic order + read-only annotations on all 6 tools.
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
    for tool in &listed1.tools {
        let ann = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("missing annotations on {}", tool.name));
        assert_eq!(ann.read_only_hint, Some(true), "{}", tool.name);
        assert_eq!(ann.open_world_hint, Some(false), "{}", tool.name);
    }

    // 2. logfog_summary (< 500 tokens)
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

    // 4. logfog_query (valid)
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
