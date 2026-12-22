use logfog::{Engine, Level, Origin};

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn load_mixed() -> Engine {
    let mut engine = Engine::new();
    engine
        .ingest_path(&fixture("mixed.log"), false)
        .expect("ingest mixed");
    engine
}

#[test]
fn mixed_formats_and_folded_stacks() {
    let engine = load_mixed();
    let previews: Vec<_> = (0..engine.len())
        .filter_map(|id| engine.preview(id))
        .collect();
    assert!(
        previews.len() < 20,
        "stack folding collapsed continuations, got {} events",
        previews.len()
    );

    let listen = previews.iter().find(|e| e.message == "listening").unwrap();
    assert_eq!(listen.level, "info");
    assert_eq!(
        listen.facets.get("service").map(String::as_str),
        Some("api")
    );

    let failed = previews
        .iter()
        .find(|e| e.message == "request failed")
        .unwrap();
    assert_eq!(failed.level, "error");
    assert_eq!(failed.facets.get("status").map(String::as_str), Some("503"));
    assert_eq!(
        failed.facets.get("trace_id").map(String::as_str),
        Some("abc")
    );
    assert!(failed.ts_ns > 0);

    let levels: Vec<Level> = [10, 20, 30, 40, 50, 60]
        .into_iter()
        .map(|n| {
            let line = format!(r#"{{"level":{n},"msg":"m"}}"#);
            let mut eng = Engine::new();
            eng.ingest_bytes(Origin::file("pino.log"), line.into_bytes())
                .unwrap();
            eng.record(0).unwrap().level
        })
        .collect();
    assert_eq!(
        levels,
        vec![
            Level::Trace,
            Level::Debug,
            Level::Info,
            Level::Warn,
            Level::Error,
            Level::Fatal
        ]
    );

    assert!(previews
        .iter()
        .any(|e| e.message == "job done" && e.level == "info"));
    assert!(previews
        .iter()
        .any(|e| e.message == "timeout on upstream" && e.level == "error"));
    assert!(previews.iter().any(|e| {
        e.facets.get("status").map(String::as_str) == Some("500") && e.message.contains("timeout")
    }));

    let py = previews
        .iter()
        .find(|e| e.message.contains("something broke") || e.message.contains("RuntimeError"))
        .expect("python traceback event");
    let py_ctx = engine.context(Some(py.id), None, None, None, 2).unwrap();
    assert!(py_ctx
        .event_text
        .contains("Traceback (most recent call last)"));
    assert!(py_ctx.event_text.contains("RuntimeError: boom"));
    assert!(py_ctx.event_text.contains("File \"app.py\""));
    assert!(previews
        .iter()
        .all(|e| !e.message.starts_with("File \"app.py\"")));

    let rust = previews
        .iter()
        .find(|e| e.message.contains("panicked at"))
        .expect("rust backtrace");
    let rust_ctx = engine.context(Some(rust.id), None, None, None, 1).unwrap();
    assert!(rust_ctx.event_text.contains("rust_begin_unwind"));
    assert!(rust_ctx.stack.contains("panic_fmt") || rust_ctx.event_text.contains("panic_fmt"));

    let node = previews
        .iter()
        .find(|e| e.message.contains("connection reset"))
        .expect("node stack");
    let node_ctx = engine.context(Some(node.id), None, None, None, 1).unwrap();
    assert!(node_ctx.event_text.contains("Socket.emit"));
    assert!(node_ctx.event_text.contains("node:net"));

    assert!(previews.iter().any(|e| e.message.contains("slow query")));
    assert!(previews
        .iter()
        .any(|e| e.message.contains("POST /v1/charge") && e.level == "error"));
    assert!(previews
        .iter()
        .any(|e| e.message.contains("GET /health") && e.level == "info"));
    assert!(previews
        .iter()
        .any(|e| e.message == "unit started" && e.level == "info"));
    let colored = previews
        .iter()
        .find(|e| e.message.contains("colored failure"))
        .expect("ansi line");
    assert_eq!(colored.level, "error");
    assert!(!colored.message.contains('\u{1b}'));
    assert_eq!(colored.facets.get("code").map(String::as_str), Some("E42"));

    let go = previews
        .iter()
        .find(|e| e.message.contains("nil pointer") || e.message.starts_with("panic:"))
        .expect("go panic");
    let go_ctx = engine.context(Some(go.id), None, None, None, 1).unwrap();
    assert!(go_ctx.event_text.contains("main.go"));
    assert!(go_ctx.event_text.contains("goroutine"));
}

#[test]
fn transparent_gzip_and_zstd() {
    let raw = b"{\"level\":\"error\",\"msg\":\"zipped failure\",\"status\":500}\n";
    let dir = tempfile::tempdir().unwrap();

    let gz_path = dir.path().join("app.log.gz");
    {
        use std::io::Write;
        let f = std::fs::File::create(&gz_path).unwrap();
        let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap();
    }
    let mut engine = Engine::new();
    engine.ingest_path(&gz_path, false).unwrap();
    let ev = engine.preview(0).unwrap();
    assert_eq!(ev.message, "zipped failure");
    assert_eq!(ev.level, "error");

    let zst_path = dir.path().join("app.log.zst");
    {
        use std::io::Write;
        let f = std::fs::File::create(&zst_path).unwrap();
        let mut enc = zstd::stream::write::Encoder::new(f, 3).unwrap();
        enc.write_all(raw).unwrap();
        enc.finish().unwrap();
    }
    let mut engine = Engine::new();
    engine.ingest_path(&zst_path, false).unwrap();
    assert_eq!(engine.preview(0).unwrap().message, "zipped failure");
}

#[test]
fn run_stream_markers_become_a_facet() {
    let mut engine = Engine::new();
    let raw = b"@@@LOGFOG-STREAM stdout\nINFO listening\n@@@LOGFOG-STREAM stderr\nERROR boom\n";
    engine
        .ingest_bytes(Origin::file("spool"), raw.to_vec())
        .unwrap();
    let previews: Vec<_> = (0..engine.len())
        .filter_map(|id| engine.preview(id))
        .collect();
    assert_eq!(previews.len(), 2);
    assert_eq!(
        previews[0].facets.get("stream").map(String::as_str),
        Some("stdout")
    );
    assert_eq!(
        previews[1].facets.get("stream").map(String::as_str),
        Some("stderr")
    );
}

#[test]
fn chunked_ingest_keeps_a_trailing_stack() {
    let mut body = String::new();
    for i in 0..12_000 {
        body.push_str(&format!("INFO pad {i} service=api\n"));
    }
    body.push_str("ERROR boom\n");
    body.push_str("Traceback (most recent call last):\n");
    body.push_str("  File \"app.py\", line 3, in <module>\n");
    body.push_str("RuntimeError: nope\n");
    let mut engine = Engine::new();
    engine
        .ingest_bytes(Origin::file("big"), body.into_bytes())
        .unwrap();
    assert_eq!(engine.len(), 12_001);
    let last = engine.preview(engine.len() - 1).unwrap();
    assert!(last.message.contains("boom"), "{}", last.message);
    assert!(
        last.span_lines >= 4,
        "stack folded into the error, span {}",
        last.span_lines
    );
}

#[test]
fn load_batch_with_follow_ingests_appended_lines() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.log");
    std::fs::write(&path, "2026-11-15T12:00:00Z INFO started\n").unwrap();

    let mut req = logfog::engine::LoadRequest::paths_only(vec![path.display().to_string()]);
    req.follow = true;
    let mut engine = logfog::engine::load_batch(&req).unwrap();
    assert_eq!(engine.len(), 1);

    let mut fh = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(fh, "2026-11-15T12:00:05Z ERROR appended failure").unwrap();
    fh.flush().unwrap();

    let new_ids = engine.poll_path(&path).unwrap();
    assert!(!new_ids.is_empty(), "followable file must ingest appends");
    assert_eq!(engine.len(), 2);
    let last = engine.preview(1).unwrap();
    assert_eq!(last.level, "error");
    assert!(last.message.contains("appended failure"));
}

