use logfog::Engine;
use std::time::{Duration, Instant};

#[test]
fn live_append_scales_linearly() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LOGFOG_STATE_DIR", dir.path());
    let mut engine = Engine::new();
    let id = engine.ensure_stdin();
    let started = Instant::now();
    for i in 0..10_000 {
        let line = format!("INFO request completed id={i} service=api status=200\n");
        engine.append_bytes(id, line.as_bytes(), true);
    }
    let first = started.elapsed();
    for i in 10_000..40_000 {
        let line = format!("INFO request completed id={i} service=api status=200\n");
        engine.append_bytes(id, line.as_bytes(), true);
    }
    let total = started.elapsed();
    let rest = total.saturating_sub(first);
    assert!(
        rest < first.saturating_mul(12).max(Duration::from_secs(8)),
        "10k took {first:?}, the next 30k took {rest:?}"
    );
    assert!(total < Duration::from_secs(30), "{total:?}");
    assert_eq!(engine.len(), 40_000);
}

#[test]
fn timestamped_batch_is_not_slow() {
    use logfog::types::Origin;
    let mut engine = Engine::new();
    let n = 8_000u32;
    let mut buf = Vec::new();
    for i in 0..n {
        let line = format!("2026-11-15T12:00:00Z INFO request completed id={i} service=api status=200 path=/api/v1/users\n");
        buf.extend(line.as_bytes());
    }
    let started = Instant::now();
    engine.ingest_bytes(Origin::file("bench.log"), buf).unwrap();
    let elapsed = started.elapsed();
    let limit = if cfg!(debug_assertions) {
        Duration::from_secs(8)
    } else {
        Duration::from_millis(800)
    };
    assert!(
        elapsed < limit,
        "batch of {n} timestamped lines took {elapsed:?} (limit {limit:?})"
    );
    assert_eq!(engine.len(), n);
}
