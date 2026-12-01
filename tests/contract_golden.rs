//! Integration tests for R4 (unified agent contract, golden JSON shapes,
//! monotonic `seq` + `--after` / `next_cursor` / `cursor_reset`) and R7
//! (unified CLI `--budget` sharing the MCP `token_budget` path).

use assert_cmd::Command;
use logfog::contract::{
    self, BudgetMode, ContextResponse, DiffResponse, MarkdownResponse, PatternsResponse, QueryOpts,
    QueryResponse, SummaryResponse, TraceResponse, SCHEMA_VERSION,
};
use logfog::spool::{write_session_meta, RollingSpoolWriter};
use logfog::types::estimate_tokens;
use logfog::Engine;
use serde_json::Value;
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/golden")
        .join(name)
}

fn bin() -> Command {
    Command::cargo_bin("logfog").unwrap()
}

fn normalize_volatile(val: &mut Value) {
    match val {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k == "resident_bytes" {
                    assert!(v.is_u64(), "resident_bytes must be u64: {v}");
                    *v = Value::from(0u64);
                } else if k == "estimated_tokens" {
                    assert!(
                        v.as_u64().is_some_and(|n| n > 0),
                        "estimated_tokens must be > 0: {v}"
                    );
                    *v = Value::from(0u64);
                } else if k == "host" && v.is_string() {
                    *v = Value::String("<host>".into());
                } else if (k == "left" || k == "right")
                    && v.as_str().is_some_and(|s| s.ends_with(".log"))
                {
                    let base = std::path::Path::new(v.as_str().unwrap())
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .to_string();
                    *v = Value::String(base);
                } else {
                    normalize_volatile(v);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                normalize_volatile(item);
            }
        }
        _ => {}
    }
}

fn run_json(args: &[&str]) -> Value {
    let out = bin().args(args).assert().success();
    serde_json::from_slice(&out.get_output().stdout).expect("valid JSON stdout")
}

fn assert_matches_golden<T: serde::de::DeserializeOwned>(actual: Value, golden_file: &str) {
    // Round-trip deserialize into the shared contract struct first.
    let _: T = serde_json::from_value(actual.clone()).unwrap_or_else(|e| {
        panic!("failed to deserialize {golden_file} into contract struct: {e}")
    });
    assert_eq!(actual["schema_version"], SCHEMA_VERSION);

    let mut normalized = actual;
    normalize_volatile(&mut normalized);

    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(golden_path(golden_file))
            .unwrap_or_else(|e| panic!("read golden {golden_file}: {e}")),
    )
    .unwrap();
    assert_eq!(normalized, expected, "golden mismatch for {golden_file}");
}

#[test]
fn golden_json_shapes_for_all_cli_commands() {
    let qlog = fixture("query.log");
    let qlog = qlog.to_str().unwrap();
    let dlog = fixture("drain.log");
    let dlog = dlog.to_str().unwrap();

    assert_matches_golden::<SummaryResponse>(
        run_json(&["summary", "--json", qlog]),
        "summary.json",
    );
    assert_matches_golden::<PatternsResponse>(
        run_json(&["patterns", "--json", qlog]),
        "patterns.json",
    );
    assert_matches_golden::<QueryResponse>(
        run_json(&["query", "--json", "level:error", qlog]),
        "query.json",
    );
    assert_matches_golden::<TraceResponse>(
        run_json(&["trace", "--json", "abc", qlog]),
        "trace.json",
    );
    assert_matches_golden::<ContextResponse>(
        run_json(&["context", "--json", "--id", "0", "--lines", "2", qlog]),
        "context.json",
    );
    assert_matches_golden::<MarkdownResponse>(
        run_json(&["markdown", "--json", "--id", "0", "--lines", "2", qlog]),
        "markdown.json",
    );
    assert_matches_golden::<DiffResponse>(run_json(&["diff", "--json", qlog, dlog]), "diff.json");
}

