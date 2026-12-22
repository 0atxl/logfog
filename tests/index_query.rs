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

#[test]
fn relative_time_bounds_anchor_to_wall_clock_for_live_and_max_ts_for_static() {
    use logfog::spool::RollingSpoolWriter;
    use logfog::types::{Origin, SourceKind};

    const SEC: i64 = 1_000_000_000;
    const MIN: i64 = 60 * SEC;
    // Fixed synthetic wall clock: 2026-12-02T12:00:00Z
    let now_ns = logfog::timeutil::parse_time_str("2026-12-02T12:00:00Z").unwrap();

    // 1. Static historical fixture (2026-11-15 timestamps): `since:` and `until:` stay anchored
    //    to `max_ts`, NOT wall clock, so historical files still match.
    let mut static_eng = Engine::new();
    static_eng.set_clock_override_ns(Some(now_ns));
    static_eng
        .ingest_path(&fixture("query.log"), false)
        .unwrap();
    assert!(!static_eng.index.has_live_source());
    assert_eq!(static_eng.query_anchor_ns(), static_eng.index.max_ts);
    let recent_static = static_eng.query("since:2s").unwrap();
    assert!(!recent_static.is_empty());
    let mid_static = static_eng.query("since:4s until:1s").unwrap();
    assert!(!mid_static.is_empty());
    assert!(mid_static.len() < static_eng.len() as usize);

    // 2. Live source (`ingest_live_bytes`, equivalent to piped stdin): `since:2m` and
    //    `since:5m until:1m` anchor to wall clock.
    let live_log = concat!(
        "2026-12-02T11:50:00Z INFO old_10m\n",
        "2026-12-02T11:57:00Z INFO mid_3m\n",
        "2026-12-02T11:59:30Z ERROR fresh_30s\n",
    );
    let mut live_eng = Engine::new();
    live_eng.set_clock_override_ns(Some(now_ns));
    live_eng
        .ingest_live_bytes(
            Origin::named(SourceKind::Stdin, "stdin", "stdin"),
            live_log.as_bytes().to_vec(),
        )
        .unwrap();
    assert!(live_eng.index.has_live_source());
    assert_eq!(live_eng.query_anchor_ns(), now_ns);
    let since_2m = live_eng.query("since:2m").unwrap();
    assert_eq!(since_2m.len(), 1);
    assert!(live_eng
        .preview(since_2m[0])
        .unwrap()
        .message
        .contains("fresh_30s"));

    // Symmetry: `since:5m until:1m` returns only `mid_3m` (3m before wall clock).
    let window = live_eng.query("since:5m until:1m").unwrap();
    assert_eq!(window.len(), 1);
    assert!(live_eng
        .preview(window[0])
        .unwrap()
        .message
        .contains("mid_3m"));

    // 3. Detached rolling spool session with `@@@LOGFOG-STREAM ... ts=<unix_ns>` markers:
    //    timeless lines retain their original spool arrival time rather than query-time `now`,
    //    while explicit in-line timestamps still take precedence over marker `ts=`.
    let dir = tempfile::tempdir().unwrap();
    let mut writer =
        RollingSpoolWriter::open(dir.path().to_path_buf(), 1024 * 1024, true, false).unwrap();
    let old_ts = now_ns - 10 * MIN;
    let mid_ts = now_ns - 3 * MIN;
    let fresh_ts = now_ns - 30 * SEC;
    writer
        .write_record(
            format!("@@@LOGFOG-STREAM stdout ts={old_ts}\nINFO timeless_old_10m\n").as_bytes(),
        )
        .unwrap();
    writer
        .write_record(
            format!("@@@LOGFOG-STREAM stderr ts={mid_ts} service=worker\nWARN timeless_mid_3m\n")
                .as_bytes(),
        )
        .unwrap();
    writer
        .write_record(
            format!("@@@LOGFOG-STREAM stdout ts={fresh_ts}\nERROR timeless_fresh_30s\n").as_bytes(),
        )
        .unwrap();
    writer
        .write_record(
            format!(
                "@@@LOGFOG-STREAM stdout ts={fresh_ts}\n2026-12-02T11:45:00Z INFO explicit_old_ts\n"
            )
            .as_bytes(),
        )
        .unwrap();

    let mut attached = Engine::new();
    attached.set_clock_override_ns(Some(now_ns));
    attached
        .ingest_session_dir(dir.path(), "session:dev")
        .unwrap();
    assert!(attached.index.has_live_source());

    let att_2m = attached.query("since:2m").unwrap();
    assert_eq!(att_2m.len(), 1);
    assert!(attached
        .preview(att_2m[0])
        .unwrap()
        .message
        .contains("timeless_fresh_30s"));

    let att_window = attached.query("since:5m until:1m").unwrap();
    assert_eq!(att_window.len(), 1);
    let mid_prev = attached.preview(att_window[0]).unwrap();
    assert!(mid_prev.message.contains("timeless_mid_3m"));
    assert_eq!(
        mid_prev.facets.get("stream").map(String::as_str),
        Some("stderr")
    );

    // 4. Mixed sources (historical static file + attached live session): anchors to wall clock.
    let mut mixed = Engine::new();
    mixed.set_clock_override_ns(Some(now_ns));
    mixed.ingest_path(&fixture("query.log"), false).unwrap();
    mixed.ingest_session_dir(dir.path(), "session:dev").unwrap();
    assert!(mixed.index.has_live_source());
    let mixed_2m = mixed.query("since:2m").unwrap();
    assert_eq!(mixed_2m.len(), 1);
    assert!(mixed
        .preview(mixed_2m[0])
        .unwrap()
        .message
        .contains("timeless_fresh_30s"));

    // 5. `--follow` on a file (`followable = true`) marks the source live -> wall-clock anchor.
    let mut followed = Engine::new();
    followed.set_clock_override_ns(Some(now_ns));
    followed.ingest_path(&fixture("query.log"), true).unwrap();
    assert!(followed.index.has_live_source());
    assert_eq!(followed.query("since:2m").unwrap().len(), 0);
}