#[test]
fn static_file_timeless_lines_inherit_previous_timestamp() {
    let mut engine = Engine::new();
    engine.ingest_path(&fixture("demo.log"), false).unwrap();
    let summary = engine.summary("").unwrap();
    let tmin = summary.tmin_ns.unwrap();
    let tmax = summary.tmax_ns.unwrap();
    // All events in demo.log belong to a ~3h window on 2026-11-15, never jumping to wall clock.
    let span_hours = (tmax - tmin) / 3_600_000_000_000;
    assert!(
        span_hours <= 4,
        "expected ~3h span on demo.log, got {span_hours}h ({tmin}..{tmax})"
    );
    let last_hour = engine.query("since:1h").unwrap();
    assert!(
        last_hour.len() > 60,
        "since:1h on demo.log should include timestamped Nov 15 events, got {}",
        last_hour.len()
    );
}

#[test]
fn bounded_context_reads_exact_neighbors_at_start_middle_end() {
    let mut engine = Engine::new();
    let raw = "INFO line1\nINFO line2\n\nERROR boom\nTraceback (most recent call last):\n  File \"a.py\", line 1\nRuntimeError: bad\nINFO line8\nINFO line9\n";
    engine
        .ingest_bytes(Origin::file("ctx.log"), raw.as_bytes().to_vec())
        .unwrap();

    // First event: no before lines, has after lines.
    let c0 = engine.context(Some(0), None, None, None, 2).unwrap();
    assert!(c0.before.is_empty(), "{:?}", c0.before);
    assert_eq!(c0.event_text, "INFO line1");
    assert_eq!(c0.after, vec!["INFO line2", ""]);

    // Folded traceback in the middle: preserves preceding blank line and trailing lines.
    let c2 = engine.context(Some(2), None, None, None, 2).unwrap();
    assert_eq!(c2.before, vec!["INFO line2", ""]);
    assert!(c2.event_text.starts_with("ERROR boom\nTraceback"));
    assert!(c2.stack.contains("RuntimeError: bad"));
    assert_eq!(c2.after, vec!["INFO line8", "INFO line9"]);

    // Last event: no after lines.
    let last_id = engine.len() - 1;
    let cl = engine.context(Some(last_id), None, None, None, 2).unwrap();
    assert_eq!(cl.event_text, "INFO line9");
    assert!(cl.after.is_empty(), "{:?}", cl.after);
    assert_eq!(cl.before, vec!["RuntimeError: bad", "INFO line8"]);
}

