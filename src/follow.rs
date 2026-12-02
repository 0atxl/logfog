//! Live tail: notify + poll for files, and micro-batched parse-outside-lock
//! line streaming for stdin, SSH, Docker, and journald.

use crate::engine::Engine;
use crate::sources;
use crate::types::{Origin, SourceKind};
use crate::SharedEngine;
use anyhow::Result;
use notify::Watcher;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::broadcast;

const BATCH_MAX_BYTES: usize = 64 * 1024;
const BATCH_MAX_LINES: usize = 256;
/// Slow fallback poll only for network filesystems (NFS/SMB) where kernel notify does not fire.
const NETWORK_FS_FALLBACK_POLL: Duration = Duration::from_secs(10);
const SESSION_FALLBACK_POLL: Duration = Duration::from_secs(5);
const HELD_TAIL_FLUSH_DELAY: Duration = Duration::from_millis(450);

pub async fn follow_path(engine: SharedEngine, path: PathBuf, tx: broadcast::Sender<String>) {
    follow_path_with_fallback(engine, path, tx, Some(NETWORK_FS_FALLBACK_POLL)).await;
}

/// Event-driven file follower backed by `notify` v9. When `fallback_poll` is `None`,
/// zero periodic polling occurs (pure kernel file-watcher events + one-shot held-stack flush).
pub async fn follow_path_with_fallback(
    engine: SharedEngine,
    path: PathBuf,
    tx: broadcast::Sender<String>,
    fallback_poll: Option<Duration>,
) {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let target_name = path.file_name().map(|s| s.to_os_string());
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(16);
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                let relevant = ev.paths.is_empty()
                    || target_name.as_ref().is_none_or(|want| {
                        ev.paths
                            .iter()
                            .any(|p| p.file_name().is_some_and(|n| n == want.as_os_str()))
                    });
                if relevant {
                    let _ = wake_tx.try_send(());
                }
            }
        }) {
            Ok(w) => w,
            Err(err) => {
                eprintln!("logfog: notify: {err}");
                return;
            }
        };
    if let Err(err) = watcher.watch(&parent, notify::RecursiveMode::NonRecursive) {
        eprintln!("logfog: watch {}: {err}", parent.display());
    }
    let mut fallback = fallback_poll.map(|period| {
        let mut iv = tokio::time::interval(period);
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        iv
    });
    if let Some(iv) = fallback.as_mut() {
        iv.tick().await; // consume immediate first tick
    }
    let mut held_tail = false;
    loop {
        if held_tail {
            let flush = tokio::time::sleep(HELD_TAIL_FLUSH_DELAY);
            tokio::pin!(flush);
            tokio::select! {
                res = wake_rx.recv() => { if res.is_none() { break; } }
                _ = &mut flush => {}
                _ = async {
                    match fallback.as_mut() {
                        Some(iv) => { iv.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        } else {
            tokio::select! {
                res = wake_rx.recv() => { if res.is_none() { break; } }
                _ = async {
                    match fallback.as_mut() {
                        Some(iv) => { iv.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
        // Coalesce any bursts queued while waking.
        while wake_rx.try_recv().is_ok() {}
        let eng = engine.clone();
        let p = path.clone();
        let (ids, still_held) = tokio::task::spawn_blocking(move || {
            let mut guard = eng.write();
            let ids = guard.poll_path(&p).unwrap_or_default();
            (ids, guard.has_held_tail())
        })
        .await
        .unwrap_or_default();
        held_tail = still_held;
        broadcast_ids(&engine, &tx, ids).await;
    }
}

pub async fn follow_session(
    engine: SharedEngine,
    file_id: u32,
    session_dir: PathBuf,
    tx: broadcast::Sender<String>,
) {
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(16);
    let _watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() {
            let _ = wake_tx.try_send(());
        }
    }) {
        Ok(mut w) => {
            if let Err(err) = w.watch(&session_dir, notify::RecursiveMode::NonRecursive) {
                eprintln!("logfog: watch {}: {err}", session_dir.display());
            }
            Some(w)
        }
        Err(err) => {
            eprintln!("logfog: notify: {err}");
            None
        }
    };
    let mut fallback = tokio::time::interval(SESSION_FALLBACK_POLL);
    fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    fallback.tick().await;
    let mut held_tail = false;
    loop {
        if held_tail {
            let flush = tokio::time::sleep(HELD_TAIL_FLUSH_DELAY);
            tokio::pin!(flush);
            tokio::select! {
                _ = wake_rx.recv() => {}
                _ = &mut flush => {}
                _ = fallback.tick() => {}
            }
        } else {
            tokio::select! {
                _ = wake_rx.recv() => {}
                _ = fallback.tick() => {}
            }
        }
        while wake_rx.try_recv().is_ok() {}
        let eng = engine.clone();
        let (ids, still_held) = tokio::task::spawn_blocking(move || {
            let mut guard = eng.write();
            let ids = guard.poll_file(file_id).unwrap_or_default();
            (ids, guard.has_held_tail())
        })
        .await
        .unwrap_or_default();
        held_tail = still_held;
        broadcast_ids(&engine, &tx, ids).await;
    }
}

pub async fn follow_stdin(engine: SharedEngine, tx: broadcast::Sender<String>) {
    let (file_id, origin) = {
        let mut eng = engine.write();
        let id = eng.ensure_stdin();
        let origin = eng.index.file(id).origin.clone();
        (id, origin)
    };
    let stdin = tokio::io::stdin();
    pump_lines(
        engine.clone(),
        file_id,
        origin,
        BufReader::new(stdin),
        tx.clone(),
    )
    .await;
    let eng = engine.clone();
    let ids = tokio::task::spawn_blocking(move || eng.write().append_bytes(file_id, &[], false))
        .await
        .unwrap_or_default();
    broadcast_ids(&engine, &tx, ids).await;
}

pub async fn follow_command(
    engine: SharedEngine,
    program: &str,
    args: Vec<String>,
    origin: Origin,
    tx: broadcast::Sender<String>,
) {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("logfog: spawn {program}: {err}");
            return;
        }
    };
    let file_id = {
        let mut eng = engine.write();
        eng.ingest_live_stream(origin.clone())
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let engine_out = engine.clone();
    let tx_out = tx.clone();
    let origin_out = origin.clone();
    let out_task = tokio::spawn(async move {
        if let Some(stdout) = stdout {
            pump_lines(
                engine_out,
                file_id,
                origin_out,
                BufReader::new(stdout),
                tx_out,
            )
            .await;
        }
    });
    let engine_err = engine.clone();
    let tx_err = tx.clone();
    let err_task = tokio::spawn(async move {
        if let Some(stderr) = stderr {
            pump_lines(engine_err, file_id, origin, BufReader::new(stderr), tx_err).await;
        }
    });
    let _ = child.wait().await;
    let _ = out_task.await;
    let _ = err_task.await;
    let eng = engine.clone();
    let ids = tokio::task::spawn_blocking(move || eng.write().append_bytes(file_id, &[], false))
        .await
        .unwrap_or_default();
    broadcast_ids(&engine, &tx, ids).await;
}

async fn pump_lines<R>(
    engine: SharedEngine,
    file_id: u32,
    origin: Origin,
    mut reader: BufReader<R>,
    tx: broadcast::Sender<String>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut batch = Vec::with_capacity(4096);
    loop {
        batch.clear();
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) => break,
            Ok(_) => {
                if !line.ends_with(b"\n") {
                    line.push(b'\n');
                }
                batch.extend_from_slice(&line);
            }
            Err(_) => break,
        }
        // Drain any additional complete lines already sitting in `BufReader`'s internal buffer
        // without blocking, keeping interactive latency zero while amortizing lock acquisitions
        // during bursts.
        let mut lines_in_batch = 1usize;
        while lines_in_batch < BATCH_MAX_LINES && batch.len() < BATCH_MAX_BYTES {
            let buffered = reader.buffer();
            let Some(nl) = memchr::memchr(b'\n', buffered) else {
                break;
            };
            let take = nl + 1;
            batch.extend_from_slice(&buffered[..take]);
            reader.consume(take);
            lines_in_batch += 1;
        }

        let chunk = std::mem::take(&mut batch);
        let eng = engine.clone();
        let orig = origin.clone();
        let ids = tokio::task::spawn_blocking(move || {
            // Parse & Drain-tokenize completely outside the write lock.
            let prepared = Engine::prepare_lines(&chunk, &orig, true);
            eng.write().append_prepared(file_id, &chunk, prepared, true)
        })
        .await
        .unwrap_or_default();
        broadcast_ids(&engine, &tx, ids).await;
    }
}

async fn broadcast_ids(engine: &SharedEngine, tx: &broadcast::Sender<String>, ids: Vec<u32>) {
    if ids.is_empty() || tx.receiver_count() == 0 {
        return;
    }
    let eng = engine.clone();
    let payloads: Vec<String> = tokio::task::spawn_blocking(move || {
        let guard = eng.read();
        ids.into_iter()
            .filter_map(|id| guard.preview(id))
            .filter_map(|ev| serde_json::to_string(&ev).ok())
            .collect()
    })
    .await
    .unwrap_or_default();
    for payload in payloads {
        let _ = tx.send(payload);
    }
}

pub fn docker_origin(container: &str) -> Origin {
    Origin::named(SourceKind::Docker, format!("docker:{container}"), container)
}

pub fn journal_origin(unit: &str) -> Origin {
    Origin::named(SourceKind::Journald, format!("journal:{unit}"), unit)
}

pub fn ssh_origin(spec: &str) -> Result<Origin> {
    let host = sources::ssh_host(spec)?;
    let mut origin = Origin::named(SourceKind::Ssh, spec, "");
    origin.host = host;
    Ok(origin)
}