#[test]
fn or_grouping_and_negation_queries() {
    let engine = load_query();
    let msgs = |q: &str| {
        let ids = engine.query(q).unwrap();
        ids.into_iter()
            .map(|id| engine.preview(id).unwrap().message)
            .collect::<Vec<_>>()
    };

    let err_or_500 = msgs("level:error OR status:>=500");
    assert_eq!(err_or_500.len(), 3, "{err_or_500:?}");
    assert!(err_or_500.iter().any(|m| m.contains("timeout talking")));
    assert!(err_or_500.iter().any(|m| m.contains("disk full")));
    assert!(err_or_500.iter().any(|m| m.contains("missing widget")));

    let grouped = msgs("(level:error OR level:warn) service:api");
    let expected_grouped = {
        let mut a = engine.query("level:error service:api").unwrap();
        let b = engine.query("level:warn service:api").unwrap();
        a.extend(b);
        a.sort_unstable();
        a.dedup();
        a
    };
    assert_eq!(
        engine
            .query("(level:error OR level:warn) service:api")
            .unwrap(),
        expected_grouped
    );
    assert!(!grouped.is_empty());

    // `-(...)` and `NOT (...)`.
    let not_info_dbg = engine.query("-(level:info OR level:debug)").unwrap();
    let not_info_dbg_kw = engine.query("NOT (level:info OR level:debug)").unwrap();
    assert_eq!(not_info_dbg, not_info_dbg_kw);
    for &id in &not_info_dbg {
        let lvl = engine.preview(id).unwrap().level;
        assert!(lvl != "info" && lvl != "debug", "unexpected level {lvl}");
    }

    // `NOT service:healthcheck` matches `-service:healthcheck`.
    assert_eq!(
        engine.query("NOT service:healthcheck").unwrap(),
        engine.query("-service:healthcheck").unwrap()
    );

    // Time bounds inside OR branches.
    let time_or = engine
        .query("(level:error since:2s) OR /disk full/")
        .unwrap();
    assert!(!time_or.is_empty());
    assert!(time_or
        .iter()
        .any(|&id| engine.preview(id).unwrap().message.contains("disk full")));

    // Negated time bound returns only events strictly before the cutoff (or timeless).
    let recent = engine.query("since:2s").unwrap();
    let older = engine.query("-since:2s").unwrap();
    assert_eq!(recent.len() + older.len(), engine.len() as usize);
    for id in &recent {
        assert!(!older.contains(id));
    }

    // Lowercase `or` stays a literal substring search.
    let lit_or = engine.query("or").unwrap();
    for &id in &lit_or {
        let bytes = engine.index.raw_bytes(id).unwrap();
        let raw = String::from_utf8_lossy(&bytes).to_lowercase();
        assert!(raw.contains("or"), "expected literal 'or' in {raw}");
    }

    // Invalid syntax surfaces an error cleanly.
    assert!(engine.query("(level:error").is_err());
}
