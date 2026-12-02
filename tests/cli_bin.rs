//! The compiled `logfog` binary. Library tests never execute clap's debug asserts.

use assert_cmd::Command;
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn bin() -> Command {
    Command::cargo_bin("logfog").unwrap()
}

#[test]
fn subcommands_accept_help() {
    for cmd in [
        "summary", "patterns", "query", "trace", "context", "ui", "tui", "mcp", "markdown", "diff",
        "run", "setup",
    ] {
        bin().args([cmd, "--help"]).assert().success();
    }
}

#[test]
fn summary_patterns_query_trace_text_and_json() {
    let log = fixture("query.log");
    let log = log.to_str().unwrap();

    bin().args(["summary", log]).assert().success();
    assert_json_obj(bin().args(["summary", "--json", log]).assert().success());

    bin().args(["patterns", log]).assert().success();
    assert_json_obj(bin().args(["patterns", "--json", log]).assert().success());

    bin().args(["query", "level:error", log]).assert().success();
    assert_json_obj(
        bin()
            .args(["query", "--json", "level:error", log])
            .assert()
            .success(),
    );

    bin().args(["trace", "abc", log]).assert().success();
    assert_json_obj(
        bin()
            .args(["trace", "--json", "abc", log])
            .assert()
            .success(),
    );

    bin().args(["context", "--id", "0", log]).assert().success();
    assert_json_obj(
        bin()
            .args(["context", "--json", "--id", "0", log])
            .assert()
            .success(),
    );

    bin()
        .args(["markdown", "--id", "0", log])
        .assert()
        .success();
    assert_json_obj(
        bin()
            .args(["markdown", "--json", "--id", "0", log])
            .assert()
            .success(),
    );
    assert_json_obj(
        bin()
            .args([
                "diff",
                "--json",
                log,
                fixture("drain.log").to_str().unwrap(),
            ])
            .assert()
            .success(),
    );
}

fn assert_json_obj(result: assert_cmd::assert::Assert) {
    let out = String::from_utf8_lossy(&result.get_output().stdout);
    let val: serde_json::Value =
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert!(val.is_object(), "expected JSON object, got {out}");
    assert_eq!(val["schema_version"], 1, "missing schema_version in {out}");
}

fn exchange(
    stdin: &mut impl std::io::Write,
    reader: &mut impl std::io::BufRead,
    msg: serde_json::Value,
) -> serde_json::Value {
    let mut line = serde_json::to_string(&msg).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).unwrap();
    stdin.flush().unwrap();
    let mut buf = String::new();
    reader.read_line(&mut buf).unwrap();
    assert!(
        !buf.to_ascii_lowercase().contains("content-length"),
        "stdio must be newline JSON, got {buf}"
    );
    serde_json::from_str(buf.trim()).expect(&buf)
}

