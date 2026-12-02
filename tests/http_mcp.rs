use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use logfog::engine::Engine;
use logfog::mcp;
use logfog::session::SessionStore;
use logfog::shared_engine;
use logfog::types::estimate_tokens;
use logfog::web::{router, AppState};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast;
use tower::ServiceExt;

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn app() -> (tempfile::TempDir, axum::Router) {
    let mut engine = Engine::new();
    engine.ingest_path(&fixture("query.log"), false).unwrap();
    let dir = tempdir().unwrap();
    let session = SessionStore::open(&dir.path().join("session.sqlite")).unwrap();
    session.set_meta("fixture", "query.log").unwrap();
    let (tx, _rx) = broadcast::channel(16);
    let state = AppState {
        engine: shared_engine(engine),
        session: Arc::new(session),
        tx,
        token: "test-token".into(),
        port: 7474,
        redact_markdown: true,
        enable_mcp: false,
    };
    (dir, router(state))
}

fn authed(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("host", "127.0.0.1:7474")
        .header("x-logfog-token", "test-token")
        .body(Body::empty())
        .unwrap()
}

async fn get_json(app: &axum::Router, uri: &str) -> Value {
    let res = app.clone().oneshot(authed(uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{uri}");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn http_endpoints() {
    let (_dir, app) = app();
    let summary = get_json(&app, "/api/summary").await;
    assert!(summary["total"].as_u64().unwrap() >= 5);
    assert!(summary["levels"]["error"].as_u64().unwrap() >= 1);

    let query = get_json(&app, "/api/query?q=level%3Aerror").await;
    assert_eq!(query["total"].as_u64().unwrap(), 3);

    let ranged = get_json(&app, "/api/query?q=status%3A%3E%3D500").await;
    assert_eq!(ranged["total"].as_u64().unwrap(), 2);

    let patterns = get_json(&app, "/api/patterns").await;
    assert!(patterns["patterns"].as_array().unwrap().len() >= 2);

    let facets = get_json(&app, "/api/facets").await;
    let keys: Vec<&str> = facets["facets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["key"].as_str())
        .collect();
    assert!(keys.contains(&"service"), "{keys:?}");
    assert!(keys.contains(&"level"), "{keys:?}");

    let ctx = get_json(&app, "/api/context?file_id=0&offset=0&n=20").await;
    assert!(ctx["event"]["message"]
        .as_str()
        .unwrap()
        .contains("timeout"));
    assert!(ctx["event_text"].as_str().is_some());

    let hist = get_json(&app, "/api/histogram?buckets=8").await;
    assert!(!hist["buckets"].as_array().unwrap().is_empty());

    let trace = get_json(&app, "/api/trace?id=abc").await;
    assert_eq!(trace["events"].as_array().unwrap().len(), 1);

    let res = app.clone().oneshot(authed("/api/stream")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ctype = res.headers().get("content-type").unwrap().to_str().unwrap();
    assert!(ctype.starts_with("text/event-stream"), "{ctype}");

    let bookmark = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/bookmarks")
                .header("host", "127.0.0.1:7474")
                .header("x-logfog-token", "test-token")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"label":"errors","query":"level:error"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bookmark.status(), StatusCode::CREATED);
    assert!(bookmark
        .headers()
        .get("access-control-allow-origin")
        .is_none());

    let bad_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/summary")
                .header("host", "evil.example")
                .header("x-logfog-token", "test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    let cross = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/summary")
                .header("host", "127.0.0.1:7474")
                .header("origin", "https://evil.example")
                .header("x-logfog-token", "test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    assert!(cross.headers().get("access-control-allow-origin").is_none());

    let listed = get_json(&app, "/api/bookmarks").await;
    assert_eq!(listed.as_array().unwrap()[0]["label"], "errors");

    let app_js_res = app.clone().oneshot(authed("/app.js")).await.unwrap();
    assert_eq!(app_js_res.status(), StatusCode::OK);
    let app_js = String::from_utf8(
        app_js_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        app_js.contains(r#"id="sort-spike""#),
        "Patterns tab must render sort-spike button"
    );
    assert!(
        app_js.contains(".map(escapeHtml)"),
        "loadSummary must escape sources"
    );
}

#[test]
fn random_token_is_nonzero_and_unique() {
    let a = logfog::web::random_token().unwrap();
    let b = logfog::web::random_token().unwrap();
    assert_eq!(a.len(), 32);
    assert_ne!(a, "00000000000000000000000000000000");
    assert_ne!(a, b);
}

fn modern_meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": { "name": "test-client", "version": "0.1" },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

async fn send_recv(
    writer: &mut tokio::io::DuplexStream,
    reader: &mut BufReader<tokio::io::DuplexStream>,
    msg: Value,
) -> Value {
    let mut line = serde_json::to_string(&msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
    let mut buf = String::new();
    reader.read_line(&mut buf).await.unwrap();
    assert!(
        !buf.to_ascii_lowercase().contains("content-length"),
        "stdio must be newline JSON, got {buf}"
    );
    serde_json::from_str(buf.trim()).expect(&buf)
}

#[tokio::test]
async fn mcp_modern_2026_07_28_round_trip() {
    let mut engine = Engine::new();
    engine.ingest_path(&fixture("query.log"), false).unwrap();
    let shared = shared_engine(engine);

    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(mcp::serve_io(shared, (server_rx, server_tx)));
    let mut reader = BufReader::new(client_rx);

    let discover = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    )
    .await;
    assert_eq!(discover["result"]["resultType"], "complete");
    let supported = discover["result"]["supportedVersions"].as_array().unwrap();
    assert!(supported.iter().any(|v| v == "2026-07-28"), "{discover}");
    assert!(supported.iter().any(|v| v == "2025-06-18"), "{discover}");
    assert!(supported.iter().any(|v| v == "2024-11-05"), "{discover}");
    assert!(discover["result"]["ttlMs"].as_u64().is_some(), "{discover}");
    assert!(discover["result"]["cacheScope"].is_string(), "{discover}");
    assert_eq!(
        discover["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "logfog"
    );

    // Unsupported version must return -32022 with data.supported.
    let bad_ver = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": { "_meta": modern_meta("1900-01-01") }
        }),
    )
    .await;
    assert_eq!(bad_ver["error"]["code"], -32022, "{bad_ver}");
    assert!(bad_ver["error"]["data"]["supported"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));

    let listed1 = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    )
    .await;
    let listed2 = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    )
    .await;
    assert_eq!(listed1["result"]["resultType"], "complete");
    assert!(listed1["result"]["ttlMs"].as_u64().is_some());
    assert!(listed1["result"]["cacheScope"].is_string());
    let tools1 = listed1["result"]["tools"].as_array().unwrap();
    let tools2 = listed2["result"]["tools"].as_array().unwrap();
    let names1: Vec<&str> = tools1.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let names2: Vec<&str> = tools2.iter().map(|t| t["name"].as_str().unwrap()).collect();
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
    for tool in tools1 {
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
        assert_eq!(tool["annotations"]["openWorldHint"], false, "{tool}");
    }

    let summary = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "_meta": modern_meta("2026-07-28"),
                "name": "logfog_summary",
                "arguments": {}
            }
        }),
    )
    .await;
    assert_eq!(summary["result"]["resultType"], "complete");
    assert_eq!(summary["result"]["isError"], false);
    let text = summary["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        estimate_tokens(text) < 500,
        "tokens {} text:\n{text}",
        estimate_tokens(text)
    );
    assert!(text.contains("events"));
    assert!(text.contains("top_error_templates"));

    let query = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "_meta": modern_meta("2026-07-28"),
                "name": "logfog_query",
                "arguments": {"q": "level:error status:>=500", "limit": 20, "token_budget": 800}
            }
        }),
    )
    .await;
    let qtext = query["result"]["content"][0]["text"].as_str().unwrap();
    assert!(qtext.contains("total=2"), "{qtext}");
    assert!(qtext.contains("id="), "query row must include id: {qtext}");
    assert!(qtext.contains("disk full"), "{qtext}");

    let invalid = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "_meta": modern_meta("2026-07-28"),
                "name": "logfog_query",
                "arguments": {"q": "status:>=notanum"}
            }
        }),
    )
    .await;
    assert!(
        invalid.get("error").is_none(),
        "tool failure must not be JSON-RPC error: {invalid}"
    );
    assert_eq!(invalid["result"]["isError"], true, "{invalid}");

    let trace = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "_meta": modern_meta("2026-07-28"),
                "name": "logfog_trace",
                "arguments": {"id": "r1"}
            }
        }),
    )
    .await;
    assert!(trace["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("timeout talking"));

    let ctx = send_recv(
        &mut client_tx,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "_meta": modern_meta("2026-07-28"),
                "name": "logfog_context",
                "arguments": {"file_id": 0, "offset": 0, "lines": 5}
            }
        }),
    )
    .await;
    let ctext = ctx["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ctext.contains("message") && ctext.contains("--- event"));

    drop(client_tx);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn streamable_http_mcp_respects_flag_and_gate_and_serves_live_tools() {
    // 1. Disabled by default (`enable_mcp: false`): `/mcp` is not mounted (404).
    let (_dir_off, app_off) = app();
    let res_off = app_off
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "127.0.0.1:7474")
                .header("x-logfog-token", "test-token")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_off.status(), StatusCode::NOT_FOUND);

    // 2. Enabled (`enable_mcp: true`): behind the same Host/Origin/token gate.
    let mut engine = Engine::new();
    engine.ingest_path(&fixture("demo.log"), false).unwrap();
    let dir = tempdir().unwrap();
    let session = SessionStore::open(&dir.path().join("session.sqlite")).unwrap();
    let (tx, _rx) = broadcast::channel(16);
    let app = router(AppState {
        engine: shared_engine(engine),
        session: Arc::new(session),
        tx,
        token: "http-mcp-token".into(),
        port: 7474,
        redact_markdown: true,
        enable_mcp: true,
    });

    let discover_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": { "_meta": modern_meta("2026-07-28") }
    })
    .to_string();

    // Foreign Host -> 403.
    let bad_host = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "evil.example:7474")
                .header("x-logfog-token", "http-mcp-token")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(Body::from(discover_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    // Foreign Origin -> 403.
    let bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "127.0.0.1:7474")
                .header("origin", "https://evil.example")
                .header("x-logfog-token", "http-mcp-token")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(Body::from(discover_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    // Missing token -> 401.
    let no_token = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "127.0.0.1:7474")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(Body::from(discover_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_token.status(), StatusCode::UNAUTHORIZED);

    // Valid `x-logfog-token`: `server/discover` succeeds statelessly.
    let disc = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "127.0.0.1:7474")
                .header("x-logfog-token", "http-mcp-token")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", "server/discover")
                .body(Body::from(discover_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disc.status(), StatusCode::OK);
    let disc_bytes = disc.into_body().collect().await.unwrap().to_bytes();
    let disc_json: Value = serde_json::from_slice(&disc_bytes).unwrap();
    assert_eq!(disc_json["result"]["resultType"], "complete", "{disc_json}");
    assert_eq!(
        disc_json["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "logfog",
        "{disc_json}"
    );

    // Valid `Authorization: Bearer` header: `tools/call` on `logfog_summary` returns live data.
    let call_body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "_meta": modern_meta("2026-07-28"),
            "name": "logfog_summary",
            "arguments": {}
        }
    })
    .to_string();
    let summary = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "127.0.0.1:7474")
                .header("authorization", "Bearer http-mcp-token")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", "tools/call")
                .header("mcp-name", "logfog_summary")
                .body(Body::from(call_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(summary.status(), StatusCode::OK);
    let sum_bytes = summary.into_body().collect().await.unwrap().to_bytes();
    let sum_json: Value = serde_json::from_slice(&sum_bytes).unwrap();
    assert_eq!(sum_json["result"]["structuredContent"]["total"], 242);
    assert_eq!(sum_json["result"]["structuredContent"]["schema_version"], 1);
}
