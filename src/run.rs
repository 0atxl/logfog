//! `logfog run [--name session] [--append] -- <cmd>` and multi-process
//! `logfog run --name dev -n api -- <cmd1> -n web -- <cmd2>` mirror one or more
//! processes onto the terminal and a shared rolling segmented session spool.
//!
//! Each child runs in its own process group on Unix so Ctrl-C / SIGTERM cleanly
//! terminates all children and grandchildren.

use crate::spool::{write_session_meta, RollingSpoolWriter};
use crate::state;
use crate::web::random_token;
use anyhow::Result;
use std::io::Write;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    pub service: Option<String>,
    pub cmd: Vec<String>,
}

impl ProcessSpec {
    fn label(&self) -> &str {
        self.service
            .as_deref()
            .unwrap_or_else(|| self.cmd.first().map(String::as_str).unwrap_or("cmd"))
    }
}

/// Parse single-process (`<cmd...>`) or multi-process (`-n <svc> -- <cmd1...> -n <svc2> -- <cmd2...>`)
/// run arguments. Subsequent services are split only on `(-n|--service) <svc> --` so child flags
/// like `echo -n hi` or `tail -n 10` pass through untouched.
pub fn parse_run_specs(args: &[String]) -> Result<Vec<ProcessSpec>> {
    if args.is_empty() {
        bail_usage()?;
    }
    if !is_service_flag(&args[0]) {
        return Ok(vec![ProcessSpec {
            service: None,
            cmd: args.to_vec(),
        }]);
    }
    let mut specs: Vec<ProcessSpec> = Vec::new();
    let mut i = 0usize;
    let mut cur_service = parse_service_name(args.get(1).map(String::as_str))?;
    i += 2;
    if args.get(i).map(String::as_str) == Some("--") {
        i += 1;
    }
    let mut cur_cmd: Vec<String> = Vec::new();
    while i < args.len() {
        if is_service_flag(&args[i])
            && i + 2 < args.len()
            && args[i + 2] == "--"
            && !args[i + 1].is_empty()
        {
            if cur_cmd.is_empty() {
                anyhow::bail!("missing command for service `{cur_service}`");
            }
            specs.push(ProcessSpec {
                service: Some(cur_service),
                cmd: std::mem::take(&mut cur_cmd),
            });
            cur_service = parse_service_name(Some(args[i + 1].as_str()))?;
            i += 3;
            continue;
        }
        cur_cmd.push(args[i].clone());
        i += 1;
    }
    if cur_cmd.is_empty() {
        anyhow::bail!("missing command for service `{cur_service}`");
    }
    specs.push(ProcessSpec {
        service: Some(cur_service),
        cmd: cur_cmd,
    });
    Ok(specs)
}

fn is_service_flag(s: &str) -> bool {
    s == "-n" || s == "--service"
}

fn parse_service_name(raw: Option<&str>) -> Result<String> {
    let Some(name) = raw else {
        anyhow::bail!("missing service name after -n");
    };
    if name.is_empty()
        || name == "--"
        || name.starts_with('-')
        || name.chars().any(char::is_whitespace)
    {
        anyhow::bail!("invalid service name `{name}`");
    }
    Ok(name.to_string())
}

pub fn run_command(name: Option<String>, append: bool, cmd: &[String]) -> Result<()> {
    let specs = parse_run_specs(cmd)?;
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

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_processes(specs, spool))
}