fn modern_meta(version: &str) -> serde_json::Value {
    serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": { "name": "cli-test", "version": "0.1" },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

#[test]
fn mcp_stdio_modern_2026_07_28_discover_and_all_tools() {
    let log = fixture("demo.log");
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("logfog"))
        .args(["mcp", log.to_str().unwrap()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());

    let discover = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    assert_eq!(discover["result"]["resultType"], "complete", "{discover}");
    assert!(discover["result"]["supportedVersions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "2026-07-28"));

    let bad_ver = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": { "_meta": modern_meta("1900-01-01") }
        }),
    );
    assert_eq!(bad_ver["error"]["code"], -32022, "{bad_ver}");
    assert!(bad_ver["error"]["data"]["supported"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "2026-07-28"));

    let listed = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);

    // Call every tool in modern mode.
    let summary = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_summary", "arguments": {} }
        }),
    );
    assert_eq!(summary["result"]["isError"], false, "{summary}");

    let patterns = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_patterns", "arguments": {"sort": "rare", "limit": 5} }
        }),
    );
    assert_eq!(patterns["result"]["isError"], false, "{patterns}");

    let query = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_query", "arguments": {"q": "level:error", "limit": 3} }
        }),
    );
    assert_eq!(query["result"]["isError"], false, "{query}");
    let qtext = query["result"]["content"][0]["text"].as_str().unwrap();
    assert!(qtext.contains("id="), "{qtext}");
    // Extract first returned id and follow up with logfog_context and logfog_markdown.
    let first_id: u64 = qtext
        .lines()
        .find_map(|line| {
            line.strip_prefix("id=")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|num| num.parse().ok())
        })
        .expect("id= in logfog_query output");

    let trace = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_trace", "arguments": {"id": "tr-28"} }
        }),
    );
    assert_eq!(trace["result"]["isError"], false, "{trace}");

    let ctx = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_context", "arguments": {"id": first_id, "lines": 5} }
        }),
    );
    assert_eq!(ctx["result"]["isError"], false, "{ctx}");

    let md = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_markdown", "arguments": {"id": first_id, "lines": 5} }
        }),
    );
    assert_eq!(md["result"]["isError"], false, "{md}");
    assert!(md["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("### context"));

    // Invalid query returns isError: true (not a JSON-RPC error).
    let bad_query = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "_meta": modern_meta("2026-07-28"), "name": "logfog_query", "arguments": {"q": "status:>=bad"} }
        }),
    );
    assert!(bad_query.get("error").is_none(), "{bad_query}");
    assert_eq!(bad_query["result"]["isError"], true, "{bad_query}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp exited with {status}");
}

#[test]
fn mcp_stdio_legacy_handshake_and_tools() {
    let log = fixture("query.log");
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("logfog"))
        .args(["mcp", log.to_str().unwrap()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let init = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(init["result"]["serverInfo"]["name"], "logfog");

    use std::io::Write;
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();

    let listed = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    for tool in [
        "logfog_summary",
        "logfog_patterns",
        "logfog_query",
        "logfog_trace",
        "logfog_context",
        "logfog_markdown",
    ] {
        let found = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == tool)
            .unwrap_or_else(|| panic!("missing {tool}"));
        assert_eq!(found["inputSchema"]["type"], "object");
        assert_eq!(found["annotations"]["readOnlyHint"], true);
    }
    let query = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "logfog_query", "arguments": {"q": "level:error"}}
        }),
    );
    let text = query["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(query["result"]["content"][0]["type"], "text");
    assert!(text.contains("id=") && text.contains("file="), "{text}");
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp exited with {status}");
}

#[test]
fn mcp_without_paths_does_not_consume_stdin_as_logs() {
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("logfog"))
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let init = exchange(
        &mut stdin,
        &mut reader,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "logfog");
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp exited with {status}");
}

#[test]
fn utf8_plain_text_and_logfmt_do_not_panic_or_corrupt() {
    let out = bin()
        .args(["query", "--json", "", "-"])
        .write_stdin("hello world caé boom\nlevel=error msg=\"café down\"\n")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["total"], 2);
    let msgs: Vec<&str> = parsed["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["message"].as_str())
        .collect();
    assert!(msgs.contains(&"café down"), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("caé")), "{msgs:?}");
}

#[test]
fn rejects_leading_dash_docker_and_journald() {
    let docker = bin().args(["summary", "--docker=-bad"]).assert().failure();
    let stderr = String::from_utf8_lossy(&docker.get_output().stderr);
    assert!(stderr.contains("unsupported container"), "{stderr}");

    let journal = bin()
        .args(["summary", "--journald=-bad"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&journal.get_output().stderr);
    assert!(stderr.contains("unsupported journald unit"), "{stderr}");
}

#[test]
fn attach_works_across_cli_and_rejects_missing_session() {
    let state_dir = tempfile::tempdir().unwrap();
    let missing = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["summary", "--attach", "does-not-exist"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&missing.get_output().stderr);
    assert!(stderr.contains("no session"), "{stderr}");

    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "dev",
            "--",
            "sh",
            "-c",
            "echo 'INFO server up'; echo 'ERROR db timeout' >&2",
        ])
        .assert()
        .success();

    let summary = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["summary", "--attach", "dev", "--json"])
        .assert()
        .success();
    let parsed: serde_json::Value = serde_json::from_slice(&summary.get_output().stdout).unwrap();
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["levels"]["error"], 1);

    let query = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["query", "--attach", "dev", "--json", "stream:stderr"])
        .assert()
        .success();
    let qjson: serde_json::Value = serde_json::from_slice(&query.get_output().stdout).unwrap();
    assert_eq!(qjson["total"], 1);
    assert!(qjson["events"][0]["message"]
        .as_str()
        .unwrap()
        .contains("db timeout"));
}

