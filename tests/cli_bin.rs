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
