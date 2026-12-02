use logfog::Engine;

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn load_query() -> Engine {
    let mut engine = Engine::new();
    engine.ingest_path(&fixture("query.log"), false).unwrap();
    engine
}

#[test]
fn byte_offsets_round_trip() {
    let data = std::fs::read(fixture("query.log")).unwrap();
    let engine = load_query();
    assert!(engine.len() >= 5);
    let mut covered = vec![false; data.len()];
    for id in 0..engine.len() {
        let rec = engine.record(id).unwrap();
        let start = rec.offset as usize;
        let end = start + rec.len as usize;
        assert!(end <= data.len(), "offset {start}..{end} past eof");
        let raw = engine.index.raw_bytes(id).unwrap();
        assert_eq!(raw, &data[start..end]);
        for slot in covered.iter_mut().take(end).skip(start) {
            *slot = true;
        }
        assert!(rec.line >= 1);
    }
    // Every non-newline-only gap should be inside an event. This fixture has
    // no skipped blanks, so the events tile the file.
    assert!(covered.iter().all(|b| *b), "sparse index missed bytes");
    let first = engine.record(0).unwrap();
    assert_eq!(first.offset, 0);
    assert_eq!(first.line, 1);
    assert_eq!(logfog::index::sparse_record_size(), 32);
}

#[test]
fn facet_substring_and_regex_filters() {
    let engine = load_query();
    let msgs = |q: &str| {
        let ids = engine.query(q).unwrap();
        ids.into_iter()
            .map(|id| engine.preview(id).unwrap().message)
            .collect::<Vec<_>>()
    };

    let errors = msgs("level:error");
    assert!(errors.iter().any(|m| m.contains("timeout talking")));
    assert!(errors.iter().any(|m| m.contains("disk full")));
    assert!(errors.iter().any(|m| m.contains("missing widget")));
    assert!(!errors.iter().any(|m| m.contains("health")));
    assert_eq!(errors.len(), 3);

    let ge = msgs("status:>=500");
    assert_eq!(ge.len(), 2, "{ge:?}");
    assert!(ge
        .iter()
        .all(|m| m.contains("timeout") || m.contains("disk")));

    let not_health = msgs("-service:healthcheck");
    assert!(!not_health
        .iter()
        .any(|m| m.contains("health") || m == "ping"));
    assert!(not_health.len() < engine.len() as usize);

    let timeout = msgs("\"timeout\"");
    assert_eq!(timeout.len(), 2, "{timeout:?}");

    let disk = msgs("/disk full/");
    assert_eq!(disk, vec!["disk full".to_string()]);

    let combo = msgs("level:error -service:healthcheck status:>=500");
    assert_eq!(combo.len(), 2, "{combo:?}");
}

#[test]
fn trace_and_context_by_offset() {
    let engine = load_query();
    let traced = engine.trace("abc");
    assert_eq!(traced.len(), 1);
    assert_eq!(traced[0].message, "timeout talking to db");

    let by_req = engine.trace("r9");
    assert!(by_req.iter().any(|e| e.message.contains("missing widget")));

    let rec = engine.record(0).unwrap();
    let ctx = engine
        .context(None, Some(rec.file_id), Some(rec.offset), None, 20)
        .unwrap();
    assert_eq!(ctx.event.id, rec.id);
    assert!(!ctx.event_text.is_empty());
}

#[test]
fn sealed_blocks_compact_to_16b_and_preserve_origin_facets_and_lookups() {
    use logfog::types::Origin;

    let mut data = Vec::new();
    for i in 0..300u32 {
        let level = if i % 50 == 0 { 50 } else { 30 };
        let svc = if i % 2 == 0 { "api" } else { "worker" };
        let host_override = if i == 150 {
            r#","host":"override-h""#
        } else {
            ""
        };
        let line = format!(
            r#"{{"level":{level},"time":{},"msg":"req done","service":"{svc}","status":200,"trace_id":"tr-{}","id":{i}{host_override}}}"#,
            1_794_743_100_000i64 + i64::from(i),
            i / 3
        );
        data.extend_from_slice(line.as_bytes());
        data.push(b'\n');
    }

    let mut engine = Engine::new();
    let fid = engine
        .ingest_bytes(Origin::file("sealed.log"), data)
        .unwrap();
    assert_eq!(engine.len(), 300);

    // 2 sealed 128-event blocks (256 * 16 B = 4096 B) + 1 open 44-event block (44 * 32 B = 1408 B).
    assert_eq!(engine.index.sparse_index_bytes(), 256 * 16 + 44 * 32);

    // Default origin facets are elided on storage yet match queries and appear in previews.
    assert_eq!(engine.query("source:sealed.log").unwrap().len(), 300);
    assert_eq!(engine.query("host:override-h").unwrap(), vec![150]);
    let p0 = engine.preview(0).unwrap();
    assert_eq!(
        p0.facets.get("source").map(String::as_str),
        Some("sealed.log")
    );
    assert_eq!(
        p0.facets.get("time").map(String::as_str),
        Some("1794743100000")
    );
    let p150 = engine.preview(150).unwrap();
    assert_eq!(
        p150.facets.get("host").map(String::as_str),
        Some("override-h")
    );
    assert_eq!(p150.facets.get("id").map(String::as_str), Some("150"));

    // Multi-block find_by_offset & find_by_line round-trip cleanly across sealed and open blocks.
    for id in [0u32, 127, 128, 255, 256, 299] {
        let rec = engine.record(id).unwrap();
        assert_eq!(engine.index.find_by_offset(fid, rec.offset), Some(id));
        assert_eq!(engine.index.find_by_line(fid, rec.line), Some(id));
    }

    // Correlation trace works across sealed blocks.
    let traced = engine.trace("tr-42");
    assert_eq!(traced.len(), 3);
    assert_eq!(
        traced.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![126, 127, 128]
    );
}
