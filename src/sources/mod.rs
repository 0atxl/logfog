//! Local files, globs, stdin, and agentless readers for SSH, Docker, and journald.
//!
//! Remote sources shell out to the local `ssh`, `docker`, or `journalctl` binary.
//! Nothing is installed on the far side: SSH runs `tail` via the remote `sh`.

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

pub fn expand_input(pattern: &str) -> Result<Vec<PathBuf>> {
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    if pattern.is_empty() {
        bail!("empty path");
    }
    if !contains_meta(pattern) {
        let path = Path::new(pattern);
        if path.is_dir() {
            let files = walk_logs(path);
            if files.is_empty() {
                bail!("no log files in {}", path.display());
            }
            return Ok(files);
        }
        if path.is_file() {
            return Ok(vec![path.to_path_buf()]);
        }
        bail!("path not found: {pattern}");
    }
    let re = glob_regex(pattern)?;
    let root = literal_root(pattern);
    let root_path = if root.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(root)
    };
    if !root_path.exists() {
        bail!("glob root not found: {}", root_path.display());
    }
    let mut out = Vec::new();
    for ent in WalkDir::new(&root_path).into_iter().filter_entry(|e| {
        let name = e.file_name().to_string_lossy();
        name != "target" && name != ".git" && name != "node_modules"
    }) {
        let ent = match ent {
            Ok(ent) => ent,
            Err(_) => continue,
        };
        if !ent.file_type().is_file() {
            continue;
        }
        let text = ent
            .path()
            .to_string_lossy()
            .trim_start_matches("./")
            .to_string();
        if re.is_match(&text) {
            out.push(ent.path().to_path_buf());
        }
    }
    out.sort();
    if out.is_empty() {
        bail!("glob matched no files: {pattern}");
    }
    Ok(out)
}

fn walk_logs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for ent in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        if ent.file_type().is_file() && is_log_name(ent.path()) {
            out.push(ent.path().to_path_buf());
        }
    }
    out.sort();
    out
}

fn is_log_name(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let trimmed = name
        .trim_end_matches(".gz")
        .trim_end_matches(".zst")
        .trim_end_matches(".zstd");
    let ext = trimmed.rsplit('.').next().unwrap_or("");
    matches!(ext, "log" | "jsonl" | "json" | "txt" | "out")
        || trimmed.contains("log")
        || name.ends_with(".gz")
        || name.ends_with(".zst")
}

fn contains_meta(pattern: &str) -> bool {
    pattern.chars().any(|c| matches!(c, '*' | '?' | '['))
}

fn literal_root(pattern: &str) -> &str {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !matches!(bytes[i], b'*' | b'?' | b'[') {
        i += 1;
    }
    let prefix = &pattern[..i];
    match prefix.rfind('/') {
        Some(pos) => &prefix[..=pos],
        None => "",
    }
}

fn glob_regex(pattern: &str) -> Result<Regex> {
    let mut out = String::from("^");
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '*' && chars.peek() == Some(&'*') {
            chars.next();
            if chars.peek() == Some(&'/') {
                chars.next();
            }
            out.push_str("(?:.*/)?");
            continue;
        }
        match c {
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
    }
    out.push('$');
    Regex::new(&out).with_context(|| format!("bad glob {pattern}"))
}

pub fn parse_ssh_spec(spec: &str) -> Result<(String, String)> {
    let (target, path) = spec
        .split_once(':')
        .ok_or_else(|| anyhow!("ssh spec must look like user@host:/absolute/path"))?;
    if target.is_empty()
        || target
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\'')
    {
        bail!("ssh target must look like user@host");
    }
    reject_ssh_target(target)?;
    if !path.starts_with('/') {
        bail!("ssh path must be absolute: {path}");
    }
    validate_remote_path(path)?;
    Ok((target.to_string(), path.to_string()))
}

fn reject_ssh_target(target: &str) -> Result<()> {
    let host = target
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(target);
    if target.starts_with('-') || host.starts_with('-') {
        bail!("ssh target must not begin with '-'");
    }
    Ok(())
}

