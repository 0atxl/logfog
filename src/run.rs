//! `logfog run [--name session] [--append] -- <cmd>` mirrors a process onto
//! the terminal and a rolling segmented session spool.

use crate::spool::{write_session_meta, RollingSpoolWriter};
use crate::state;
use crate::web::random_token;
use anyhow::{anyhow, Result};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn run_command(name: Option<String>, append: bool, cmd: &[String]) -> Result<()> {
    if cmd.is_empty() {
        bail_usage()?;
    }
    let id = match name {
        Some(n) => n,
        None => format!("run-{}", &random_token()?[..8]),
    };
    let dir = state::session_dir(&id);
    let fresh = !append;
    let writer = RollingSpoolWriter::open(dir.clone(), state::retain_bytes(), fresh, false)?;
    write_session_meta(&dir, &id, cmd, fresh)?;
    let spool = Arc::new(Mutex::new(writer));
    eprintln!("logfog session {id}");
    eprintln!("attach with: logfog mcp --attach {id}");
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| anyhow!("failed to start {}: {err}", cmd[0]))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_spool = spool.clone();
    let out = std::thread::spawn(move || {
        if let Some(pipe) = stdout {
            copy_stream(pipe, false, out_spool, std::io::stdout());
        }
    });
    let err_spool = spool;
    let err = std::thread::spawn(move || {
        if let Some(pipe) = stderr {
            copy_stream(pipe, true, err_spool, std::io::stderr());
        }
    });
    let status = child.wait()?;
    let _ = out.join();
    let _ = err.join();
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("command exited with {status}")
    }
}

fn bail_usage() -> Result<()> {
    anyhow::bail!("usage: logfog run [--name session] [--append] -- <command> [args...]")
}

fn copy_stream<R: std::io::Read, W: Write>(
    pipe: R,
    is_err: bool,
    spool: Arc<Mutex<RollingSpoolWriter>>,
    mut terminal: W,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    let mut record = Vec::new();
    let stream_name = if is_err { "stderr" } else { "stdout" };
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let arrival_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let _ = terminal.write_all(&buf[..n]);
        let _ = terminal.flush();
        record.clear();
        // Extensible marker format: `@@@LOGFOG-STREAM <stream> ts=<unix_ns>`
        // (backward-compatible with legacy `@@@LOGFOG-STREAM <stream>` and ready for future k=v tags).
        let _ = writeln!(record, "@@@LOGFOG-STREAM {stream_name} ts={arrival_ns}");
        record.extend_from_slice(&buf[..n]);
        if !buf[..n].ends_with(b"\n") {
            record.push(b'\n');
        }
        if let Ok(mut writer) = spool.lock() {
            let _ = writer.write_record(&record);
        }
    }
}