#[test]
fn pretty_json_fixture_reassembles_one_event_per_object() {
    let path = fixture("pretty_json.log");
    let raw = std::fs::read(&path).unwrap();
    let mut engine = Engine::new();
    engine.ingest_path(&path, false).unwrap();

    // 4 pretty JSON objects + 1 interleaved plain line = 5 events.
    assert_eq!(engine.len(), 5);
    let previews: Vec<_> = (0..engine.len())
        .filter_map(|id| engine.preview(id))
        .collect();

    // First object: nested fields, escaped braces/quotes in string, trace_id.
    assert_eq!(previews[0].level, "info");
    assert_eq!(previews[0].message, "request started");
    assert_eq!(previews[0].service, "gateway");
    assert!(previews[0].span_lines > 1);
    assert_eq!(
        previews[0].facets.get("meta.note").map(String::as_str),
        Some("braces { } and \"quoted\" value")
    );
    let ctx0 = engine.context(Some(0), None, None, None, 1).unwrap();
    assert!(ctx0.event_text.contains("\"meta\""));
    assert!(
        ctx0.stack.is_empty(),
        "pretty JSON without stack field must not dump body into stack: {:?}",
        ctx0.stack
    );

    // Second object: pino numeric level 50, status 503, err.stack extracted.
    assert_eq!(previews[1].level, "error");
    assert_eq!(previews[1].message, "upstream failed");
    assert_eq!(
        previews[1].facets.get("status").map(String::as_str),
        Some("503")
    );
    let ctx1 = engine.context(Some(1), None, None, None, 1).unwrap();
    assert!(ctx1.stack.contains("at proxy (gateway.js:12:5)"));
    assert!(!ctx1.stack.trim_start().starts_with("\"level\""));

    // Trace correlates both pretty JSON objects.
    let traced = engine.trace("pj-1");
    assert_eq!(traced.len(), 2);

    // Third event: interleaved plain line.
    assert_eq!(previews[2].level, "warn");
    assert!(previews[2].message.contains("interleaved plain line"));

    // Fourth object: no `msg` field falls back to compact single-line JSON, and
    // stack-like text inside JSON does not flip Unknown to Error.
    assert_eq!(previews[3].level, "unknown");
    assert!(!previews[3].message.contains('\n'));
    assert!(previews[3].message.contains("\"event\":\"heartbeat\""));
    let ctx3 = engine.context(Some(3), None, None, None, 1).unwrap();
    assert!(ctx3.stack.is_empty(), "stack: {:?}", ctx3.stack);

    // Fifth object: Docker Compose prefixed pretty JSON.
    assert_eq!(previews[4].level, "info");
    assert_eq!(previews[4].message, "compose pretty ok");
    assert_eq!(previews[4].service, "api_1");
    assert_eq!(previews[4].span_lines, 8);
    let ctx4 = engine.context(Some(4), None, None, None, 1).unwrap();
    assert!(ctx4.stack.is_empty(), "stack: {:?}", ctx4.stack);

    // Byte offsets round-trip identically into the raw fixture.
    for id in 0..engine.len() {
        let rec = engine.record(id).unwrap();
        let start = rec.offset as usize;
        let end = start + rec.len as usize;
        assert_eq!(engine.index.raw_bytes(id).unwrap(), &raw[start..end]);
    }
}

