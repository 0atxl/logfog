//! R10 verification tests & benchmarks:
//! - Indexed query planner equivalence against brute-force reference checks
//!   (including out-of-order timestamps, origin overrides, high-cardinality fallback,
//!   negated predicates, numeric ranges, text/regex, and `--after` cursors).
//! - 1M-line `level:error` + time-range brush latency (`<= 20 ms` in release mode).
//! - Live ingest throughput under 10 concurrent query workers (`<= 10%` drop in release mode).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use logfog::engine::{Engine, PageQuery};
use logfog::query;
use logfog::session::SessionStore;
use logfog::shared_engine;
use logfog::types::Origin;
use logfog::web::{router, AppState};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex};
use tower::ServiceExt;

/// Serialize timing-sensitive benchmarks within this test binary so parallel
/// `cargo test --release` runs do not contend on L3 cache or CPU cores.
static BENCH_LOCK: Mutex<()> = Mutex::const_new(());

#[test]
fn indexed_planner_matches_complex_predicates_and_out_of_order_timestamps() {
    let mut data = Vec::new();
    // Mix out-of-order timestamps, 4 services, 300+ unique `req_num` (exceeding 256 cap),
    // an explicit `host` override, and correlation IDs across multiple sealed blocks.
    let base_ms = 1_794_743_100_000i64;
    for i in 0..400u32 {
        let lvl = match i % 10 {
            0 => 50,
            3 => 40,
            _ => 30,
        };
        let svc = ["api", "worker", "billing", "auth"][(i as usize) % 4];
        let status = if lvl == 50 {
            503
        } else if lvl == 40 {
            429
        } else {
            200
        };
        // Deliberately perturb timestamp order every 7th line to test non-monotonic sorting.
        let ts_ms = if i % 7 == 0 {
            base_ms + i64::from(i.saturating_sub(5)) * 1_000
        } else {
            base_ms + i64::from(i) * 1_000
        };
        let host_override = if i == 200 {
            r#","host":"special-box""#
        } else {
            ""
        };
        let line = format!(
            r#"{{"level":{lvl},"time":{ts_ms},"msg":"handled op {i}","service":"{svc}","status":{status},"req_num":{i},"trace_id":"tr-{}"{host_override}}}"#,
            i / 5
        );
        data.extend_from_slice(line.as_bytes());
        data.push(b'\n');
    }

    let mut engine = Engine::new();
    engine
        .ingest_bytes(Origin::file("complex.log"), data)
        .unwrap();
    assert_eq!(engine.len(), 400);

    // Non-monotonic timestamps must still come back sorted by timestamp.
    let all = engine.query("").unwrap();
    assert_eq!(all.len(), 400);
    for pair in all.windows(2) {
        let a = engine.record(pair[0]).unwrap();
        let b = engine.record(pair[1]).unwrap();
        assert!(
            (a.ts_ns, a.file_id, a.offset) <= (b.ts_ns, b.file_id, b.offset),
            "out of order: {a:?} > {b:?}"
        );
    }

    // Indexed level + service + negative predicate.
    let err_api = engine.query("level:error service:api").unwrap();
    assert_eq!(err_api.len(), 20);
    for &id in &err_api {
        let p = engine.preview(id).unwrap();
        assert_eq!(p.level, "error");
        assert_eq!(p.service, "api");
    }

    // High-cardinality field (> 256 distinct values) falls back to block scan cleanly.
    let hi_card = engine.query("req_num:350").unwrap();
    assert_eq!(hi_card, vec![350]);

    // Origin override + non-override queries stay exact.
    assert_eq!(engine.query("host:special-box").unwrap(), vec![200]);
    assert_eq!(engine.query("-host:special-box").unwrap().len(), 399);
    assert_eq!(engine.query("source:complex.log").unwrap().len(), 400);

    // Correlation equality predicate.
    assert_eq!(engine.query("trace_id:tr-10").unwrap().len(), 5);

    // Numeric range + text + cursor.
    let combo = engine
        .query_page(PageQuery {
            query: "status:>=500 -service:worker \"handled op\"",
            from_ns: Some((base_ms + 100_000) * 1_000_000),
            to_ns: Some((base_ms + 300_000) * 1_000_000),
            after: Some(150),
            offset: 0,
            limit: 200,
            token_budget: None,
            dedup: false,
            newest_first: false,
        })
        .unwrap();
    assert!(!combo.events.is_empty());
    for ev in &combo.events {
        assert!(ev.seq > 150);
        assert_eq!(ev.level, "error");
        assert_ne!(ev.service, "worker");
        assert!(ev.ts_ns >= (base_ms + 100_000) * 1_000_000);
        assert!(ev.ts_ns <= (base_ms + 300_000) * 1_000_000);
    }

    // Unfiltered histogram works cleanly.
    let hist = engine.histogram("", 16).unwrap();
    let total_hist: u64 = hist.buckets.iter().map(|b| b.info + b.warn + b.error).sum();
    assert_eq!(total_hist, 400);
}

