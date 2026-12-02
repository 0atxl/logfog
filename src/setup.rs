//! Installer for LogFog's Agent Skill (`skills/logfog/SKILL.md`) and MCP
//! client configs (`logfog setup`).
//!
//! Defaults to `--project`, `--client all`, and `--dry-run` (prints exact diffs
//! and writes nothing). With `--write`, creates parent directories as needed,
//! backs up any modified existing file to `<file>.logfog.bak`, writes atomically,
//! and is strictly idempotent on repeated runs. Never touches log files.

use crate::contract::SCHEMA_VERSION;
use anyhow::{anyhow, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Packaged Agent Skill embedded in the binary so `logfog setup` works standalone.
pub const SKILL_MD: &str = include_str!("../skills/logfog/SKILL.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClientTarget {
    ClaudeCode,
    Cursor,
    Codex,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SetupScope {
    Project,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupMode {
    DryRun,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Skill,
    McpConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Create,
    Update,
    Unchanged,
    Created,
    Updated,
}

#[derive(Debug, Clone)]
pub struct SetupOpts {
    pub client: ClientTarget,
    pub scope: SetupScope,
    pub write: bool,
    pub skill_only: bool,
    pub command: String,
    pub attach: Option<String>,
    pub paths: Vec<String>,
    pub project_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupActionReport {
    pub path: String,
    pub client: String,
    pub kind: ActionKind,
    pub status: ActionStatus,
    pub backup_path: Option<String>,
    pub diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupReport {
    pub schema_version: u32,
    pub mode: SetupMode,
    pub scope: SetupScope,
    pub client: ClientTarget,
    pub mcp_command: String,
    pub mcp_args: Vec<String>,
    pub actions: Vec<SetupActionReport>,
}

struct PlannedWrite {
    path: PathBuf,
    client: &'static str,
    kind: ActionKind,
    existing: Option<String>,
    planned: String,
}

/// Build the MCP server arguments written into client configs.
pub fn build_mcp_args(attach: Option<&str>, paths: &[String]) -> Vec<String> {
    let mut args = vec!["mcp".to_string()];
    if let Some(session) = attach {
        args.push("--attach".to_string());
        args.push(session.to_string());
        args.extend(paths.iter().cloned());
    } else if !paths.is_empty() {
        args.extend(paths.iter().cloned());
    } else {
        args.push("--attach".to_string());
        args.push("dev".to_string());
    }
    args
}

fn resolve_home_dir(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))
}

fn resolve_base_dir(opts: &SetupOpts) -> Result<PathBuf> {
    match opts.scope {
        SetupScope::Project => match &opts.project_dir {
            Some(dir) => Ok(dir.clone()),
            None => std::env::current_dir().context("determine current working directory"),
        },
        SetupScope::User => resolve_home_dir(opts.home_dir.as_deref()),
    }
}

pub fn run_setup(opts: &SetupOpts) -> Result<SetupReport> {
    let base = resolve_base_dir(opts)?;
    let mcp_args = build_mcp_args(opts.attach.as_deref(), &opts.paths);
    let mut plans = Vec::new();

    // 1. Agent Skill files: always install portable `.agents/skills/logfog/SKILL.md`,
    // plus `.claude/skills/logfog/SKILL.md` for Claude Code.
    plans.push(plan_file(
        base.join(".agents/skills/logfog/SKILL.md"),
        "shared",
        ActionKind::Skill,
        |_| Ok(SKILL_MD.to_string()),
    )?);
    if matches!(opts.client, ClientTarget::ClaudeCode | ClientTarget::All) {
        plans.push(plan_file(
            base.join(".claude/skills/logfog/SKILL.md"),
            "claude-code",
            ActionKind::Skill,
            |_| Ok(SKILL_MD.to_string()),
        )?);
    }

    // 2. Client MCP server configs (unless `--skill-only`).
    if !opts.skill_only {
        if matches!(opts.client, ClientTarget::ClaudeCode | ClientTarget::All) {
            let path = match opts.scope {
                SetupScope::Project => base.join(".mcp.json"),
                SetupScope::User => base.join(".claude.json"),
            };
            let cmd = opts.command.clone();
            let args = mcp_args.clone();
            plans.push(plan_file(
                path,
                "claude-code",
                ActionKind::McpConfig,
                |cur| merge_json_mcp(cur, &cmd, &args),
            )?);
        }
        if matches!(opts.client, ClientTarget::Cursor | ClientTarget::All) {
            let path = base.join(".cursor/mcp.json");
            let cmd = opts.command.clone();
            let args = mcp_args.clone();
            plans.push(plan_file(path, "cursor", ActionKind::McpConfig, |cur| {
                merge_json_mcp(cur, &cmd, &args)
            })?);
        }
        if matches!(opts.client, ClientTarget::Codex | ClientTarget::All) {
            let path = base.join(".codex/config.toml");
            let cmd = opts.command.clone();
            let args = mcp_args.clone();
            plans.push(plan_file(path, "codex", ActionKind::McpConfig, |cur| {
                Ok(upsert_codex_toml(cur.unwrap_or(""), &cmd, &args))
            })?);
        }
    }

    let mut actions = Vec::with_capacity(plans.len());
    for plan in plans {
        let unchanged = plan.existing.as_deref() == Some(plan.planned.as_str());
        let diff = if unchanged {
            String::new()
        } else {
            render_diff(
                &plan.path,
                plan.existing.as_deref().unwrap_or(""),
                &plan.planned,
                plan.existing.is_none(),
            )
        };

        let (status, backup_path) = if !opts.write {
            let st = if unchanged {
                ActionStatus::Unchanged
            } else if plan.existing.is_none() {
                ActionStatus::Create
            } else {
                ActionStatus::Update
            };
            (st, None)
        } else if unchanged {
            (ActionStatus::Unchanged, None)
        } else {
            let backup =
                write_atomic_with_backup(&plan.path, plan.existing.as_deref(), &plan.planned)?;
            let st = if plan.existing.is_none() {
                ActionStatus::Created
            } else {
                ActionStatus::Updated
            };
            (st, backup.map(|p| p.display().to_string()))
        };

        actions.push(SetupActionReport {
            path: plan.path.display().to_string(),
            client: plan.client.to_string(),
            kind: plan.kind,
            status,
            backup_path,
            diff,
        });
    }

    Ok(SetupReport {
        schema_version: SCHEMA_VERSION,
        mode: if opts.write {
            SetupMode::Write
        } else {
            SetupMode::DryRun
        },
        scope: opts.scope,
        client: opts.client,
        mcp_command: opts.command.clone(),
        mcp_args,
        actions,
    })
}

pub fn render_setup_text(report: &SetupReport) -> String {
    let mut lines = Vec::new();
    let mode_label = match report.mode {
        SetupMode::DryRun => "dry-run (pass --write to apply)",
        SetupMode::Write => "applied",
    };
    let scope_label = match report.scope {
        SetupScope::Project => "project",
        SetupScope::User => "user",
    };
    lines.push(format!("logfog setup [{mode_label}] scope={scope_label}"));
    for action in &report.actions {
        let status = match action.status {
            ActionStatus::Create => "create",
            ActionStatus::Update => "update",
            ActionStatus::Unchanged => "unchanged",
            ActionStatus::Created => "created",
            ActionStatus::Updated => "updated",
        };
        let mut header = format!("- {status:<9} {} ({})", action.path, action.client);
        if let Some(bak) = &action.backup_path {
            header.push_str(&format!(" [backup: {bak}]"));
        }
        lines.push(header);
        if !action.diff.is_empty() && report.mode == SetupMode::DryRun {
            lines.push(action.diff.clone());
        }
    }
    lines.join("\n")
}

fn plan_file(
    path: PathBuf,
    client: &'static str,
    kind: ActionKind,
    build: impl FnOnce(Option<&str>) -> Result<String>,
) -> Result<PlannedWrite> {
    let existing = if path.exists() {
        Some(fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?)
    } else {
        None
    };
    let planned = build(existing.as_deref())?;
    Ok(PlannedWrite {
        path,
        client,
        kind,
        existing,
        planned,
    })
}

fn write_atomic_with_backup(
    path: &Path,
    existing: Option<&str>,
    planned: &str,
) -> Result<Option<PathBuf>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    let backup_path = if existing.is_some() {
        let bak = backup_path_for(path);
        fs::copy(path, &bak)
            .with_context(|| format!("backup {} to {}", path.display(), bak.display()))?;
        Some(bak)
    } else {
        None
    };
    let tmp = tmp_path_for(path);
    fs::write(&tmp, planned.as_bytes()).with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("replace {}", path.display()))?;
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} to {}", tmp.display(), path.display()))?;
    Ok(backup_path)
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".logfog.bak");
    PathBuf::from(os)
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".logfog.{}.tmp", std::process::id()));
    PathBuf::from(os)
}

