//! Integration tests for R2: rolling segmented spools, bounded-RAM index
//! eviction, evicted context errors, and `logfog run` restart vs `--append`.

use assert_cmd::Command;
use logfog::spool::{scan_segments, segment_cap_for, write_session_meta, RollingSpoolWriter};
use logfog::{mcp, Engine};
use serde_json::json;

fn bin() -> Command {
    Command::cargo_bin("logfog").unwrap()
}

#[test]
fn run_with_2mb_cap_writes_10mb_rolls_disk_and_serves_latest() {
    let state_dir = tempfile::tempdir().unwrap();
    // Generate ~10.5 MB through the real `logfog run` binary with LOGFOG_RETAIN_MB=2.
    let gen = r#"
i=0
pad="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
pad="$pad$pad$pad$pad$pad$pad$pad$pad"
echo "ERROR earliest_line seq=0 $pad"
while [ $i -lt 12500 ]; do
  echo "INFO rolling_payload seq=$i $pad"
  i=$((i + 1))
done
echo "ERROR final_latest_line seq=999999"
"#;
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .env("LOGFOG_RETAIN_MB", "2")
        .args(["run", "--name", "roll", "--", "sh", "-c", gen])
        .assert()
        .success();

    let sess_dir = state_dir.path().join("sessions").join("roll");
    let segs = scan_segments(&sess_dir).unwrap();
    assert!(
        !segs.is_empty(),
        "expected rolling segments in {sess_dir:?}"
    );
    let disk_bytes: u64 = segs.iter().map(|s| s.len).sum();
    let retain = 2 * 1024 * 1024u64;
    let max_allowed = retain + segment_cap_for(retain);
    assert!(
        disk_bytes <= max_allowed,
        "disk usage {disk_bytes} exceeded 2 MiB + 1 segment ({max_allowed})"
    );
    assert!(
        segs[0].start > 0,
        "oldest segment should have rolled off (start={})",
        segs[0].start
    );

    // Attached CLI query sees the latest line and does not see the evicted first line.
    let latest = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "query",
            "--attach",
            "roll",
            "--json",
            "\"final_latest_line\"",
        ])
        .assert()
        .success();
    let latest_json: serde_json::Value =
        serde_json::from_slice(&latest.get_output().stdout).unwrap();
    assert_eq!(latest_json["total"], 1, "{latest_json}");

    let earliest = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["query", "--attach", "roll", "--json", "\"earliest_line\""])
        .assert()
        .success();
    let earliest_json: serde_json::Value =
        serde_json::from_slice(&earliest.get_output().stdout).unwrap();
    assert_eq!(earliest_json["total"], 0, "{earliest_json}");
}