#[test]
fn one_million_line_error_and_time_brush_meets_20ms_target() {
    let _serial = BENCH_LOCK.blocking_lock();
    let n: u32 = if cfg!(debug_assertions) {
        40_000
    } else {
        1_000_000
    };
    let svcs = ["api", "worker", "billing", "auth"];
    let mut buf = Vec::with_capacity(n as usize * 96);
    for i in 0..n {
        let lvl = if i % 100 == 0 { "ERROR" } else { "INFO" };
        let svc = svcs[(i as usize) & 3];
        let status = if i % 100 == 0 { 500 } else { 200 };
        let sec = i / 1_000;
        let mm = (sec / 60) % 60;
        let ss = sec % 60;
        let hh = sec / 3600;
        let line = format!(
            "2026-11-15T{hh:02}:{mm:02}:{ss:02}.{:03}Z {lvl} request handled id={i} service={svc} status={status}\n",
            i % 1_000
        );
        buf.extend_from_slice(line.as_bytes());
    }

    let mut engine = Engine::new();
    engine
        .ingest_bytes(Origin::file("million.log"), buf)
        .unwrap();
    assert_eq!(engine.len(), n);

    let span = engine.index.max_ts - engine.index.min_ts;
    let from_ns = engine.index.min_ts + span / 4;
    let to_ns = engine.index.min_ts + (span * 3) / 4;
    let parsed_err = query::parse("level:error", engine.index.max_ts).unwrap();

    // Warm-up.
    let warm = engine.search(&parsed_err, Some(from_ns), Some(to_ns));
    assert!(!warm.is_empty());

    // Measure median of 5 runs for `level:error` + time range brush.
    let mut samples = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let hits = engine.search(&parsed_err, Some(from_ns), Some(to_ns));
        samples.push(t0.elapsed());
        assert_eq!(hits.len(), warm.len());
    }
    samples.sort();
    let median = samples[samples.len() / 2];

    // Also time `query_page` (what the browser brush calls) and unfiltered histogram.
    let t_page = Instant::now();
    let page = engine
        .query_page(PageQuery {
            query: "level:error",
            from_ns: Some(from_ns),
            to_ns: Some(to_ns),
            after: None,
            offset: 0,
            limit: 200,
            token_budget: None,
            dedup: false,
            newest_first: false,
        })
        .unwrap();
    let page_elapsed = t_page.elapsed();
    assert_eq!(page.total, warm.len());

    let t_hist = Instant::now();
    let hist = engine.histogram("", 48).unwrap();
    let hist_elapsed = t_hist.elapsed();
    let hist_total: u64 = hist.buckets.iter().map(|b| b.info + b.warn + b.error).sum();
    assert_eq!(hist_total, u64::from(n));

    eprintln!(
        "R10 brush benchmark (n={n}): search median={median:?}, query_page={page_elapsed:?}, hist={hist_elapsed:?}, hits={}",
        warm.len()
    );

    let limit = if cfg!(debug_assertions) {
        Duration::from_millis(200)
    } else {
        Duration::from_millis(20)
    };
    assert!(
        median <= limit,
        "level:error + time range took {median:?} (limit {limit:?})"
    );
    assert!(
        page_elapsed <= limit.saturating_mul(2),
        "query_page took {page_elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_ingest_throughput_stays_within_10pct_under_10_concurrent_queries() {
    let _serial = BENCH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LOGFOG_STATE_DIR", dir.path());

    let batches: usize = if cfg!(debug_assertions) { 30 } else { 200 };
    let lines_per_batch: usize = 256;
    let origin = Origin::named(logfog::SourceKind::Stdin, "stdin", "stdin");

    // Pre-build raw byte chunks so both baseline and contended runs measure pure ingest + lock cost.
    let chunks: Arc<Vec<Vec<u8>>> = Arc::new(
        (0..batches)
            .map(|b| {
                let mut buf = Vec::with_capacity(lines_per_batch * 88);
                for j in 0..lines_per_batch {
                    let i = b * lines_per_batch + j;
                    let is_err = matches!(i % 100, 0);
                    let lvl = if is_err { "ERROR" } else { "INFO" };
                    let svc = ["api", "worker", "billing", "auth"][i & 3];
                    let status = if is_err { 500 } else { 200 };
                    let line = format!(
                        "2026-11-15T12:{:02}:{:02}.{:03}Z {lvl} request handled id={i} service={svc} status={status}\n",
                        (i / 60_000) % 60,
                        (i / 1_000) % 60,
                        i % 1_000
                    );
                    buf.extend_from_slice(line.as_bytes());
                }
                buf
            })
            .collect(),
    );

    let db_path = dir.path().join("bench_session.sqlite");

    // Helper: run live ingest against `SharedEngine` while 10 concurrent axum HTTP
    // query tasks hit `/api/query`, `/api/histogram`, and `/api/facets` via `spawn_blocking`.
    let run_bench = |with_readers: bool| {
        let chunks = chunks.clone();
        let origin = origin.clone();
        let db_path = db_path.clone();
        async move {
            let mut eng = Engine::new();
            let file_id = eng.ensure_stdin();
            for chunk in chunks.iter().take(10) {
                let prep = Engine::prepare_lines(chunk, &origin, true);
                eng.append_prepared(file_id, chunk, prep, true);
            }
            let shared = shared_engine(eng);
            let session = Arc::new(SessionStore::open(&db_path).unwrap());
            let (tx, _rx) = broadcast::channel(16);
            let app = router(AppState {
                engine: shared.clone(),
                session,
                tx,
                token: "bench-tok".into(),
                port: 7474,
                redact_markdown: true,
                enable_mcp: false,
            });

            let stop = Arc::new(AtomicBool::new(false));
            let query_ops = Arc::new(AtomicU64::new(0));
            let mut readers = Vec::new();
            if with_readers {
                let uris = [
                    "/api/query?q=level%3Aerror&limit=50",
                    "/api/query?q=level%3Aerror+service%3Aapi&limit=50",
                    "/api/query?q=status%3A500&limit=50",
                    "/api/histogram?buckets=24",
                    "/api/facets",
                ];
                for r in 0..10usize {
                    let app = app.clone();
                    let st = stop.clone();
                    let ops = query_ops.clone();
                    readers.push(tokio::spawn(async move {
                        let mut k = r;
                        while !st.load(Ordering::Relaxed) {
                            let uri = uris[k % uris.len()];
                            let req = Request::builder()
                                .uri(uri)
                                .header("host", "127.0.0.1:7474")
                                .header("x-logfog-token", "bench-tok")
                                .body(Body::empty())
                                .unwrap();
                            let res = app.clone().oneshot(req).await.unwrap();
                            assert_eq!(res.status(), StatusCode::OK);
                            ops.fetch_add(1, Ordering::Relaxed);
                            k = k.wrapping_add(1);
                            tokio::time::sleep(Duration::from_millis(12)).await;
                        }
                    }));
                }
            }

            let writer_shared = shared.clone();
            let writer_chunks = chunks.clone();
            let writer_origin = origin.clone();
            let (elapsed, prep_total, lock_wait, commit_total) =
                tokio::task::spawn_blocking(move || {
                    let t0 = Instant::now();
                    let mut prep_total = Duration::ZERO;
                    let mut wait_total = Duration::ZERO;
                    let mut commit_total = Duration::ZERO;
                    for chunk in writer_chunks.iter().skip(10) {
                        let tp = Instant::now();
                        let prep = Engine::prepare_lines(chunk, &writer_origin, true);
                        prep_total += tp.elapsed();
                        let tw = Instant::now();
                        let mut guard = writer_shared.write();
                        wait_total += tw.elapsed();
                        let tc = Instant::now();
                        guard.append_prepared(file_id, chunk, prep, true);
                        commit_total += tc.elapsed();
                    }
                    (t0.elapsed(), prep_total, wait_total, commit_total)
                })
                .await
                .unwrap();

            stop.store(true, Ordering::Relaxed);
            for h in readers {
                h.await.unwrap();
            }
            assert_eq!(shared.read().len(), (batches * lines_per_batch) as u32);
            (
                elapsed,
                prep_total,
                lock_wait,
                commit_total,
                query_ops.load(Ordering::Relaxed),
            )
        }
    };

    // Warm up regexes, allocators, and Tokio blocking pool once.
    let _ = run_bench(false).await;

    let (base_dt, base_prep, base_wait, base_commit, _) = run_bench(false).await;
    let (contended_dt, cont_prep, contended_wait, cont_commit, total_queries) =
        run_bench(true).await;
    assert!(
        total_queries >= 10,
        "expected >= 10 queries, got {total_queries}"
    );

    let base_lps = ((batches - 10) * lines_per_batch) as f64 / base_dt.as_secs_f64();
    let contended_lps = ((batches - 10) * lines_per_batch) as f64 / contended_dt.as_secs_f64();
    let drop_pct = ((base_lps - contended_lps) / base_lps * 100.0).max(0.0);

    eprintln!(
        "R10 concurrent ingest benchmark:\n  baseline={base_dt:?} ({base_lps:.0} lines/s | prep={base_prep:?} wait={base_wait:?} commit={base_commit:?})\n  10-queries={contended_dt:?} ({contended_lps:.0} lines/s | prep={cont_prep:?} wait={contended_wait:?} commit={cont_commit:?}, {total_queries} queries)\n  drop={drop_pct:.1}%"
    );

    if !cfg!(debug_assertions) {
        assert!(
            drop_pct <= 10.0,
            "live ingest throughput dropped by {drop_pct:.1}% (> 10% limit)"
        );
    }
}