/// Merge `mcpServers.logfog` into an existing (or new) JSON MCP config while
/// preserving every unrelated top-level key and sibling MCP server entry.
pub fn merge_json_mcp(existing: Option<&str>, command: &str, args: &[String]) -> Result<String> {
    let mut root = match existing {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed: Value =
                serde_json::from_str(raw).context("existing MCP JSON config is not valid JSON")?;
            match parsed {
                Value::Object(map) => map,
                _ => {
                    return Err(anyhow!(
                        "existing MCP JSON config root must be a JSON object"
                    ))
                }
            }
        }
        _ => Map::new(),
    };

    let servers_val = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers = servers_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("`mcpServers` in existing JSON config is not an object"))?;

    let mut entry = Map::new();
    entry.insert("command".into(), Value::String(command.to_string()));
    entry.insert(
        "args".into(),
        Value::Array(args.iter().cloned().map(Value::String).collect()),
    );
    servers.insert("logfog".into(), Value::Object(entry));

    let mut out = serde_json::to_string_pretty(&Value::Object(root))?;
    out.push('\n');
    Ok(out)
}

/// Surgically upsert `[mcp_servers.logfog]` into a Codex TOML config file while
/// preserving all existing comments, formatting, sibling tables, and sub-tables.
pub fn upsert_codex_toml(existing: &str, command: &str, args: &[String]) -> String {
    let block = format_codex_table(command, args);
    if existing.trim().is_empty() {
        return format!("{block}\n");
    }

    let lines: Vec<&str> = existing.lines().collect();
    if let Some(start) = lines.iter().position(|line| is_logfog_mcp_header(line)) {
        let mut end = lines.len();
        for (idx, line) in lines.iter().enumerate().skip(start + 1) {
            if is_toml_table_header(line) {
                end = idx;
                break;
            }
        }
        let mut out = Vec::new();
        out.extend(lines[..start].iter().copied());
        for bl in block.lines() {
            out.push(bl);
        }
        if end < lines.len() {
            out.push("");
            out.extend(lines[end..].iter().copied());
        }
        let mut joined = out.join("\n");
        joined.push('\n');
        return joined;
    }

    let mut out = existing.trim_end_matches(['\r', '\n']).to_string();
    out.push_str("\n\n");
    out.push_str(&block);
    out.push('\n');
    out
}