/// Quote for a remote POSIX shell. Globs stay unquoted so the remote shell
/// expands them; the charset check already rejected metacharacters.
pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// One remote command argument, already shell-quoted, and `--` before the host.
pub fn ssh_args(spec: &str, follow: bool) -> Result<Vec<String>> {
    let (target, remote) = parse_ssh_spec(spec)?;
    let path_word = if remote.chars().any(|c| matches!(c, '*' | '?' | '[')) {
        remote
    } else {
        shell_single_quote(&remote)
    };
    let inner = if follow {
        format!("tail -n +1 -F -- {path_word}")
    } else {
        format!(
            "for f in {path_word}; do if [ -f \"$f\" ]; then printf '@@@LOGFOG-FILE %s\\n' \"$f\"; tail -n +1 -- \"$f\"; printf '\\n'; fi; done"
        )
    };
    let remote_cmd = format!("sh -c {}", shell_single_quote(&inner));
    Ok(vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=8".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "--".into(),
        target,
        remote_cmd,
    ])
}

pub fn ssh_host(spec: &str) -> Result<String> {
    let (target, _) = parse_ssh_spec(spec)?;
    Ok(target
        .rsplit_once('@')
        .map(|(_, host)| host.to_string())
        .unwrap_or(target))
}

fn validate_remote_path(path: &str) -> Result<()> {
    if path.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ';' | '&' | '|' | '$' | '`' | '(' | ')' | '<' | '>' | '\'' | '"' | '\\'
            )
    }) {
        bail!("remote path contains unsupported shell characters");
    }
    let is_glob = path.chars().any(|c| matches!(c, '*' | '?' | '['));
    if is_glob
        && path
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '~' | '#' | '{' | '}' | '!'))
    {
        bail!("remote glob contains unsupported whitespace or shell expansion characters");
    }
    Ok(())
}

pub fn read_ssh(spec: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let args = ssh_args(spec, false)?;
    let out = Command::new("ssh")
        .args(&args)
        .output()
        .context("failed to spawn ssh")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("ssh failed: {}", err.trim());
    }
    let chunks = split_marked(&out.stdout, spec);
    if chunks.is_empty() || chunks.iter().all(|(_, b)| b.is_empty()) {
        bail!("ssh source produced no files: {spec}");
    }
    Ok(chunks)
}

pub fn split_marked(buf: &[u8], fallback: &str) -> Vec<(String, Vec<u8>)> {
    let text = String::from_utf8_lossy(buf);
    if !text.contains("@@@LOGFOG-FILE ") {
        if buf.is_empty() {
            return Vec::new();
        }
        return vec![(fallback.to_string(), buf.to_vec())];
    }
    let mut out = Vec::new();
    let mut name = fallback.to_string();
    let mut body = String::new();
    let mut seen = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("@@@LOGFOG-FILE ") {
            if seen {
                out.push((name.clone(), std::mem::take(&mut body).into_bytes()));
            }
            name = rest.trim().to_string();
            seen = true;
        } else if seen {
            body.push_str(line);
            body.push('\n');
        }
    }
    if seen {
        out.push((name, body.into_bytes()));
    }
    out
}

pub fn validate_container(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':'))
    {
        bail!("unsupported container name `{name}`");
    }
    Ok(())
}

pub fn read_docker(container: &str, tail: usize) -> Result<Vec<u8>> {
    validate_container(container)?;
    let tail = tail.to_string();
    let out = Command::new("docker")
        .args(["logs", "--timestamps", "--tail", &tail, "--", container])
        .output()
        .context("failed to spawn docker")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("docker logs failed: {}", err.trim());
    }
    Ok(merge_stdio(out.stdout, out.stderr))
}

pub fn validate_unit(unit: &str) -> Result<()> {
    if unit.is_empty()
        || unit.starts_with('-')
        || !unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@' | ':' | '\\'))
    {
        bail!("unsupported journald unit `{unit}`");
    }
    Ok(())
}

pub fn read_journal(unit: &str, lines: usize) -> Result<Vec<u8>> {
    validate_unit(unit)?;
    let n = lines.to_string();
    let out = Command::new("journalctl")
        .args(["-u", unit, "-o", "json", "--no-pager", "-n", &n])
        .output()
        .context("failed to spawn journalctl")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("journalctl failed: {}", err.trim());
    }
    Ok(out.stdout)
}

fn merge_stdio(mut stdout: Vec<u8>, stderr: Vec<u8>) -> Vec<u8> {
    if stderr.is_empty() {
        return stdout;
    }
    if !stdout.is_empty() && !stdout.ends_with(b"\n") {
        stdout.push(b'\n');
    }
    stdout.extend(stderr);
    stdout
}