#[test]
fn attached_session_after_cursor_polls_twice_without_duplicates_or_gaps() {
    let state_dir = tempfile::tempdir().unwrap();

    // Batch 1: 3 lines.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "poll",
            "--",
            "sh",
            "-c",
            "echo 'INFO boot step=1'; echo 'ERROR fail_one code=500'; echo 'INFO ready step=2'",
        ])
        .assert()
        .success();

    let poll1 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "query", "--attach", "poll", "--json", "--oldest", "--after", "0", "",
        ])
        .assert()
        .success();
    let p1: QueryResponse = serde_json::from_slice(&poll1.get_output().stdout).unwrap();
    assert_eq!(p1.schema_version, SCHEMA_VERSION);
    assert!(!p1.cursor_reset);
    assert_eq!(p1.next_cursor, 3);
    let seqs1: Vec<u64> = p1.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs1, vec![1, 2, 3]);

    // Batch 2: append 2 more lines.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "poll",
            "--append",
            "--",
            "sh",
            "-c",
            "echo 'INFO tick step=3'; echo 'ERROR fail_two code=502'",
        ])
        .assert()
        .success();

    // Poll with a filter that matches 0 new events: high-watermark must still advance to 5.
    let zero_hit = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "query",
            "--attach",
            "poll",
            "--json",
            "--after",
            &p1.next_cursor.to_string(),
            "level:warn",
        ])
        .assert()
        .success();
    let zh: QueryResponse = serde_json::from_slice(&zero_hit.get_output().stdout).unwrap();
    assert!(zh.events.is_empty());
    assert!(!zh.cursor_reset);
    assert_eq!(zh.next_cursor, 5);

    // Poll 2 unfiltered from cursor 3: receives only seq 4, 5 (newest-first by default).
    let poll2 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "query",
            "--attach",
            "poll",
            "--json",
            "--after",
            &p1.next_cursor.to_string(),
            "",
        ])
        .assert()
        .success();
    let p2: QueryResponse = serde_json::from_slice(&poll2.get_output().stdout).unwrap();
    assert!(!p2.cursor_reset);
    assert_eq!(p2.next_cursor, 5);
    let seqs2: Vec<u64> = p2.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs2, vec![5, 4]);

    // Batch 3: append 2 more lines and poll from cursor 5.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "poll",
            "--append",
            "--",
            "sh",
            "-c",
            "echo 'WARN slow_db'; echo 'ERROR fail_three code=503'",
        ])
        .assert()
        .success();

    let poll3 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "query",
            "--attach",
            "poll",
            "--json",
            "--oldest",
            "--after",
            &p2.next_cursor.to_string(),
            "",
        ])
        .assert()
        .success();
    let p3: QueryResponse = serde_json::from_slice(&poll3.get_output().stdout).unwrap();
    assert!(!p3.cursor_reset);
    assert_eq!(p3.next_cursor, 7);
    let seqs3: Vec<u64> = p3.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs3, vec![6, 7]);

    // Combined across polls 1..3: exact 1..=7 with zero duplicates and zero gaps.
    let mut all_seqs = Vec::new();
    all_seqs.extend(seqs1);
    all_seqs.extend(seqs2.into_iter().rev());
    all_seqs.extend(seqs3);
    assert_eq!(all_seqs, vec![1, 2, 3, 4, 5, 6, 7]);

    // summary --after and patterns --after also scope to seq > 5.
    let sum_after = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["summary", "--attach", "poll", "--json", "--after", "5"])
        .assert()
        .success();
    let sa: SummaryResponse = serde_json::from_slice(&sum_after.get_output().stdout).unwrap();
    assert_eq!(sa.total, 2);
    assert_eq!(sa.next_cursor, 7);
    assert!(!sa.cursor_reset);

    let pat_after = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["patterns", "--attach", "poll", "--json", "--after", "5"])
        .assert()
        .success();
    let pa: PatternsResponse = serde_json::from_slice(&pat_after.get_output().stdout).unwrap();
    assert_eq!(pa.total, 2);
    assert_eq!(pa.next_cursor, 7);
    assert!(!pa.cursor_reset);
}