fn format_codex_table(command: &str, args: &[String]) -> String {
    let escaped_args: Vec<String> = args.iter().map(|a| toml_escape_string(a)).collect();
    format!(
        "[mcp_servers.logfog]\ncommand = {}\nargs = [{}]",
        toml_escape_string(command),
        escaped_args.join(", ")
    )
}

fn toml_escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn is_toml_table_header(line: &str) -> bool {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('[') {
        return false;
    }
    let without_comment = strip_toml_line_comment(trimmed).trim();
    without_comment.starts_with('[') && without_comment.ends_with(']')
}

fn is_logfog_mcp_header(line: &str) -> bool {
    let trimmed = strip_toml_line_comment(line.trim()).trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    if inner.starts_with('[') || inner.ends_with(']') {
        return false;
    }
    let parts: Vec<&str> = inner
        .split('.')
        .map(|p| p.trim().trim_matches(['"', '\'']))
        .collect();
    parts == ["mcp_servers", "logfog"]
}

fn strip_toml_line_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn render_diff(path: &Path, old: &str, new: &str, is_create: bool) -> String {
    let mut out = Vec::new();
    let display = path.display();
    if is_create {
        out.push("--- /dev/null".to_string());
        out.push(format!("+++ {display}"));
        for line in new.lines() {
            out.push(format!("+{line}"));
        }
        return out.join("\n");
    }

    out.push(format!("--- {display}"));
    out.push(format!("+++ {display}"));
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_end = old_lines.len() - suffix;
    let new_end = new_lines.len() - suffix;
    out.push(format!(
        "@@ -{},{} +{},{} @@",
        prefix + 1,
        old_end - prefix,
        prefix + 1,
        new_end - prefix
    ));
    if prefix > 0 {
        out.push(format!(" {}", old_lines[prefix - 1]));
    }
    for line in &old_lines[prefix..old_end] {
        out.push(format!("-{line}"));
    }
    for line in &new_lines[prefix..new_end] {
        out.push(format!("+{line}"));
    }
    if suffix > 0 {
        out.push(format!(" {}", old_lines[old_end]));
    }
    out.join("\n")
}