#[test]
fn attached_engine_evicts_old_blocks_and_context_reports_evicted() {
    let state_dir = tempfile::tempdir().unwrap();
    let sess_dir = state_dir.path().join("sessions").join("live-evict");
    let retain = 2 * 1024 * 1024u64;

    let mut writer = RollingSpoolWriter::open(sess_dir.clone(), retain, true, false).unwrap();
    write_session_meta(&sess_dir, "live-evict", &["gen".into()], true).unwrap();

    // Write initial events and attach engine before rolling occurs.
    let pad = "a".repeat(850);
    for i in 0..50 {
        let rec = format!(
            "@@@LOGFOG-STREAM stdout\nERROR early_evicted_event seq={i} trace_id=tr-early-{i} {pad}\n"
        );
        writer.write_record(rec.as_bytes()).unwrap();
    }

    let mut engine = Engine::new();
    let file_id = engine
        .ingest_session_dir(&sess_dir, "session:live-evict")
        .unwrap();
    assert_eq!(engine.len(), 50);
    let early_id = 0u32;
    assert!(engine.context(Some(early_id), None, None, None, 2).is_ok());
    assert_eq!(engine.trace("tr-early-0").len(), 1);

    // Stream ~5 MB while polling periodically (simulating a live `--attach` agent),
    // verifying live block eviction keeps retained events bounded while monotonic IDs climb.
    for i in 50..6_000 {
        let rec = format!(
            "@@@LOGFOG-STREAM stdout\nINFO steady_stream seq={i} trace_id=tr-live-{i} {pad}\n"
        );
        writer.write_record(rec.as_bytes()).unwrap();
        if i % 1_000 == 0 {
            engine.poll_file(file_id).unwrap();
        }
    }
    engine.poll_file(file_id).unwrap();
    // Stream another ~5 MB without polling so the reader also exercises skipping evicted gaps.
    for i in 6_000..12_000 {
        let rec = format!(
            "@@@LOGFOG-STREAM stdout\nINFO steady_stream seq={i} trace_id=tr-live-{i} {pad}\n"
        );
        writer.write_record(rec.as_bytes()).unwrap();
    }
    writer
        .write_record(b"@@@LOGFOG-STREAM stderr\nERROR newest_tail_marker trace_id=tr-final\n")
        .unwrap();

    engine.poll_file(file_id).unwrap();
    engine.flush_all();

    // Monotonic total IDs climbed well past 6,000, while live retained events stay bounded.
    assert!(
        engine.index.event_count() > 6_000,
        "expected monotonic count > 6000, got {}",
        engine.index.event_count()
    );
    assert!(
        engine.len() < 4_000,
        "live event count should stay bounded by rolling window, got {}",
        engine.len()
    );
    assert!(engine.index.is_evicted(early_id));

    // Context lookup on evicted ID returns a clear "evicted" error (no panic).
    let err = engine
        .context(Some(early_id), None, None, None, 5)
        .unwrap_err();
    assert!(
        err.to_string().to_ascii_lowercase().contains("evicted"),
        "expected 'evicted' error, got: {err}"
    );
    // MCP tool path also surfaces "evicted" cleanly (wrapped as isError: true).
    let mcp_err =
        mcp::call_tool_text(&engine, "logfog_context", &json!({ "id": early_id })).unwrap_err();
    assert!(
        mcp_err.to_string().to_ascii_lowercase().contains("evicted"),
        "{mcp_err}"
    );
    // Evicted correlation entries were pruned, while latest event is searchable.
    assert!(engine.trace("tr-early-0").is_empty());
    assert_eq!(engine.trace("tr-final").len(), 1);
    let hits = engine.query("\"newest_tail_marker\"").unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn run_restart_resets_generation_and_append_keeps_history() {
    let state_dir = tempfile::tempdir().unwrap();

    // Run 1: emits an error.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "dev",
            "--",
            "sh",
            "-c",
            "echo 'ERROR old_bug'",
        ])
        .assert()
        .success();

    let dev_dir = state_dir.path().join("sessions").join("dev");
    let mut engine = Engine::new();
    let file_id = engine.ingest_session_dir(&dev_dir, "session:dev").unwrap();
    assert_eq!(engine.query("\"old_bug\"").unwrap().len(), 1);

    // Run 2 (default fresh restart with same --name): clears old segments & bumps generation.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "dev",
            "--",
            "sh",
            "-c",
            "echo 'INFO clean_restart'",
        ])
        .assert()
        .success();

    engine.poll_file(file_id).unwrap();
    engine.flush_all();
    assert!(
        engine.query("\"old_bug\"").unwrap().is_empty(),
        "stale errors from prior generation must be cleared"
    );
    assert_eq!(engine.query("\"clean_restart\"").unwrap().len(), 1);

    // Run 3 (--append): preserves run 2 and appends run 3.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "dev",
            "--append",
            "--",
            "sh",
            "-c",
            "echo 'WARN appended_after'",
        ])
        .assert()
        .success();

    engine.poll_file(file_id).unwrap();
    engine.flush_all();
    assert_eq!(engine.query("\"clean_restart\"").unwrap().len(), 1);
    assert_eq!(engine.query("\"appended_after\"").unwrap().len(), 1);

    // `logfog diff` works cleanly between two rolling sessions.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "other",
            "--",
            "sh",
            "-c",
            "echo 'ERROR only_in_other'",
        ])
        .assert()
        .success();
    let diff = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["diff", "--json", "dev", "other"])
        .assert()
        .success();
    let diff_json: serde_json::Value = serde_json::from_slice(&diff.get_output().stdout).unwrap();
    assert_eq!(diff_json["schema_version"], 1, "{diff_json}");
    assert!(
        diff_json["diffs"].as_array().is_some_and(|a| !a.is_empty()),
        "{diff_json}"
    );
}