#[test]
fn cursor_reset_triggers_on_generation_restart_and_eviction() {
    let state_dir = tempfile::tempdir().unwrap();
    let sess_dir = state_dir.path().join("sessions").join("reset-test");
    let retain = 2 * 1024 * 1024u64;

    let mut writer = RollingSpoolWriter::open(sess_dir.clone(), retain, true, false).unwrap();
    write_session_meta(&sess_dir, "reset-test", &["gen".into()], true).unwrap();
    for i in 0..5 {
        writer
            .write_record(format!("@@@LOGFOG-STREAM stdout\nINFO gen1 line={i}\n").as_bytes())
            .unwrap();
    }

    let mut engine = Engine::new();
    let file_id = engine
        .ingest_session_dir(&sess_dir, "session:reset-test")
        .unwrap();
    let first = contract::build_query(
        &engine,
        QueryOpts {
            query: "",
            after: Some(0),
            offset: 0,
            limit: 50,
            dedup: false,
            newest_first: false,
            budget: None,
            mode: BudgetMode::Json,
            redact: true,
        },
    )
    .unwrap();
    assert_eq!(first.data.next_cursor, 5);
    assert!(!first.data.cursor_reset);

    // Fresh generation restart.
    drop(writer);
    let mut writer2 = RollingSpoolWriter::open(sess_dir.clone(), retain, true, false).unwrap();
    write_session_meta(&sess_dir, "reset-test", &["gen".into()], true).unwrap();
    for i in 0..3 {
        writer2
            .write_record(format!("@@@LOGFOG-STREAM stdout\nERROR gen2 line={i}\n").as_bytes())
            .unwrap();
    }
    engine.poll_file(file_id).unwrap();
    engine.flush_all();

    // Polling with old cursor=5 must report cursor_reset=true and return current live gen2 window.
    let recovered = contract::build_query(
        &engine,
        QueryOpts {
            query: "",
            after: Some(first.data.next_cursor),
            offset: 0,
            limit: 50,
            dedup: false,
            newest_first: false,
            budget: None,
            mode: BudgetMode::Json,
            redact: true,
        },
    )
    .unwrap();
    assert!(recovered.data.cursor_reset, "{:?}", recovered.data);
    assert_eq!(recovered.data.events.len(), 3);
    assert!(recovered.data.next_cursor > first.data.next_cursor);

    // Next poll with recovered.next_cursor clears cursor_reset.
    let steady = contract::build_query(
        &engine,
        QueryOpts {
            query: "",
            after: Some(recovered.data.next_cursor),
            offset: 0,
            limit: 50,
            dedup: false,
            newest_first: false,
            budget: None,
            mode: BudgetMode::Json,
            redact: true,
        },
    )
    .unwrap();
    assert!(!steady.data.cursor_reset);
    assert!(steady.data.events.is_empty());

    // Now force rolling eviction past `recovered.data.next_cursor`.
    let pad = "p".repeat(850);
    for i in 0..5_000 {
        writer2
            .write_record(format!("@@@LOGFOG-STREAM stdout\nINFO flood i={i} {pad}\n").as_bytes())
            .unwrap();
    }
    engine.poll_file(file_id).unwrap();
    engine.flush_all();

    let after_evict = contract::build_query(
        &engine,
        QueryOpts {
            query: "",
            after: Some(recovered.data.next_cursor),
            offset: 0,
            limit: 10,
            dedup: false,
            newest_first: true,
            budget: None,
            mode: BudgetMode::Json,
            redact: true,
        },
    )
    .unwrap();
    assert!(
        after_evict.data.cursor_reset,
        "evicting events beyond cursor must trigger cursor_reset"
    );
    assert_eq!(after_evict.data.events.len(), 10);
}