async fn run_processes(
    specs: Vec<ProcessSpec>,
    spool: Arc<Mutex<RollingSpoolWriter>>,
) -> Result<()> {
    let multi = specs.len() > 1;
    let term_lock = Arc::new(Mutex::new(()));
    let active_pids: Arc<Mutex<Vec<Option<u32>>>> = Arc::new(Mutex::new(vec![None; specs.len()]));
    let mut pipe_tasks = Vec::new();
    let mut wait_tasks = Vec::new();
    let (exit_tx, mut exit_rx) = tokio::sync::mpsc::unbounded_channel::<(usize, ExitStatus)>();
    let (kill_tx, _) = tokio::sync::broadcast::channel::<()>(2);

    for (idx, spec) in specs.iter().enumerate() {
        let mut command = Command::new(&spec.cmd[0]);
        command
            .args(&spec.cmd[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_process_group(&mut command);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                // Clean up any already-spawned siblings before returning the error.
                terminate_all(&active_pids, true);
                let _ = kill_tx.send(());
                anyhow::bail!("failed to start {}: {err}", spec.cmd[0]);
            }
        };
        if let Ok(mut pids) = active_pids.lock() {
            pids[idx] = child.id();
        }
        let prefix = if multi || spec.service.is_some() {
            Some(format!("[{}] ", spec.label()))
        } else {
            None
        };
        if let Some(stdout) = child.stdout.take() {
            let spool = spool.clone();
            let term_lock = term_lock.clone();
            let service = spec.service.clone();
            let prefix = prefix.clone();
            pipe_tasks.push(tokio::spawn(async move {
                copy_stream(stdout, false, service, prefix, spool, term_lock).await;
            }));
        }
        if let Some(stderr) = child.stderr.take() {
            let spool = spool.clone();
            let term_lock = term_lock.clone();
            let service = spec.service.clone();
            pipe_tasks.push(tokio::spawn(async move {
                copy_stream(stderr, true, service, prefix, spool, term_lock).await;
            }));
        }
        let exit_tx = exit_tx.clone();
        let pids = active_pids.clone();
        let mut kill_rx = kill_tx.subscribe();
        wait_tasks.push(tokio::spawn(async move {
            let status = tokio::select! {
                res = child.wait() => res,
                _ = kill_rx.recv() => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            if let Ok(mut guard) = pids.lock() {
                guard[idx] = None;
            }
            if let Ok(status) = status {
                let _ = exit_tx.send((idx, status));
            }
        }));
    }
    drop(exit_tx);

    let mut statuses: Vec<Option<ExitStatus>> = vec![None; specs.len()];
    let mut remaining = specs.len();
    let mut interrupted = false;

    while remaining > 0 {
        tokio::select! {
            msg = exit_rx.recv() => {
                match msg {
                    Some((idx, status)) => {
                        statuses[idx] = Some(status);
                        remaining -= 1;
                    }
                    None => break,
                }
            }
            _ = wait_termination_signal(), if !interrupted => {
                interrupted = true;
                #[cfg(unix)]
                terminate_all(&active_pids, false);
                #[cfg(not(unix))]
                let _ = kill_tx.send(());
                let deadline = tokio::time::sleep(Duration::from_secs(2));
                tokio::pin!(deadline);
                while remaining > 0 {
                    tokio::select! {
                        msg = exit_rx.recv() => {
                            match msg {
                                Some((idx, status)) => {
                                    statuses[idx] = Some(status);
                                    remaining -= 1;
                                }
                                None => break,
                            }
                        }
                        _ = &mut deadline => {
                            terminate_all(&active_pids, true);
                            let _ = kill_tx.send(());
                            break;
                        }
                    }
                }
                while remaining > 0 {
                    match exit_rx.recv().await {
                        Some((idx, status)) => {
                            statuses[idx] = Some(status);
                            remaining -= 1;
                        }
                        None => break,
                    }
                }
            }
        }
    }

    for task in wait_tasks {
        let _ = task.await;
    }
    for task in pipe_tasks {
        let _ = task.await;
    }

    if multi {
        for (spec, status) in specs.iter().zip(&statuses) {
            eprintln!("{} {}", spec.label(), format_status(*status));
        }
        if interrupted {
            anyhow::bail!("interrupted");
        }
        let failed: Vec<String> = specs
            .iter()
            .zip(&statuses)
            .filter(|(_, s)| !s.is_some_and(|st| st.success()))
            .map(|(spec, s)| format!("{} ({})", spec.label(), format_status(*s)))
            .collect();
        if failed.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("processes failed: {}", failed.join(", "))
        }
    } else {
        if interrupted {
            anyhow::bail!("interrupted");
        }
        match statuses[0] {
            Some(status) if status.success() => Ok(()),
            Some(status) => anyhow::bail!("command exited with {status}"),
            None => anyhow::bail!("command exited unexpectedly"),
        }
    }
}

fn format_status(status: Option<ExitStatus>) -> String {
    match status {
        Some(st) => {
            if let Some(code) = st.code() {
                format!("exited {code}")
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(sig) = st.signal() {
                        return format!("killed by signal {sig}");
                    }
                }
                format!("exited ({st})")
            }
        }
        None => "unknown".to_string(),
    }
}

fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

fn terminate_all(active_pids: &Arc<Mutex<Vec<Option<u32>>>>, force: bool) {
    let pids: Vec<u32> = active_pids
        .lock()
        .map(|g| g.iter().copied().flatten().collect())
        .unwrap_or_default();
    for pid in pids {
        signal_process_group(pid, force);
    }
}

