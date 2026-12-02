//! Integration tests for R9: Space-Saving heavy-hitter facet counts replacing
//! the first-200 insertion cap across `/api/facets`, filtered facets, and
//! opt-in `logfog summary --facets --json` (with secret redaction).

use assert_cmd::Command;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use logfog::contract::SummaryResponse;
use logfog::engine::Engine;
use logfog::session::SessionStore;
use logfog::shared_engine;
use logfog::web::{router, AppState};
use serde_json::Value;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::sync::broadcast;
use tower::ServiceExt;

fn bin() -> Command {
    Command::cargo_bin("logfog").unwrap()
}

fn build_heavy_hitter_log() -> String {
    let mut out = String::with_capacity(11_000 * 64);
    for i in 0..1_000u32 {
        out.push_str(&format!(
            "2026-11-15T12:00:00Z INFO early_req tenant=early-{i} service=api\n"
        ));
    }
    for _ in 0..10_000u32 {
        out.push_str("2026-11-15T12:01:00Z INFO whale_req tenant=whale service=api\n");
    }
    out
}

async fn get_facets(app: &axum::Router, uri: &str) -> Value {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "127.0.0.1:7474")
                .header("x-logfog-token", "test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{uri}");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn heavy_hitter_ranks_first_in_api_facets_and_summary_json() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("heavy.log");
    std::fs::write(&log_path, build_heavy_hitter_log()).unwrap();

    // 1. `/api/facets` (unfiltered and filtered) must rank `whale` first.
    let mut engine = Engine::new();
    engine.ingest_path(&log_path, false).unwrap();
    let session = SessionStore::open(&dir.path().join("session.sqlite")).unwrap();
    let (tx, _rx) = broadcast::channel(8);
    let state = AppState {
        engine: shared_engine(engine),
        session: Arc::new(session),
        tx,
        token: "test-token".into(),
        port: 7474,
        redact_markdown: true,
        enable_mcp: false,
    };
    let app = router(state);

    for uri in ["/api/facets", "/api/facets?q=level%3Ainfo"] {
        let json = get_facets(&app, uri).await;
        let tenant = json["facets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["key"] == "tenant")
            .unwrap_or_else(|| panic!("missing tenant facet in {uri}: {json}"));
        let values = tenant["values"].as_array().unwrap();
        assert_eq!(
            values[0][0], "whale",
            "expected whale first in {uri}, got {values:?}"
        );
        assert!(
            values[0][1].as_u64().unwrap() >= 10_000,
            "expected count >= 10000 in {uri}, got {values:?}"
        );
    }

    // 2. `summary --facets --json` must rank `whale` first; default `summary --json` omits `top_facets`.
    let default_out = bin()
        .args(["summary", "--json", log_path.to_str().unwrap()])
        .assert()
        .success();
    let default_val: Value = serde_json::from_slice(&default_out.get_output().stdout).unwrap();
    assert!(
        default_val.get("top_facets").is_none(),
        "default summary --json must omit top_facets to preserve R4 golden"
    );

    let with_facets = bin()
        .args(["summary", "--facets", "--json", log_path.to_str().unwrap()])
        .assert()
        .success();
    let parsed: SummaryResponse = serde_json::from_slice(&with_facets.get_output().stdout).unwrap();
    let top_facets = parsed
        .top_facets
        .as_ref()
        .expect("top_facets present when --facets is passed");
    let tenant = top_facets
        .iter()
        .find(|f| f.key == "tenant")
        .expect("tenant in top_facets");
    assert_eq!(tenant.values[0].value, "whale", "{tenant:?}");
    assert!(tenant.values[0].count >= 10_000, "{tenant:?}");
}

#[tokio::test]
async fn summary_facets_redacts_secrets_while_browser_api_stays_raw() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("secret_facets.log");
    let secret = ["s3cr", "et-pass-999"].concat();
    let body = format!(
        "2026-11-15T12:00:00Z INFO login service=auth password={secret}\n\
         2026-11-15T12:00:01Z INFO login service=auth password={secret}\n"
    );
    std::fs::write(&log_path, body).unwrap();

    // CLI `summary --facets --json` redacts secrets by default.
    let redacted = bin()
        .args(["summary", "--facets", "--json", log_path.to_str().unwrap()])
        .assert()
        .success();
    let red_str = String::from_utf8_lossy(&redacted.get_output().stdout);
    assert!(!red_str.contains(&secret), "secret leaked in {red_str}");
    let parsed: SummaryResponse = serde_json::from_str(&red_str).unwrap();
    assert!(parsed.redactions.total >= 1, "{parsed:?}");

    // `--no-redact` exposes raw values.
    let raw_cli = bin()
        .args([
            "summary",
            "--facets",
            "--no-redact",
            "--json",
            log_path.to_str().unwrap(),
        ])
        .assert()
        .success();
    let raw_str = String::from_utf8_lossy(&raw_cli.get_output().stdout);
    assert!(
        raw_str.contains(&secret),
        "expected raw secret in {raw_str}"
    );

    // Browser `/api/facets` stays raw.
    let mut engine = Engine::new();
    engine.ingest_path(&log_path, false).unwrap();
    let session = SessionStore::open(&dir.path().join("session.sqlite")).unwrap();
    let (tx, _rx) = broadcast::channel(8);
    let app = router(AppState {
        engine: shared_engine(engine),
        session: Arc::new(session),
        tx,
        token: "test-token".into(),
        port: 7474,
        redact_markdown: true,
        enable_mcp: false,
    });
    let api = get_facets(&app, "/api/facets").await;
    assert!(api.to_string().contains(&secret), "{api}");
}