#[test]
fn live_since_wall_clock_for_stdin_and_run_attach_vs_static_file() {
    use logfog::spool::RollingSpoolWriter;
    use std::time::{SystemTime, UNIX_EPOCH};

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let sec = 1_000_000_000i64;

    // 1. Static historical fixture: `since:2s` stays relative to newest event (`max_ts`).
    let static_out = bin()
        .args([
            "query",
            "--json",
            "since:2s",
            fixture("query.log").to_str().unwrap(),
        ])
        .assert()
        .success();
    let static_json: serde_json::Value =
        serde_json::from_slice(&static_out.get_output().stdout).unwrap();
    assert!(
        static_json["total"].as_u64().unwrap() > 0,
        "historical static file must still match relative to max_ts: {static_json}"
    );

    // 2. Piped stdin: wall-clock anchor excludes a line 10m in the past and includes a recent line.
    let old_rfc = logfog::timeutil::format_ns(now_ns - 600 * sec).unwrap();
    let fresh_rfc = logfog::timeutil::format_ns(now_ns - 10 * sec).unwrap();
    let stdin_payload = format!(
        "{old_rfc} INFO stdin_old_event\n{fresh_rfc} ERROR stdin_fresh_event\nINFO stdin_timeless_now\n"
    );
    let stdin_out = bin()
        .args(["query", "--json", "since:2m", "-"])
        .write_stdin(stdin_payload)
        .assert()
        .success();
    let stdin_json: serde_json::Value =
        serde_json::from_slice(&stdin_out.get_output().stdout).unwrap();
    assert_eq!(stdin_json["total"], 2, "{stdin_json}");
    let msgs: Vec<&str> = stdin_json["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["message"].as_str())
        .collect();
    assert!(msgs.iter().any(|m| m.contains("stdin_fresh_event")));
    assert!(msgs.iter().any(|m| m.contains("stdin_timeless_now")));
    assert!(!msgs.iter().any(|m| m.contains("stdin_old_event")));

    // 3. Real `logfog run` stamps `@@@LOGFOG-STREAM <stream> ts=<unix_ns>`, and detached `--attach`
    //    matches recent timeless lines via `since:2m`.
    let state_dir = tempfile::tempdir().unwrap();
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "r11live",
            "--",
            "sh",
            "-c",
            "echo 'INFO freshly_emitted_stdout'; echo 'ERROR freshly_emitted_stderr' >&2",
        ])
        .assert()
        .success();

    let seg_dir = state_dir.path().join("sessions").join("r11live");
    let seg_text = std::fs::read_dir(&seg_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().ends_with(".log"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .expect("run must create a spool segment");
    assert!(
        seg_text.contains("@@@LOGFOG-STREAM stdout ts="),
        "expected stdout ts= marker in spool: {seg_text}"
    );
    assert!(
        seg_text.contains("@@@LOGFOG-STREAM stderr ts="),
        "expected stderr ts= marker in spool: {seg_text}"
    );

    let live_attach = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["query", "--attach", "r11live", "--json", "since:2m"])
        .assert()
        .success();
    let live_json: serde_json::Value =
        serde_json::from_slice(&live_attach.get_output().stdout).unwrap();
    assert_eq!(live_json["total"], 2, "{live_json}");

    // 4. Synthetic detached session with timeless lines stamped `now - 10m` vs `now - 10s`:
    //    proves detached `--attach` respects original spool arrival time rather than query-time now.
    let aged_dir = state_dir.path().join("sessions").join("r11aged");
    let mut writer = RollingSpoolWriter::open(aged_dir, 1024 * 1024, true, false).unwrap();
    writer
        .write_record(
            format!(
                "@@@LOGFOG-STREAM stdout ts={}\nINFO aged_timeless_10m_ago\n",
                now_ns - 600 * sec
            )
            .as_bytes(),
        )
        .unwrap();
    writer
        .write_record(
            format!(
                "@@@LOGFOG-STREAM stderr ts={}\nERROR recent_timeless_10s_ago\n",
                now_ns - 10 * sec
            )
            .as_bytes(),
        )
        .unwrap();

    let aged_attach = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["query", "--attach", "r11aged", "--json", "since:2m"])
        .assert()
        .success();
    let aged_json: serde_json::Value =
        serde_json::from_slice(&aged_attach.get_output().stdout).unwrap();
    assert_eq!(aged_json["total"], 1, "{aged_json}");
    assert!(aged_json["events"][0]["message"]
        .as_str()
        .unwrap()
        .contains("recent_timeless_10s_ago"));
}

