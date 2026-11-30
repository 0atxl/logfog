//! `logfog run -- <cmd>` mirrors a process onto the terminal and a session spool.

use crate::state;
use crate::web::random_token;
use anyhow::{anyhow, Result};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub fn run_command(name: Option<String>, cmd: &[String]) -> Result<()> {
    if cmd.is_empty() {
        bail_usage()?;
    }
    let id = match name {
        Some(n) => n,
        None => format!("run-{}", &random_token()?[..8]),
    };
    let dir = state::session_dir(&id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        state::meta_path(&id),
        serde_json::to_vec_pretty(&serde_json::json!({
            "id": id,
            "cmd": cmd,
        }))?,
    )?;
    let spool = Arc::new(Mutex::new(SpoolFile {
        file: std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state::spool_path(&id))?,
        written: 0,
    }));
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
    anyhow::bail!("usage: logfog run [--name session] -- <command> [args...]")
}

fn copy_stream<R: std::io::Read, W: Write>(
    pipe: R,
    is_err: bool,
    spool: Arc<Mutex<SpoolFile>>,
    mut terminal: W,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    let marker = if is_err {
        b"@@@LOGFOG-STREAM stderr\n".as_slice()
    } else {
        b"@@@LOGFOG-STREAM stdout\n".as_slice()
    };
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let _ = terminal.write_all(&buf[..n]);
        let _ = terminal.flush();
        if let Ok(mut file) = spool.lock() {
            file.write_capped(marker);
            file.write_capped(&buf[..n]);
            if !buf.ends_with(b"\n") {
                file.write_capped(b"\n");
            }
        }
    }
}

struct SpoolFile {
    file: std::fs::File,
    written: u64,
}

impl SpoolFile {
    fn write_capped(&mut self, bytes: &[u8]) {
        let cap = state::retain_bytes();
        if self.written >= cap || bytes.is_empty() {
            return;
        }
        let room = usize::try_from(cap - self.written).unwrap_or(usize::MAX);
        let take = bytes.len().min(room);
        if self.file.write_all(&bytes[..take]).is_ok() {
            self.written = self.written.saturating_add(take as u64);
        }
    }
}