pub fn docker_follow_args(container: &str, tail: usize) -> Result<Vec<String>> {
    validate_container(container)?;
    Ok(vec![
        "logs".into(),
        "--timestamps".into(),
        "--tail".into(),
        tail.to_string(),
        "-f".into(),
        "--".into(),
        container.to_string(),
    ])
}

pub fn journal_follow_args(unit: &str, lines: usize) -> Result<Vec<String>> {
    validate_unit(unit)?;
    Ok(vec![
        "-u".into(),
        unit.to_string(),
        "-o".into(),
        "json".into(),
        "-n".into(),
        lines.to_string(),
        "-f".into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_spec() {
        let (t, p) = parse_ssh_spec("alice@host:/var/log/app/*.log").unwrap();
        assert_eq!(t, "alice@host");
        assert_eq!(p, "/var/log/app/*.log");
        assert!(parse_ssh_spec("host:relative").is_err());
        assert!(parse_ssh_spec("-oProxyCommand=id@host:/tmp/x").is_err());
        assert!(parse_ssh_spec("alice@-bad:/tmp/x").is_err());
    }

    #[test]
    fn ssh_command_is_one_quoted_remote_argument() {
        let args = ssh_args("alice@host:/var/log/app/*.log", false).unwrap();
        let dash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dash + 1], "alice@host");
        let cmd = args.last().unwrap();
        assert!(cmd.starts_with("sh -c '"), "{cmd}");
        assert!(cmd.contains("/var/log/app/*.log"));
        let spaced = ssh_args("alice@host:/var/log/my app.log", false).unwrap();
        assert!(
            spaced.last().unwrap().contains("'/var/log/my app.log'"),
            "{}",
            spaced.last().unwrap()
        );
        let follow = ssh_args("alice@host:/var/log/app.log", true).unwrap();
        assert!(follow.last().unwrap().contains("tail -n +1 -F --"));
        assert!(follow.last().unwrap().contains("'/var/log/app.log'"));
    }

    #[test]
    fn splits_ssh_markers() {
        let raw = b"@@@LOGFOG-FILE /var/log/a.log\nhello\n@@@LOGFOG-FILE /var/log/b.log\nworld\n";
        let chunks = split_marked(raw, "fallback");
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, "/var/log/a.log");
        assert_eq!(chunks[0].1, b"hello\n");
        assert_eq!(chunks[1].1, b"world\n");
    }

    #[test]
    fn glob_star_star() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("logs").join("api");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("app.jsonl"), b"{}\n").unwrap();
        std::fs::write(dir.path().join("logs").join("skip.txt"), b"no\n").unwrap();
        let pattern = format!("{}/**/*.jsonl", dir.path().display());
        let hits = expand_input(&pattern).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].ends_with("app.jsonl"));
    }

    #[test]
    fn rejects_leading_dash_in_docker_and_journald() {
        assert!(validate_container("-bad").is_err());
        assert!(validate_container("--help").is_err());
        assert!(validate_container("api-1").is_ok());
        assert!(validate_unit("-u").is_err());
        assert!(validate_unit("--boot").is_err());
        assert!(validate_unit("app.service").is_ok());
        let args = docker_follow_args("api", 100).unwrap();
        let dash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dash + 1], "api");
    }

    #[test]
    fn rejects_whitespace_and_metachars_in_ssh_globs() {
        assert!(parse_ssh_spec("alice@host:/var/log/* /etc/passwd").is_err());
        assert!(parse_ssh_spec("alice@host:/var/log/*#comment").is_err());
        assert!(parse_ssh_spec("alice@host:/var/log/*.{log,txt}").is_err());
        assert!(parse_ssh_spec("alice\t@host:/var/log/app.log").is_err());
        // Literal paths with spaces remain valid because they are single-quoted.
        assert!(parse_ssh_spec("alice@host:/var/log/my app.log").is_ok());
    }

    #[test]
    fn glob_supports_utf8_paths() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("café");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("app.log"), b"INFO ok\n").unwrap();
        let pattern = format!("{}/café/*.log", dir.path().display());
        let hits = expand_input(&pattern).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].ends_with("app.log"));
    }
}