#[test]
fn cli_budget_caps_text_and_json_across_every_command() {
    let demo = fixture("demo.log");
    let demo = demo.to_str().unwrap();
    let qlog = fixture("query.log");
    let qlog = qlog.to_str().unwrap();
    let dlog = fixture("drain.log");
    let dlog = dlog.to_str().unwrap();

    // 1. summary (--budget caps both text and JSON)
    let sum_txt = bin()
        .args(["summary", "--budget", "80", demo])
        .assert()
        .success();
    let sum_txt_s = String::from_utf8_lossy(&sum_txt.get_output().stdout);
    assert!(sum_txt_s.contains("truncated"), "{sum_txt_s}");
    assert!(
        estimate_tokens(&sum_txt_s) <= 85,
        "summary text tokens {}",
        estimate_tokens(&sum_txt_s)
    );

    let sum_json = bin()
        .args(["summary", "--json", "--budget", "220", demo])
        .assert()
        .success();
    let sum_json_s = String::from_utf8_lossy(&sum_json.get_output().stdout);
    let sum_parsed: SummaryResponse = serde_json::from_str(&sum_json_s).unwrap();
    assert!(sum_parsed.truncated, "{sum_json_s}");
    assert!(sum_parsed.remaining > 0);
    assert!(
        estimate_tokens(&sum_json_s) <= 220,
        "summary json tokens {}",
        estimate_tokens(&sum_json_s)
    );

    // 2. patterns
    let pat_txt = bin()
        .args(["patterns", "--budget", "80", demo])
        .assert()
        .success();
    let pat_txt_s = String::from_utf8_lossy(&pat_txt.get_output().stdout);
    assert!(pat_txt_s.contains("truncated"), "{pat_txt_s}");
    assert!(estimate_tokens(&pat_txt_s) <= 85);

    let pat_json = bin()
        .args(["patterns", "--json", "--budget", "220", demo])
        .assert()
        .success();
    let pat_json_s = String::from_utf8_lossy(&pat_json.get_output().stdout);
    let pat_parsed: PatternsResponse = serde_json::from_str(&pat_json_s).unwrap();
    assert!(pat_parsed.truncated, "{pat_json_s}");
    assert!(pat_parsed.remaining > 0);
    assert!(estimate_tokens(&pat_json_s) <= 220);

    // 3. query
    let q_txt = bin()
        .args(["query", "--budget", "120", "level:error", demo])
        .assert()
        .success();
    let q_txt_s = String::from_utf8_lossy(&q_txt.get_output().stdout);
    assert!(q_txt_s.contains("truncated"), "{q_txt_s}");
    assert!(estimate_tokens(&q_txt_s) <= 125);

    let q_json = bin()
        .args(["query", "--json", "--budget", "350", "level:error", demo])
        .assert()
        .success();
    let q_json_s = String::from_utf8_lossy(&q_json.get_output().stdout);
    let q_parsed: QueryResponse = serde_json::from_str(&q_json_s).unwrap();
    assert!(q_parsed.truncated, "{q_json_s}");
    assert!(q_parsed.remaining > 0);
    assert!(estimate_tokens(&q_json_s) <= 350);

    // 4. trace
    let tr_txt = bin()
        .args(["trace", "--budget", "40", "tr-0", demo])
        .assert()
        .success();
    let tr_txt_s = String::from_utf8_lossy(&tr_txt.get_output().stdout);
    assert!(tr_txt_s.contains("truncated"), "{tr_txt_s}");
    assert!(estimate_tokens(&tr_txt_s) <= 45);

    let tr_json = bin()
        .args(["trace", "--json", "--budget", "220", "tr-0", demo])
        .assert()
        .success();
    let tr_json_s = String::from_utf8_lossy(&tr_json.get_output().stdout);
    let tr_parsed: TraceResponse = serde_json::from_str(&tr_json_s).unwrap();
    assert!(tr_parsed.truncated, "{tr_json_s}");
    assert!(tr_parsed.remaining > 0);
    assert!(estimate_tokens(&tr_json_s) <= 220);

    // 5. context
    let ctx_txt = bin()
        .args([
            "context", "--id", "50", "--lines", "20", "--budget", "120", demo,
        ])
        .assert()
        .success();
    let ctx_txt_s = String::from_utf8_lossy(&ctx_txt.get_output().stdout);
    assert!(ctx_txt_s.contains("truncated"), "{ctx_txt_s}");
    assert!(estimate_tokens(&ctx_txt_s) <= 125);

    let ctx_json = bin()
        .args([
            "context", "--json", "--id", "50", "--lines", "20", "--budget", "450", demo,
        ])
        .assert()
        .success();
    let ctx_json_s = String::from_utf8_lossy(&ctx_json.get_output().stdout);
    let ctx_parsed: ContextResponse = serde_json::from_str(&ctx_json_s).unwrap();
    assert!(ctx_parsed.truncated, "{ctx_json_s}");
    assert!(ctx_parsed.remaining > 0);
    assert!(estimate_tokens(&ctx_json_s) <= 450);

    // 6. markdown
    let md_txt = bin()
        .args([
            "markdown", "--id", "50", "--lines", "20", "--budget", "120", demo,
        ])
        .assert()
        .success();
    let md_txt_s = String::from_utf8_lossy(&md_txt.get_output().stdout);
    assert!(md_txt_s.contains("truncated"), "{md_txt_s}");
    assert!(estimate_tokens(&md_txt_s) <= 125);

    let md_json = bin()
        .args([
            "markdown", "--json", "--id", "50", "--lines", "20", "--budget", "220", demo,
        ])
        .assert()
        .success();
    let md_json_s = String::from_utf8_lossy(&md_json.get_output().stdout);
    let md_parsed: MarkdownResponse = serde_json::from_str(&md_json_s).unwrap();
    assert!(md_parsed.truncated, "{md_json_s}");
    assert!(md_parsed.remaining > 0);
    assert!(estimate_tokens(&md_json_s) <= 220);

    // 7. diff
    let diff_txt = bin()
        .args(["diff", "--budget", "40", qlog, dlog])
        .assert()
        .success();
    let diff_txt_s = String::from_utf8_lossy(&diff_txt.get_output().stdout);
    assert!(diff_txt_s.contains("truncated"), "{diff_txt_s}");
    assert!(estimate_tokens(&diff_txt_s) <= 45);

    let diff_json = bin()
        .args(["diff", "--json", "--budget", "120", qlog, dlog])
        .assert()
        .success();
    let diff_json_s = String::from_utf8_lossy(&diff_json.get_output().stdout);
    let diff_parsed: DiffResponse = serde_json::from_str(&diff_json_s).unwrap();
    assert!(diff_parsed.truncated, "{diff_json_s}");
    assert!(diff_parsed.remaining > 0);
    assert!(estimate_tokens(&diff_json_s) <= 120);
}