fn signal_process_group(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        if let Ok(pgid) = i32::try_from(pid) {
            // Negative pid targets the entire child process group.
            unsafe {
                let _ = libc::kill(-pgid, sig);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, force);
    }
}

async fn wait_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let ctrl_c = tokio::signal::ctrl_c();
        match sigterm.as_mut() {
            Some(term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            None => {
                let _ = ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn bail_usage() -> Result<()> {
    anyhow::bail!(
        "usage: logfog run [--name session] [--append] -- <command> [args...]\n       logfog run [--name session] [--append] -n <service> -- <cmd1> -n <service2> -- <cmd2>"
    )
}

async fn copy_stream<R: AsyncRead + Unpin>(
    pipe: R,
    is_err: bool,
    service: Option<String>,
    prefix: Option<String>,
    spool: Arc<Mutex<RollingSpoolWriter>>,
    term_lock: Arc<Mutex<()>>,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    let mut record = Vec::new();
    let stream_name = if is_err { "stderr" } else { "stdout" };
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf).await else {
            break;
        };
        if n == 0 {
            break;
        }
        let arrival_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        if let Ok(_guard) = term_lock.lock() {
            if is_err {
                let mut err = std::io::stderr().lock();
                if let Some(p) = &prefix {
                    let _ = err.write_all(p.as_bytes());
                }
                let _ = err.write_all(&buf[..n]);
                let _ = err.flush();
            } else {
                let mut out = std::io::stdout().lock();
                if let Some(p) = &prefix {
                    let _ = out.write_all(p.as_bytes());
                }
                let _ = out.write_all(&buf[..n]);
                let _ = out.flush();
            }
        }
        record.clear();
        // Extensible marker format: `@@@LOGFOG-STREAM <stream> ts=<unix_ns>[ service=<name>]`
        if let Some(svc) = &service {
            let _ = writeln!(
                record,
                "@@@LOGFOG-STREAM {stream_name} ts={arrival_ns} service={svc}"
            );
        } else {
            let _ = writeln!(record, "@@@LOGFOG-STREAM {stream_name} ts={arrival_ns}");
        }
        record.extend_from_slice(&buf[..n]);
        if !buf[..n].ends_with(b"\n") {
            record.push(b'\n');
        }
        if let Ok(mut writer) = spool.lock() {
            let _ = writer.write_record(&record);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_multi_process_specs_without_eating_child_flags() {
        let single = parse_run_specs(&["echo".into(), "-n".into(), "hello".into()]).unwrap();
        assert_eq!(
            single,
            vec![ProcessSpec {
                service: None,
                cmd: vec!["echo".into(), "-n".into(), "hello".into()],
            }]
        );

        let multi = parse_run_specs(&[
            "-n".into(),
            "api".into(),
            "--".into(),
            "echo".into(),
            "-n".into(),
            "hi".into(),
            "-n".into(),
            "web".into(),
            "--".into(),
            "tail".into(),
            "-n".into(),
            "5".into(),
            "app.log".into(),
        ])
        .unwrap();
        assert_eq!(
            multi,
            vec![
                ProcessSpec {
                    service: Some("api".into()),
                    cmd: vec!["echo".into(), "-n".into(), "hi".into()],
                },
                ProcessSpec {
                    service: Some("web".into()),
                    cmd: vec!["tail".into(), "-n".into(), "5".into(), "app.log".into()],
                },
            ]
        );

        // Also works if clap stripped the very first `--`.
        let stripped = parse_run_specs(&[
            "-n".into(),
            "api".into(),
            "npm".into(),
            "run".into(),
            "api".into(),
            "-n".into(),
            "web".into(),
            "--".into(),
            "npm".into(),
            "run".into(),
            "web".into(),
        ])
        .unwrap();
        assert_eq!(stripped.len(), 2);
        assert_eq!(stripped[0].service.as_deref(), Some("api"));
        assert_eq!(stripped[0].cmd, vec!["npm", "run", "api"]);
        assert_eq!(stripped[1].service.as_deref(), Some("web"));
        assert_eq!(stripped[1].cmd, vec!["npm", "run", "web"]);

        assert!(
            parse_run_specs(&["-n".into(), "bad name".into(), "--".into(), "echo".into()]).is_err()
        );
        assert!(parse_run_specs(&["-n".into(), "api".into(), "--".into()]).is_err());
    }
}