/// Parsed YAML frontmatter for an Agent Skill (`SKILL.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFrontmatter {
    pub fields: BTreeMap<String, String>,
    pub body_lines: usize,
}

/// Parse and validate YAML frontmatter of an Agent Skill (`SKILL.md`) per
/// agentskills.io rules (`name`, `description` < 1024 chars, body < 500 lines).
pub fn parse_skill_frontmatter(markdown: &str) -> Result<SkillFrontmatter> {
    let mut lines = markdown.lines();
    if lines.next() != Some("---") {
        return Err(anyhow!("SKILL.md must begin with `---` YAML frontmatter"));
    }
    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line == "---" {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    if !closed {
        return Err(anyhow!(
            "SKILL.md YAML frontmatter is missing closing `---`"
        ));
    }
    let body_lines = lines.count();

    let mut fields = BTreeMap::new();
    let mut i = 0usize;
    while i < fm_lines.len() {
        let line = fm_lines[i];
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            i += 1;
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            return Err(anyhow!("invalid YAML frontmatter line: `{line}`"));
        };
        let key = key.trim();
        let val = rest.trim();
        if key.is_empty() {
            return Err(anyhow!("empty key in YAML frontmatter"));
        }
        let parsed_val = if val == ">" || val == "|" {
            let mut block = Vec::new();
            i += 1;
            while i < fm_lines.len()
                && (fm_lines[i].starts_with(' ')
                    || fm_lines[i].starts_with('\t')
                    || fm_lines[i].trim().is_empty())
            {
                block.push(fm_lines[i].trim());
                i += 1;
            }
            if val == ">" {
                block.join(" ").trim().to_string()
            } else {
                block.join("\n").trim().to_string()
            }
        } else {
            i += 1;
            unquote_yaml_scalar(val)
        };
        fields.insert(key.to_string(), parsed_val);
    }

    Ok(SkillFrontmatter { fields, body_lines })
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_skill_passes_agent_skills_frontmatter_rules() {
        let fm = parse_skill_frontmatter(SKILL_MD).expect("valid SKILL.md frontmatter");
        let name = fm.fields.get("name").expect("missing name");
        assert_eq!(name, "logfog");
        assert!(
            name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "invalid skill name `{name}`"
        );
        let desc = fm.fields.get("description").expect("missing description");
        assert!(!desc.is_empty(), "description must be non-empty");
        assert!(
            desc.chars().count() < 1024,
            "description too long: {} chars",
            desc.chars().count()
        );
        assert!(
            fm.body_lines < 500,
            "SKILL.md body must be < 500 lines, got {}",
            fm.body_lines
        );
    }

    #[test]
    fn codex_toml_upsert_preserves_comments_and_is_idempotent() {
        let initial = "# User Codex config\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"other\"\nargs = [\"serve\"]\n";
        let once = upsert_codex_toml(
            initial,
            "logfog",
            &["mcp".into(), "--attach".into(), "dev".into()],
        );
        assert!(once.contains("# User Codex config"));
        assert!(once.contains("[mcp_servers.other]"));
        assert!(once.contains("[mcp_servers.logfog]"));
        let twice = upsert_codex_toml(
            &once,
            "logfog",
            &["mcp".into(), "--attach".into(), "dev".into()],
        );
        assert_eq!(twice, once, "upsert must be idempotent");
    }
}