#[test]
fn stable_drain_template_ids_across_processes_session_restarts_and_diff() {
    let state_dir = tempfile::tempdir().unwrap();
    let log = fixture("demo.log");
    let log_str = log.to_str().unwrap();

    // 1. Running `patterns --json` twice in separate processes yields identical template IDs.
    let run1 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["patterns", "--json", log_str])
        .assert()
        .success();
    let run2 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["patterns", "--json", log_str])
        .assert()
        .success();
    let j1: serde_json::Value = serde_json::from_slice(&run1.get_output().stdout).unwrap();
    let j2: serde_json::Value = serde_json::from_slice(&run2.get_output().stdout).unwrap();
    assert_eq!(j1["patterns"], j2["patterns"]);

    // 2. `logfog diff` reports zero changes for identical inputs.
    let diff = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["diff", "--json", log_str, log_str])
        .assert()
        .success();
    let diff_json: serde_json::Value = serde_json::from_slice(&diff.get_output().stdout).unwrap();
    assert_eq!(diff_json["total"], 0, "{diff_json}");
    assert!(diff_json["diffs"].as_array().unwrap().is_empty());

    // 3. Restarting a named `logfog run` session with templates arriving in reverse order
    //    preserves the exact template IDs via `$STATE/sessions/<id>/drain.json`.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "r12sess",
            "--",
            "sh",
            "-c",
            "echo 'INFO GET /api/v1/checkout 200'; echo 'ERROR db timeout on shard 7'",
        ])
        .assert()
        .success();
    let p1 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["patterns", "--attach", "r12sess", "--json"])
        .assert()
        .success();
    let pj1: serde_json::Value = serde_json::from_slice(&p1.get_output().stdout).unwrap();
    let ids1: std::collections::BTreeMap<String, u64> = pj1["patterns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["template"].as_str().unwrap().to_string(),
                p["id"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(ids1.len(), 2, "{ids1:?}");

    // Restart same session (fresh generation!) emitting the second template first.
    bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "r12sess",
            "--",
            "sh",
            "-c",
            "echo 'ERROR db timeout on shard 99'; echo 'INFO GET /api/v1/checkout 201'",
        ])
        .assert()
        .success();
    let p2 = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["patterns", "--attach", "r12sess", "--json"])
        .assert()
        .success();
    let pj2: serde_json::Value = serde_json::from_slice(&p2.get_output().stdout).unwrap();
    let ids2: std::collections::BTreeMap<String, u64> = pj2["patterns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["template"].as_str().unwrap().to_string(),
                p["id"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ids1, ids2,
        "template IDs must stay stable across session restarts"
    );
}

