//! Integration tests for R5: default secret redaction across CLI (text & JSON),
//! MCP (`content`, `structuredContent`, `_meta.redactions`), and browser Copy as Markdown.

use assert_cmd::Command;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use logfog::contract::{
    ContextResponse, DiffResponse, MarkdownResponse, PatternsResponse, QueryResponse,
    SummaryResponse, TraceResponse,
};
use logfog::engine::Engine;
use logfog::session::SessionStore;
use logfog::web::{router, AppState};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, JsonObject,
    ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
use rmcp::transport::TokioChildProcess;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::sync::broadcast;
use tower::ServiceExt;

/// Synthetic test secrets assembled at runtime so secret-scanning push
/// protection never flags the repository.
struct TestSecrets {
    jwt: String,
    aws_key: String,
    aws_secret: String,
    github: String,
    slack: String,
    stripe: String,
    openai: String,
    private_key: String,
}

impl TestSecrets {
    fn build() -> Self {
        Self {
            jwt: [
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
                "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
                "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            ]
            .join("."),
            aws_key: ["AKIA", "IOSFODNN7EXAMPLE"].concat(),
            aws_secret: ["wJalrXUtnFEMI", "K7MDENG", "bPxRfiCYEXAMPLEKEY"].join("/"),
            github: ["ghp", "1234567890abcdefghijklmnopqrstuvwxyzABCD"].join("_"),
            slack: ["xoxb", "1234567890", "1234567890", "abcdefghijklmnop"].join("-"),
            stripe: ["sk", "live", "51AbCdEfGhIjKlMnOpQrStUvWx"].join("_"),
            openai: ["sk", "proj", "abcdefghijklmnopqrstuvwxyz123456"].join("-"),
            private_key: [
                "-----BEGIN ",
                "RSA PRIVATE KEY----- MIIEowIBAAKCAQEA -----END ",
                "RSA PRIVATE KEY-----",
            ]
            .concat(),
        }
    }

    fn all_values(&self) -> Vec<&str> {
        vec![
            &self.jwt,
            "dXNlcjpzZWNyZXRwYXNz",
            "opaqueSecretBearer998877",
            "dbSuperSecretPassword!",
            &self.aws_key,
            &self.aws_secret,
            &self.github,
            &self.slack,
            &self.stripe,
            &self.openai,
            "admin:hunter2pass",
            "querySecretApiKey99",
            "MIIEowIBAAKCAQEA",
        ]
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn materialize_secrets_fixture() -> (tempfile::TempDir, PathBuf, TestSecrets) {
    let secrets = TestSecrets::build();
    let template = std::fs::read_to_string(fixture("secrets.log")).unwrap();
    let rendered = template
        .replace("__JWT__", &secrets.jwt)
        .replace("__AWS_KEY__", &secrets.aws_key)
        .replace("__AWS_SECRET__", &secrets.aws_secret)
        .replace("__GITHUB_TOKEN__", &secrets.github)
        .replace("__SLACK_TOKEN__", &secrets.slack)
        .replace("__STRIPE_KEY__", &secrets.stripe)
        .replace("__OPENAI_KEY__", &secrets.openai)
        .replace("__PRIVATE_KEY__", &secrets.private_key);
    let dir = tempdir().unwrap();
    let path = dir.path().join("secrets.log");
    std::fs::write(&path, rendered).unwrap();
    (dir, path, secrets)
}

fn bin() -> Command {
    Command::cargo_bin("logfog").unwrap()
}

fn assert_no_secrets(haystack: &str, secrets: &TestSecrets, label: &str) {
    for secret in secrets.all_values() {
        assert!(
            !haystack.contains(secret),
            "{label} leaked raw secret `{secret}`:\n{haystack}"
        );
    }
}

#[test]
fn cli_redacts_all_secret_kinds_by_default_and_honors_opt_outs() {
    let (_dir, slog_path, secrets) = materialize_secrets_fixture();
    let slog = slog_path.to_str().unwrap();
    let qlog = fixture("query.log");
    let qlog = qlog.to_str().unwrap();

    // 1. query --json (redacted by default)
    let q_out = bin().args(["query", "--json", "", slog]).assert().success();
    let q_str = String::from_utf8_lossy(&q_out.get_output().stdout);
    assert_no_secrets(&q_str, &secrets, "cli query --json");
    assert!(q_str.contains("<redacted:jwt>"), "{q_str}");
    assert!(q_str.contains("<redacted:auth_header>"), "{q_str}");
    assert!(q_str.contains("<redacted:bearer>"), "{q_str}");
    assert!(q_str.contains("<redacted:aws_key>"), "{q_str}");
    assert!(q_str.contains("<redacted:aws_secret>"), "{q_str}");
    assert!(q_str.contains("<redacted:github_token>"), "{q_str}");
    assert!(q_str.contains("<redacted:slack_token>"), "{q_str}");
    assert!(q_str.contains("<redacted:stripe_key>"), "{q_str}");
    assert!(q_str.contains("<redacted:api_key>"), "{q_str}");
    assert!(q_str.contains("<redacted:url_creds>"), "{q_str}");
    assert!(q_str.contains("<redacted:kv_secret>"), "{q_str}");
    assert!(q_str.contains("<redacted:private_key>"), "{q_str}");
    // Benign values stay intact (no false positives on IPs, emails, host:port URLs).
    assert!(q_str.contains("10.0.0.42"), "{q_str}");
    assert!(q_str.contains("alice@example.com"), "{q_str}");
    assert!(
        q_str.contains("https://api.example.com:8443/v1/health"),
        "{q_str}"
    );

    let q_resp: QueryResponse = serde_json::from_str(&q_str).unwrap();
    assert!(q_resp.redactions.total >= 12, "{:?}", q_resp.redactions);
    assert!(
        q_resp.redactions.by_kind.len() >= 10,
        "{:?}",
        q_resp.redactions
    );

    // 2. query plain text also redacts by default
    let qt_out = bin().args(["query", "", slog]).assert().success();
    assert_no_secrets(
        &String::from_utf8_lossy(&qt_out.get_output().stdout),
        &secrets,
        "cli query text",
    );

    // 3. summary, patterns, trace, context, markdown, diff (text & JSON) all redact by default
    let sum_json = bin().args(["summary", "--json", slog]).assert().success();
    let sum_str = String::from_utf8_lossy(&sum_json.get_output().stdout);
    assert_no_secrets(&sum_str, &secrets, "cli summary --json");
    let sum_resp: SummaryResponse = serde_json::from_str(&sum_str).unwrap();
    assert!(sum_resp.redactions.total > 0, "{:?}", sum_resp.redactions);
    let sum_txt = bin().args(["summary", slog]).assert().success();
    assert_no_secrets(
        &String::from_utf8_lossy(&sum_txt.get_output().stdout),
        &secrets,
        "cli summary text",
    );

    let pat_json = bin().args(["patterns", "--json", slog]).assert().success();
    let pat_str = String::from_utf8_lossy(&pat_json.get_output().stdout);
    assert_no_secrets(&pat_str, &secrets, "cli patterns --json");
    let pat_resp: PatternsResponse = serde_json::from_str(&pat_str).unwrap();
    assert!(pat_resp.redactions.total > 0);
    let pat_txt = bin().args(["patterns", slog]).assert().success();
    assert_no_secrets(
        &String::from_utf8_lossy(&pat_txt.get_output().stdout),
        &secrets,
        "cli patterns text",
    );

    let tr_json = bin()
        .args(["trace", "--json", "sec-tr-1", slog])
        .assert()
        .success();
    let tr_str = String::from_utf8_lossy(&tr_json.get_output().stdout);
    assert_no_secrets(&tr_str, &secrets, "cli trace --json");
    let tr_resp: TraceResponse = serde_json::from_str(&tr_str).unwrap();
    assert!(tr_resp.redactions.total > 0);

    let ctx_json = bin()
        .args(["context", "--json", "--id", "0", "--lines", "10", slog])
        .assert()
        .success();
    let ctx_str = String::from_utf8_lossy(&ctx_json.get_output().stdout);
    assert_no_secrets(&ctx_str, &secrets, "cli context --json");
    let ctx_resp: ContextResponse = serde_json::from_str(&ctx_str).unwrap();
    assert!(ctx_resp.redactions.total > 0);

    let md_txt = bin()
        .args(["markdown", "--id", "0", "--lines", "10", slog])
        .assert()
        .success();
    assert_no_secrets(
        &String::from_utf8_lossy(&md_txt.get_output().stdout),
        &secrets,
        "cli markdown text",
    );
    let md_json = bin()
        .args(["markdown", "--json", "--id", "0", "--lines", "10", slog])
        .assert()
        .success();
    let md_str = String::from_utf8_lossy(&md_json.get_output().stdout);
    assert_no_secrets(&md_str, &secrets, "cli markdown --json");
    let md_resp: MarkdownResponse = serde_json::from_str(&md_str).unwrap();
    assert!(md_resp.redactions.total > 0);

    let diff_json = bin()
        .args(["diff", "--json", qlog, slog])
        .assert()
        .success();
    let diff_str = String::from_utf8_lossy(&diff_json.get_output().stdout);
    assert_no_secrets(&diff_str, &secrets, "cli diff --json");
    let diff_resp: DiffResponse = serde_json::from_str(&diff_str).unwrap();
    assert!(diff_resp.redactions.total > 0);

    // 4. --no-redact restores raw secrets and reports redactions.total == 0
    let raw_out = bin()
        .args(["query", "--json", "--no-redact", "", slog])
        .assert()
        .success();
    let raw_str = String::from_utf8_lossy(&raw_out.get_output().stdout);
    for secret in secrets.all_values() {
        assert!(
            raw_str.contains(secret),
            "--no-redact should preserve `{secret}`"
        );
    }
    let raw_resp: QueryResponse = serde_json::from_str(&raw_str).unwrap();
    assert_eq!(raw_resp.redactions.total, 0);

    // 5. LOGFOG_REDACT=0 disables redaction across commands
    let env_out = bin()
        .env("LOGFOG_REDACT", "0")
        .args(["markdown", "--id", "0", "--lines", "10", slog])
        .assert()
        .success();
    let env_str = String::from_utf8_lossy(&env_out.get_output().stdout);
    assert!(env_str.contains(&secrets.aws_key), "{env_str}");
    assert!(env_str.contains(&secrets.github), "{env_str}");
}

fn args_obj(val: Value) -> JsonObject {
    val.as_object().cloned().unwrap()
}

#[tokio::test]
async fn mcp_redacts_all_six_tools_and_counts_redactions_in_meta() {
    let (_dir, slog_path, secrets) = materialize_secrets_fixture();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_logfog"));
    cmd.arg("mcp").arg(&slog_path);
    let transport = TokioChildProcess::new(cmd).expect("spawn logfog mcp");

    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("redact-test", "1.0.0"),
    );
    let service = config
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("discover handshake");

    let peer = service.peer();
    let calls: [(&str, Value); 6] = [
        ("logfog_summary", json!({})),
        ("logfog_patterns", json!({"limit": 20})),
        ("logfog_query", json!({"q": "", "limit": 20})),
        ("logfog_trace", json!({"id": "sec-tr-1"})),
        ("logfog_context", json!({"id": 0, "lines": 10})),
        ("logfog_markdown", json!({"id": 0, "lines": 10})),
    ];

    for (name, args) in calls {
        let res = peer
            .call_tool(CallToolRequestParams::new(name).with_arguments(args_obj(args)))
            .await
            .unwrap_or_else(|e| panic!("call {name}: {e}"));
        assert_ne!(res.is_error, Some(true), "{name}: {res:?}");
        let text = res
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.as_str())
            .unwrap();
        assert_no_secrets(text, &secrets, &format!("mcp {name} text"));
        let structured_s = serde_json::to_string(res.structured_content.as_ref().unwrap()).unwrap();
        assert_no_secrets(
            &structured_s,
            &secrets,
            &format!("mcp {name} structuredContent"),
        );

        let meta_redactions = res
            .meta
            .as_ref()
            .and_then(|m| m.get("redactions"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        assert!(
            meta_redactions > 0,
            "{name} should report non-zero _meta.redactions: {:?}",
            res.meta
        );
    }

    service.cancel().await.expect("shutdown");

    // Verify `--no-redact` on `logfog mcp` exposes raw secrets when explicitly opted out.
    let mut raw_cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_logfog"));
    raw_cmd.args(["mcp", "--no-redact"]).arg(&slog_path);
    let raw_transport = TokioChildProcess::new(raw_cmd).expect("spawn raw mcp");
    let raw_service = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("redact-raw-test", "1.0.0"),
    )
    .serve_with_lifecycle(
        raw_transport,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .expect("discover handshake");
    let raw_q = raw_service
        .peer()
        .call_tool(
            CallToolRequestParams::new("logfog_query")
                .with_arguments(args_obj(json!({"q": "", "limit": 20}))),
        )
        .await
        .expect("call raw logfog_query");
    let raw_text = raw_q.content[0].as_text().unwrap().text.as_str();
    assert!(raw_text.contains(&secrets.aws_key), "{raw_text}");
    assert_eq!(
        raw_q
            .meta
            .as_ref()
            .and_then(|m| m.get("redactions"))
            .and_then(|v| v.as_u64()),
        Some(0)
    );
    raw_service.cancel().await.expect("shutdown raw");
}

#[tokio::test]
async fn browser_shows_raw_rows_while_copy_as_markdown_redacts() {
    let (_sdir, slog_path, secrets) = materialize_secrets_fixture();
    let mut engine = Engine::new();
    engine.ingest_path(&slog_path, false).unwrap();
    let dir = tempdir().unwrap();
    let session = SessionStore::open(&dir.path().join("session.sqlite")).unwrap();
    let (tx, _rx) = broadcast::channel(16);
    let state = AppState {
        engine: logfog::shared_engine(engine),
        session: Arc::new(session),
        tx,
        token: "tok".into(),
        port: 7474,
        redact_markdown: true,
        enable_mcp: false,
    };
    let app = router(state);

    let authed = |uri: &str| {
        Request::builder()
            .uri(uri)
            .header("host", "127.0.0.1:7474")
            .header("x-logfog-token", "tok")
            .body(Body::empty())
            .unwrap()
    };

    // Browser interactive table stays raw for local human debugging.
    let q_res = app
        .clone()
        .oneshot(authed("/api/query?limit=20"))
        .await
        .unwrap();
    assert_eq!(q_res.status(), StatusCode::OK);
    let q_body = String::from_utf8(
        q_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        q_body.contains(&secrets.aws_key),
        "browser /api/query should stay raw"
    );

    // Browser Copy as Markdown redacts secrets by default.
    let md_res = app
        .clone()
        .oneshot(authed("/api/markdown?id=0&n=10"))
        .await
        .unwrap();
    assert_eq!(md_res.status(), StatusCode::OK);
    let md_body = String::from_utf8(
        md_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_no_secrets(&md_body, &secrets, "browser /api/markdown");
    assert!(md_body.contains("<redacted:jwt>"), "{md_body}");
}