#[test]
fn chunked_ingest_reassembles_pretty_json_across_boundary() {
    let mut body = String::new();
    // Pad just past ~256 KiB chunk boundary so the pretty JSON straddles chunks.
    let pad_line = format!("INFO {} service=pad\n", "x".repeat(90));
    while body.len() < 256 * 1024 - 20 {
        body.push_str(&pad_line);
    }
    let expected_lines = body.lines().count();
    body.push_str("{\n");
    body.push_str("  \"level\": \"error\",\n");
    body.push_str("  \"msg\": \"straddling pretty json\",\n");
    body.push_str("  \"detail\": {\n");
    body.push_str("    \"chunk\": \"boundary\"\n");
    body.push_str("  }\n");
    body.push_str("}\n");

    let mut engine = Engine::new();
    engine
        .ingest_bytes(Origin::file("chunk_json.log"), body.into_bytes())
        .unwrap();
    assert_eq!(engine.len() as usize, expected_lines + 1);
    let last = engine.preview(engine.len() - 1).unwrap();
    assert_eq!(last.level, "error");
    assert_eq!(last.message, "straddling pretty json");
    assert_eq!(last.span_lines, 7);
}

#[test]
fn streaming_append_holds_pretty_json_until_closing_brace() {
    let mut engine = Engine::new();
    let fid = engine.ingest_live_stream(Origin::file("live_json.log"));
    let first = engine.append_bytes(fid, b"{\n  \"level\": \"error\",\n", true);
    assert!(first.is_empty());
    assert_eq!(engine.len(), 0);

    let second = engine.append_bytes(fid, b"  \"msg\": \"streamed json\"\n", true);
    assert!(second.is_empty());
    assert_eq!(engine.len(), 0);

    let third = engine.append_bytes(fid, b"}\n", true);
    assert_eq!(third, vec![0]);
    assert_eq!(engine.len(), 1);
    let ev = engine.preview(0).unwrap();
    assert_eq!(ev.level, "error");
    assert_eq!(ev.message, "streamed json");
    assert_eq!(ev.span_lines, 4);
}