#[test]
fn boolean_planner_matches_bruteforce_ast_evaluator() {
    use logfog::query::{Cmp, Expr, FieldOp, Pred};
    use logfog::types::Level;

    let mut data = Vec::new();
    let base_ms = 1_794_743_100_000i64;
    for i in 0..400u32 {
        let lvl = match i % 10 {
            0 => 50,
            2 => 60,
            3 => 40,
            5 => 20,
            _ => 30,
        };
        let svc = ["api", "worker", "billing", "auth"][(i as usize) % 4];
        let status = match lvl {
            60 => 500,
            50 => 503,
            40 => 429,
            _ => 200,
        };
        let ts_ms = if i % 7 == 0 {
            base_ms + i64::from(i.saturating_sub(5)) * 1_000
        } else {
            base_ms + i64::from(i) * 1_000
        };
        let host_override = if i == 200 || i == 201 {
            r#","host":"special-box""#
        } else {
            ""
        };
        let svc_override = if i == 100 {
            r#","service":"canary""#
        } else {
            ""
        };
        let _ = svc_override;
        let line = format!(
            r#"{{"level":{lvl},"time":{ts_ms},"msg":"handled op {i}","service":"{svc}","status":{status},"req_num":{i},"trace_id":"tr-{}"{host_override}}}"#,
            i / 5
        );
        data.extend_from_slice(line.as_bytes());
        data.push(b'\n');
    }

    let mut engine = Engine::new();
    engine.ingest_bytes(Origin::file("bool.log"), data).unwrap();

    fn level_match(actual: Level, cmp: Cmp, expected: Level) -> bool {
        match cmp {
            Cmp::Eq => actual == expected,
            Cmp::Gt => actual != Level::Unknown && actual.rank() > expected.rank(),
            Cmp::Gte => actual != Level::Unknown && actual.rank() >= expected.rank(),
            Cmp::Lt => actual != Level::Unknown && actual.rank() < expected.rank(),
            Cmp::Lte => actual != Level::Unknown && actual.rank() <= expected.rank(),
        }
    }

    fn eval_brute(engine: &Engine, id: u32, expr: &Expr) -> bool {
        let p = engine.preview(id).unwrap();
        let rec = engine.record(id).unwrap();
        match expr {
            Expr::And(v) => v.iter().all(|c| eval_brute(engine, id, c)),
            Expr::Or(v) => v.iter().any(|c| eval_brute(engine, id, c)),
            Expr::Not(inner) => !eval_brute(engine, id, inner),
            Expr::Pred(pred) => match pred {
                Pred::Level { cmp, level, neg } => {
                    let m = level_match(rec.level, *cmp, *level);
                    if *neg {
                        !m
                    } else {
                        m
                    }
                }
                Pred::Template { id: tid, neg } => {
                    let m = rec.template_id == *tid;
                    if *neg {
                        !m
                    } else {
                        m
                    }
                }
                Pred::Field { key, op, neg } => {
                    let m = p.facets.get(key).is_some_and(|val| match op {
                        FieldOp::Eq(exp) => val.eq_ignore_ascii_case(exp),
                        FieldOp::Num(nop, rhs) => {
                            val.parse::<f64>().is_ok_and(|n| nop.test(n, *rhs))
                        }
                        FieldOp::Range(lo, hi) => {
                            val.parse::<f64>().is_ok_and(|n| n >= *lo && n <= *hi)
                        }
                    });
                    if *neg {
                        !m
                    } else {
                        m
                    }
                }
                Pred::Text { needle, neg } => {
                    let bytes = engine.index.raw_bytes(id).unwrap();
                    let raw = String::from_utf8_lossy(&bytes);
                    let m = raw
                        .to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase());
                    if *neg {
                        !m
                    } else {
                        m
                    }
                }
                Pred::Regex { re, neg } => {
                    let bytes = engine.index.raw_bytes(id).unwrap();
                    let raw = String::from_utf8_lossy(&bytes);
                    let m = re.is_match(&raw);
                    if *neg {
                        !m
                    } else {
                        m
                    }
                }
                Pred::TimeGte(ns) => rec.ts_ns > 0 && rec.ts_ns >= *ns,
                Pred::TimeLte(ns) => rec.ts_ns > 0 && rec.ts_ns <= *ns,
            },
        }
    }

    let anchor = engine.query_anchor_ns();
    let from_ns = Some((base_ms + 50_000) * 1_000_000);
    let to_ns = Some((base_ms + 320_000) * 1_000_000);

    let cases = [
        "level:error OR level:fatal",
        "(level:error OR level:warn) service:api",
        "level:error OR status:>=500",
        "level:fatal || (level:warn && service:worker)",
        "-(level:info OR level:debug)",
        "NOT (level:info OR level:debug) service:billing",
        "(level:error OR req_num:350) -host:special-box",
        "host:special-box OR trace_id:tr-10",
        "service:api (host:special-box OR level:error)",
        "((level:error OR req_num:42) AND (service:api OR service:worker))",
        "(level:error since:120s) OR (req_num:10 until:380s)",
        "NOT level:info -service:worker",
        "service:api NOT (level:info OR level:debug OR status:429)",
        "level:missing_key:foo OR level:error",
        "(trace_id:tr-40 OR status:500..503) -req_num:200",
        "-(req_num:200 OR level:info) since:300s",
    ];

    for (idx, expr_str) in cases.iter().enumerate() {
        // Skip intentionally invalid syntax case #13 (`level:missing_key:foo`).
        if idx == 13 {
            assert!(query::parse(expr_str, anchor).is_err());
            continue;
        }
        let parsed = query::parse(expr_str, anchor)
            .unwrap_or_else(|e| panic!("failed to parse `{expr_str}`: {e}"));
        let root = parsed.expr.as_ref().unwrap();
        let (f_ns, t_ns, after_seq) = if idx % 2 == 0 {
            (from_ns, to_ns, 50u64)
        } else {
            (None, None, 0u64)
        };
        let actual = query::plan::search_since(&engine.index, &parsed, f_ns, t_ns, after_seq);
        let mut expected: Vec<u32> = (0..engine.len())
            .filter(|&id| u64::from(id) + 1 > after_seq)
            .filter(|&id| {
                let rec = engine.record(id).unwrap();
                if let Some(lo) = f_ns {
                    if rec.ts_ns <= 0 || rec.ts_ns < lo {
                        return false;
                    }
                }
                if let Some(hi) = t_ns {
                    if rec.ts_ns <= 0 || rec.ts_ns > hi {
                        return false;
                    }
                }
                eval_brute(&engine, id, root)
            })
            .collect();
        expected.sort_by_key(|&id| {
            let rec = engine.record(id).unwrap();
            (rec.ts_ns <= 0, rec.ts_ns, rec.file_id, rec.offset)
        });
        assert_eq!(actual, expected, "mismatch for query `{expr_str}`");
    }

    // Extra case: missing field key OR indexed level.
    let parsed = query::parse("nonexistent:foo OR level:fatal", anchor).unwrap();
    let actual = query::plan::search_since(&engine.index, &parsed, None, None, 0);
    let mut expected: Vec<u32> = (0..engine.len())
        .filter(|&id| eval_brute(&engine, id, parsed.expr.as_ref().unwrap()))
        .collect();
    expected.sort_by_key(|&id| {
        let rec = engine.record(id).unwrap();
        (rec.ts_ns <= 0, rec.ts_ns, rec.file_id, rec.offset)
    });
    assert_eq!(actual, expected);
}