#[test]
fn multi_process_run_tags_services_and_reports_exit_codes() {
    let state_dir = tempfile::tempdir().unwrap();
    let out = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "r13multi",
            "-n",
            "api",
            "--",
            "sh",
            "-c",
            "echo 'INFO api_started'; echo 'ERROR api_db_fail' >&2",
            "-n",
            "web",
            "--",
            "sh",
            "-c",
            "echo 'INFO web_ready'; echo 'WARN web_slow'",
        ])
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(stderr.contains("api exited 0"), "{stderr}");
    assert!(stderr.contains("web exited 0"), "{stderr}");

    let api_q = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["query", "--attach", "r13multi", "--json", "service:api"])
        .assert()
        .success();
    let api_json: serde_json::Value = serde_json::from_slice(&api_q.get_output().stdout).unwrap();
    assert_eq!(api_json["total"], 2, "{api_json}");
    for ev in api_json["events"].as_array().unwrap() {
        assert_eq!(ev["service"], "api");
        assert!(ev["message"].as_str().unwrap().contains("api_"));
    }

    let web_q = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args(["query", "--attach", "r13multi", "--json", "service:web"])
        .assert()
        .success();
    let web_json: serde_json::Value = serde_json::from_slice(&web_q.get_output().stdout).unwrap();
    assert_eq!(web_json["total"], 2, "{web_json}");
    for ev in web_json["events"].as_array().unwrap() {
        assert_eq!(ev["service"], "web");
        assert!(ev["message"].as_str().unwrap().contains("web_"));
    }

    let fail = bin()
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "r13fail",
            "-n",
            "oksvc",
            "--",
            "sh",
            "-c",
            "echo ok",
            "-n",
            "badsvc",
            "--",
            "sh",
            "-c",
            "echo fail; exit 7",
        ])
        .assert()
        .failure();
    let fail_err = String::from_utf8_lossy(&fail.get_output().stderr);
    assert!(fail_err.contains("oksvc exited 0"), "{fail_err}");
    assert!(fail_err.contains("badsvc exited 7"), "{fail_err}");
}

#[cfg(unix)]
#[test]
fn multi_process_run_sigint_terminates_all_child_process_groups() {
    use std::io::BufRead;
    use std::time::{Duration, Instant};

    let state_dir = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("logfog"))
        .env("LOGFOG_STATE_DIR", state_dir.path())
        .args([
            "run",
            "--name",
            "r13sig",
            "-n",
            "api",
            "--",
            "sh",
            "-c",
            "sleep 60 & echo GRANDCHILD_A=$!; wait",
            "-n",
            "web",
            "--",
            "sh",
            "-c",
            "sleep 60 & echo GRANDCHILD_B=$!; wait",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut gc_a: Option<i32> = None;
    let mut gc_b: Option<i32> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while (gc_a.is_none() || gc_b.is_none()) && Instant::now() < deadline {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Some(rest) = line.split("GRANDCHILD_A=").nth(1) {
            gc_a = rest.trim().parse().ok();
        }
        if let Some(rest) = line.split("GRANDCHILD_B=").nth(1) {
            gc_b = rest.trim().parse().ok();
        }
    }
    let gc_a = gc_a.expect("expected GRANDCHILD_A pid");
    let gc_b = gc_b.expect("expected GRANDCHILD_B pid");

    // Send SIGINT (Ctrl-C) directly to `logfog run`.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st);
        }
        if Instant::now() >= exit_deadline {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(exited.is_some(), "logfog run did not exit after SIGINT");

    // Verify both grandchild `sleep 60` processes were terminated by process-group cleanup.
    for (label, pid) in [("GRANDCHILD_A", gc_a), ("GRANDCHILD_B", gc_b)] {
        let dead_deadline = Instant::now() + Duration::from_secs(2);
        let dead = loop {
            let rc = unsafe { libc::kill(pid, 0) };
            if rc != 0 {
                break true;
            }
            if Instant::now() >= dead_deadline {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                break false;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(
            dead,
            "{label} (pid {pid}) survived SIGINT process-group teardown"
        );
    }
}
