use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use logfog::{Engine, Origin};
use std::fmt::Write as _;
use std::hint::black_box;
use std::time::Duration;

fn synthetic_ndjson(lines: usize) -> Vec<u8> {
    let services = ["api", "worker", "billing", "auth"];
    let base_ms = 1_794_743_100_000i64;
    let mut out = String::with_capacity(lines * 128);
    for i in 0..lines {
        let level = match i % 20 {
            0 => 60,
            1 | 10 => 50,
            3 | 7 | 13 => 40,
            _ => 30,
        };
        let status = match level {
            60 => 500,
            50 => 503,
            40 => 429,
            _ => 200,
        };
        let svc = services[i % services.len()];
        let ts_ms = base_ms + (i as i64) * 100;
        let _ = writeln!(
            out,
            r#"{{"level":{level},"time":{ts_ms},"msg":"handled request op {i}","service":"{svc}","status":{status},"trace_id":"tr-{}"}}"#,
            i / 5
        );
    }
    out.into_bytes()
}

fn bench_core(c: &mut Criterion) {
    let mut group = c.benchmark_group("core");
    group
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .sample_size(20);

    let ingest_data = synthetic_ndjson(10_000);
    group.throughput(Throughput::Elements(10_000));
    group.bench_function("ingest_ndjson_10k", |b| {
        b.iter(|| {
            let mut engine = Engine::new();
            engine
                .ingest_bytes(Origin::file("bench_ingest.log"), ingest_data.clone())
                .expect("ingest benchmark fixture");
            black_box(engine.len())
        });
    });

    let mut engine = Engine::new();
    engine
        .ingest_bytes(Origin::file("bench_query.log"), synthetic_ndjson(50_000))
        .expect("ingest query fixture");

    group.throughput(Throughput::Elements(50_000));
    group.bench_function("query_indexed_level_and_service", |b| {
        b.iter(|| {
            let hits = engine
                .query(black_box("level:error service:api"))
                .expect("indexed query");
            black_box(hits.len())
        });
    });

    group.bench_function("query_boolean_or_grouped", |b| {
        b.iter(|| {
            let hits = engine
                .query(black_box("(level:error OR status:>=500) service:api"))
                .expect("boolean OR query");
            black_box(hits.len())
        });
    });

    group.bench_function("histogram_48_buckets", |b| {
        b.iter(|| {
            let hist = engine.histogram(black_box(""), 48).expect("histogram");
            black_box(hist.buckets.len())
        });
    });

    group.finish();
}

criterion_group!(benches, bench_core);
criterion_main!(benches);
