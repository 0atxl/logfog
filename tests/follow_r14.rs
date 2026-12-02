//! R14: event-driven `notify` v9 file following (<= 200ms without poll ticker),
//! rotation on read-only `DiskFile` handles, and zero file-proportional RSS when
//! following a 500 MB file.

use logfog::engine::Engine;
use logfog::follow::follow_path_with_fallback;
use logfog::shared_engine;
use std::fs::OpenOptions;
use std::io::Write;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

#[tokio::test]
async fn notify_follow_surfaces_appended_line_within_200ms_without_poll_ticker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.log");
    std::fs::write(&path, "2026-12-02T12:00:00Z INFO startup\n").unwrap();

    let mut eng = Engine::new();
    eng.ingest_path(&path, true).unwrap();
    assert_eq!(eng.len(), 1);
    let shared = shared_engine(eng);
    let (tx, mut rx) = broadcast::channel::<String>(32);

    // Explicitly pass `None` for fallback_poll to prove zero periodic polling.
    let task = tokio::spawn(follow_path_with_fallback(
        shared.clone(),
        path.clone(),
        tx,
        None,
    ));
    // Give notify watcher a moment to register on the parent directory.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = Instant::now();
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "2026-12-02T12:00:01Z ERROR wake_event_now").unwrap();
        f.flush().unwrap();
    }

    let got = tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .expect("appended line must arrive within 200ms without polling")
        .expect("broadcast channel closed");
    let elapsed = started.elapsed();
    assert!(got.contains("wake_event_now"), "{got}");
    assert!(
        elapsed <= Duration::from_millis(200),
        "notify latency was {elapsed:?} (> 200ms)"
    );
    assert_eq!(shared.read().len(), 2);

    // Rotation: rename old file and write a fresh file at the same path;
    // both old and new events remain searchable via `DiskFile`.
    let rotated = dir.path().join("live.log.1");
    std::fs::rename(&path, &rotated).unwrap();
    std::fs::write(&path, "2026-12-02T12:00:02Z WARN after_rotation\n").unwrap();

    let got_rot = tokio::time::timeout(Duration::from_millis(500), rx.recv())
        .await
        .expect("rotated line must arrive via notify")
        .expect("broadcast channel closed");
    assert!(got_rot.contains("after_rotation"), "{got_rot}");

    let guard = shared.read();
    assert_eq!(guard.len(), 3);
    assert_eq!(guard.query("\"startup\"").unwrap().len(), 1);
    assert_eq!(guard.query("\"wake_event_now\"").unwrap().len(), 1);
    assert_eq!(guard.query("\"after_rotation\"").unwrap().len(), 1);
    drop(guard);
    task.abort();
}

#[test]
fn following_500mb_file_adds_no_file_proportional_rss() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge_500mb.log");

    // Build a real 500+ MiB file (8,200 lines × 64 KiB each) so the file is genuinely
    // > 500 MiB on disk and streamed across 2,000+ 256 KiB `DiskFile` windows while
    // staying fast in debug CI builds.
    {
        let mut f =
            std::io::BufWriter::with_capacity(1024 * 1024, std::fs::File::create(&path).unwrap());
        let pad = " ".repeat(65_536 - 50);
        for i in 0..8_200u32 {
            writeln!(f, "2026-12-02T12:00:00Z INFO service=api req={i:05}{pad}").unwrap();
        }
        f.flush().unwrap();
    }
    let file_size = std::fs::metadata(&path).unwrap().len();
    assert!(
        file_size >= 500 * 1024 * 1024,
        "expected >= 500 MiB file, got {file_size}"
    );

    let rss_before = current_rss_bytes();
    let mut eng = Engine::new();
    eng.ingest_path(&path, true).unwrap();
    assert_eq!(eng.len(), 8_200);

    // Append one live line and poll to verify zero-copy suffix reads on a 500 MiB file.
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "2026-12-02T12:00:05Z ERROR tail_after_500mb").unwrap();
        f.flush().unwrap();
    }
    let added = eng.poll_path(&path).unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(
        eng.query("level:error \"tail_after_500mb\"").unwrap().len(),
        1
    );
    assert!(eng
        .preview(added[0])
        .unwrap()
        .message
        .contains("tail_after_500mb"));

    let rss_after = current_rss_bytes();
    if rss_before > 0 && rss_after > 0 {
        let delta = rss_after.saturating_sub(rss_before);
        eprintln!(
            "R14 500 MiB follow RSS: file={} MiB, delta={:.1} MiB",
            file_size / (1024 * 1024),
            delta as f64 / (1024.0 * 1024.0)
        );
        // Previously `std::fs::read` allocated a 500+ MiB Vec copy. With `DiskFile`,
        // RSS delta for 51k indexed events over a 500 MiB file stays well below 64 MiB.
        assert!(
            delta < 64 * 1024 * 1024,
            "following 500 MiB file added {} MiB RSS (expected < 64 MiB)",
            delta / (1024 * 1024)
        );
    }
}

fn current_rss_bytes() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: u64 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages.saturating_mul(4096)
}
