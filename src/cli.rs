//! Command line. With no subcommand, paths open the browser explorer.

use crate::contract::{
    self, BudgetMode, ContextOpts, DiffOpts, MarkdownOpts, PatternsOpts, QueryOpts, SummaryOpts,
    TraceOpts, DEFAULT_SUMMARY_BUDGET,
};
use crate::engine::{self, Engine, LoadRequest};
use crate::mcp;
use crate::setup::{self, ClientTarget, SetupOpts, SetupScope};
use crate::tui;
use crate::web::{self, ServeOpts};
use anyhow::{anyhow, Result};
use clap::{Args, Parser, Subcommand};
use std::io::IsTerminal;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "logfog",
    version,
    about = "Cut through the log fog. One index, two faces."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Severity totals, time span, top error templates, anomaly windows.
    Summary(SummaryArgs),
    /// Drain templates sorted by count or spike.
    Patterns(PatternArgs),
    /// Run a facet / regex / time query.
    Query(QueryArgs),
    /// Chronological events for a trace, request, or correlation id.
    Trace(TraceArgs),
    /// ±N context lines and folded stack around one event.
    Context(ContextArgs),
    /// Open the loopback browser explorer.
    Ui(UiArgs),
    /// Full-screen terminal view.
    Tui(Common),
    /// JSON-RPC MCP server on stdio.
    Mcp(Common),
    /// Markdown for one event, its stack, context, and correlated trace.
    Markdown(MarkdownArgs),
    /// Compare template counts between two files or `run` sessions.
    Diff(DiffArgs),
    /// Run a command, mirror its output, and keep a session spool.
    Run(RunArgs),
    /// Install the LogFog Agent Skill and MCP client configs (defaults to --dry-run).
    Setup(SetupArgs),
}

#[derive(Args, Debug)]
struct Common {
    /// SSH source, user@host:/absolute/path (repeatable). Uses the local ssh binary.
    #[arg(long)]
    ssh: Vec<String>,
    /// Docker container (repeatable). Uses the local docker binary.
    #[arg(long)]
    docker: Vec<String>,
    /// systemd unit (repeatable). Uses the local journalctl binary.
    #[arg(long)]
    journald: Vec<String>,
    /// Keep tailing and stream new lines (ui, and the default when stdin is a pipe).
    #[arg(long)]
    follow: bool,
    /// Loopback port for the browser explorer.
    #[arg(long, default_value_t = 7474)]
    port: u16,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    /// Cap output size to approximately N tokens (shared with MCP token_budget).
    #[arg(long)]
    budget: Option<usize>,
    /// Return only events with monotonic seq > N (incremental polling cursor).
    #[arg(long)]
    after: Option<u64>,
    /// Disable default secret redaction (also controlled by LOGFOG_REDACT=0).
    #[arg(long)]
    no_redact: bool,
    /// Filter expression. Also used by summary and patterns.
    #[arg(long, short = 'q', default_value = "")]
    query: String,
    /// SQLite file for bookmarks and saved views.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Follow a `logfog run` session. Never reads protocol stdin as logs.
    #[arg(long)]
    attach: Option<String>,
    #[arg(long, default_value_t = 5000)]
    remote_lines: usize,
    /// Files, directories, or globs. `-` reads stdin.
    paths: Vec<String>,
}

#[derive(Args, Debug)]
struct SummaryArgs {
    #[command(flatten)]
    common: Common,
    /// Include Space-Saving heavy-hitter top facets (`top_facets` in `--json`).
    #[arg(long)]
    facets: bool,
}

#[derive(Args, Debug)]
struct UiArgs {
    #[command(flatten)]
    common: Common,
    /// Also expose loopback Streamable HTTP MCP at `/mcp` behind the same Host/Origin/token gate.
    #[arg(long)]
    mcp: bool,
}

#[derive(Args, Debug)]
struct PatternArgs {
    #[command(flatten)]
    common: Common,
    /// `count`, `spike`, or `rare`.
    #[arg(long, default_value = "count")]
    sort: String,
    #[arg(long)]
    level: Option<String>,
    #[arg(long)]
    service: Option<String>,
}

#[derive(Args, Debug)]
struct QueryArgs {
    /// Query expression. Example: 'level:error status:>=500'.
    /// Named `expression` so it does not clash with `--query` / `-q` on `Common`.
    #[arg(value_name = "EXPR", id = "expression")]
    expression: String,
    /// Keep oldest-first order when `--json` is set. JSON defaults to newest-first.
    #[arg(long)]
    oldest: bool,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct ContextArgs {
    #[command(flatten)]
    common: Common,
    #[arg(long)]
    id: Option<u32>,
    #[arg(long)]
    file: Option<u32>,
    #[arg(long)]
    line: Option<u32>,
    #[arg(long)]
    offset: Option<u64>,
    #[arg(long, default_value_t = 20)]
    lines: u32,
}

#[derive(Args, Debug)]
struct MarkdownArgs {
    #[command(flatten)]
    common: Common,
    #[arg(long)]
    id: Option<u32>,
    #[arg(long)]
    file: Option<u32>,
    #[arg(long)]
    line: Option<u32>,
    #[arg(long)]
    offset: Option<u64>,
    #[arg(long, default_value_t = 20)]
    lines: u32,
}

#[derive(Args, Debug)]
struct DiffArgs {
    left: String,
    right: String,
    #[arg(long)]
    json: bool,
    /// Cap output size to approximately N tokens.
    #[arg(long)]
    budget: Option<usize>,
    /// Disable default secret redaction (also controlled by LOGFOG_REDACT=0).
    #[arg(long)]
    no_redact: bool,
}

#[derive(Args, Debug)]
struct RunArgs {
    #[arg(long)]
    name: Option<String>,
    /// Keep existing segments when reusing a `--name` session instead of starting fresh.
    #[arg(long)]
    append: bool,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    cmd: Vec<String>,
}

#[derive(Args, Debug)]
struct SetupArgs {
    /// Target client to configure (`claude-code`, `cursor`, `codex`, or `all`).
    #[arg(long, value_enum, default_value_t = ClientTarget::All)]
    client: ClientTarget,
    /// Install into the current project directory (default).
    #[arg(long, conflicts_with = "user")]
    project: bool,
    /// Install into the user's home directory (`~/.agents/skills`, `~/.claude.json`, etc.).
    #[arg(long, conflicts_with = "project")]
    user: bool,
    /// Preview exact diffs without writing any files (default).
    #[arg(long, conflicts_with = "write")]
    dry_run: bool,
    /// Apply the planned edits, backing up any modified files to `<file>.logfog.bak`.
    #[arg(long, conflicts_with = "dry_run")]
    write: bool,
    /// Install only the Agent Skill (`SKILL.md`); skip MCP client config files.
    #[arg(long)]
    skill_only: bool,
    /// Binary path/command written to MCP client configs.
    #[arg(long, default_value = "logfog")]
    command: String,
    /// Named `logfog run` session for MCP `--attach` (defaults to `dev` when no paths are given).
    #[arg(long)]
    attach: Option<String>,
    /// Print JSON report instead of text.
    #[arg(long)]
    json: bool,
    /// Optional log files or globs to pass to `logfog mcp` instead of `--attach dev`.
    paths: Vec<String>,
}

#[derive(Args, Debug)]
struct TraceArgs {
    /// trace_id, request_id, span_id, or correlation_id value.
    id: String,
    #[command(flatten)]
    common: Common,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse_from(normalize_args(std::env::args()));
    match cli.command {
        Command::Summary(args) => cmd_summary(args),
        Command::Patterns(args) => cmd_patterns(args),
        Command::Query(args) => cmd_query(args),
        Command::Trace(args) => cmd_trace(args),
        Command::Context(args) => cmd_context(args),
        Command::Ui(args) => cmd_ui(args),
        Command::Tui(common) => cmd_tui(common),
        Command::Mcp(common) => cmd_mcp(common),
        Command::Markdown(args) => cmd_markdown(args),
        Command::Diff(args) => cmd_diff(args),
        Command::Run(args) => crate::run::run_command(args.name, args.append, &args.cmd),
        Command::Setup(args) => cmd_setup(args),
    }
}

fn cmd_setup(args: SetupArgs) -> Result<()> {
    let scope = if args.user {
        SetupScope::User
    } else {
        SetupScope::Project
    };
    let report = setup::run_setup(&SetupOpts {
        client: args.client,
        scope,
        write: args.write,
        skill_only: args.skill_only,
        command: args.command,
        attach: args.attach,
        paths: args.paths,
        project_dir: None,
        home_dir: None,
    })?;
    if args.json {
        println!("{}", contract::to_pretty_json(&report)?);
    } else {
        println!("{}", setup::render_setup_text(&report));
    }
    Ok(())
}

fn cmd_mcp(common: Common) -> Result<()> {
    let redact = crate::redact::redaction_enabled(common.no_redact);
    let (engine, attached) = load_common_with_attach(&common, false, true)?;
    let engine = crate::shared_engine(engine);
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let poller = attached.map(|file_id| {
            let shared = engine.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_millis(200));
                loop {
                    ticker.tick().await;
                    let shared = shared.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let mut guard = shared.write();
                        let _ = guard.poll_file(file_id);
                    })
                    .await;
                }
            })
        });
        let res = mcp::serve_async_with_redact(engine, redact).await;
        if let Some(handle) = poller {
            handle.abort();
        }
        res
    })
}

fn cmd_context(args: ContextArgs) -> Result<()> {
    let engine = load_common(&args.common, true)?;
    let redact = crate::redact::redaction_enabled(args.common.no_redact);
    let mode = if args.common.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let out = contract::build_context(
        &engine,
        ContextOpts {
            id: args.id,
            file_id: args.file,
            offset: args.offset,
            line: args.line,
            lines: args.lines,
            budget: args.common.budget,
            mode,
            redact,
        },
    )?;
    if args.common.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else {
        println!("{}", out.text);
    }
    Ok(())
}

fn cmd_markdown(args: MarkdownArgs) -> Result<()> {
    let engine = load_common(&args.common, true)?;
    let redact = crate::redact::redaction_enabled(args.common.no_redact);
    let mode = if args.common.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let out = contract::build_markdown(
        &engine,
        MarkdownOpts {
            id: args.id,
            file_id: args.file,
            offset: args.offset,
            line: args.line,
            lines: args.lines,
            budget: args.common.budget,
            mode,
            redact,
        },
    )?;
    if args.common.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else {
        println!("{}", out.text);
    }
    Ok(())
}

fn cmd_diff(args: DiffArgs) -> Result<()> {
    let left = load_named(&args.left, None)?;
    let left_snap = left.drain.to_snapshot();
    let right = load_named(&args.right, Some(&left_snap))?;
    let redact = crate::redact::redaction_enabled(args.no_redact);
    let mode = if args.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let out = contract::build_diff(
        &left,
        &right,
        DiffOpts {
            left_name: &args.left,
            right_name: &args.right,
            budget: args.budget,
            mode,
            redact,
        },
    );
    if args.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else if !out.text.is_empty() {
        println!("{}", out.text);
    }
    Ok(())
}

fn load_named(name: &str, seed: Option<&crate::drain::DrainSnapshot>) -> Result<Engine> {
    let mut engine = Engine::new();
    if let Some(snap) = seed {
        engine.drain.seed_from_snapshot(snap);
    }
    if crate::state::session_exists(name) {
        engine.ingest_session(name, false)?;
        return Ok(engine);
    }
    let paths = [name.to_string()];
    let snap_path = seed
        .is_none()
        .then(|| crate::state::dataset_drain_path(&paths))
        .flatten();
    let prev = snap_path
        .as_deref()
        .and_then(|p| engine.load_drain_snapshot(p));
    engine.ingest_paths(&paths, false)?;
    if let Some(path) = snap_path {
        engine.save_drain_snapshot_if_changed(&path, prev.as_ref());
    }
    Ok(engine)
}

fn cmd_summary(args: SummaryArgs) -> Result<()> {
    let common = &args.common;
    let engine = load_common(common, true)?;
    let redact = crate::redact::redaction_enabled(common.no_redact);
    let mode = if common.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let budget = if common.json {
        common.budget
    } else {
        Some(common.budget.unwrap_or(DEFAULT_SUMMARY_BUDGET))
    };
    let out = contract::build_summary(
        &engine,
        SummaryOpts {
            query: &common.query,
            after: common.after,
            include_facets: args.facets,
            budget,
            mode,
            redact,
        },
    )?;
    if common.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else {
        println!("{}", out.text);
    }
    Ok(())
}

fn cmd_patterns(args: PatternArgs) -> Result<()> {
    let engine = load_common(&args.common, true)?;
    let redact = crate::redact::redaction_enabled(args.common.no_redact);
    let mut q = args.common.query.clone();
    if let Some(level) = &args.level {
        q.push_str(&format!(" level:{level}"));
    }
    if let Some(service) = &args.service {
        q.push_str(&format!(" service:{service}"));
    }
    let mode = if args.common.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let limit = if args.common.json { None } else { Some(40) };
    let out = contract::build_patterns(
        &engine,
        PatternsOpts {
            query: q.trim(),
            sort: &args.sort,
            after: args.common.after,
            limit,
            budget: args.common.budget,
            mode,
            redact,
        },
    )?;
    if args.common.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else {
        println!("{}", out.text);
    }
    Ok(())
}

fn cmd_query(args: QueryArgs) -> Result<()> {
    let engine = load_common(&args.common, true)?;
    let redact = crate::redact::redaction_enabled(args.common.no_redact);
    let q = if args.common.query.is_empty() {
        args.expression.as_str()
    } else {
        args.common.query.as_str()
    };
    let mode = if args.common.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let out = contract::build_query(
        &engine,
        QueryOpts {
            query: q,
            after: args.common.after,
            offset: 0,
            limit: 200,
            dedup: false,
            newest_first: (args.common.json || args.common.after.is_some()) && !args.oldest,
            budget: args.common.budget,
            mode,
            redact,
        },
    )?;
    if args.common.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else {
        println!("{}", out.text);
    }
    Ok(())
}

fn cmd_trace(args: TraceArgs) -> Result<()> {
    let engine = load_common(&args.common, true)?;
    let redact = crate::redact::redaction_enabled(args.common.no_redact);
    let mode = if args.common.json {
        BudgetMode::Json
    } else {
        BudgetMode::Text
    };
    let out = contract::build_trace(
        &engine,
        TraceOpts {
            id: &args.id,
            budget: args.common.budget,
            mode,
            redact,
        },
    )?;
    if args.common.json {
        println!("{}", contract::to_pretty_json(&out.data)?);
    } else {
        println!("{}", out.text);
    }
    Ok(())
}

fn cmd_ui(args: UiArgs) -> Result<()> {
    let enable_mcp = args.mcp;
    let common = args.common;
    let follow_stdin = stdin_wanted(&common) && !std::io::stdin().is_terminal();
    let follow_files = if common.follow {
        engine::followed_paths(&common.paths)?
    } else {
        Vec::new()
    };
    // Batch-load files first. A piped stdin is tailed by the server so the UI
    // can open before the producer exits. Followed remote sources are read by
    // the tailer (`tail -F` / `docker logs -f`), not twice.
    let mut req = request_from(&common);
    req.read_stdin = false;
    req.follow = common.follow;
    if common.follow {
        req.ssh.clear();
        req.docker.clear();
        req.journald.clear();
    }
    let mut engine = if common.paths.is_empty()
        && common.ssh.is_empty()
        && common.docker.is_empty()
        && common.journald.is_empty()
        && common.attach.is_none()
        && !follow_stdin
        && std::io::stdin().is_terminal()
    {
        return Err(anyhow!(
            "pass log files, a glob, --attach, --ssh, --docker, --journald, or pipe stdin. Try `logfog --help`."
        ));
    } else {
        load_batch_with_drain_snapshot(&req, common.attach.as_deref())?
    };
    let mut follow_sessions = Vec::new();
    if let Some(id) = &common.attach {
        let file_id = engine.ingest_session(id, true)?;
        follow_sessions.push((file_id, crate::state::session_dir(id)));
    }
    let opts = ServeOpts {
        port: common.port,
        db_path: common.db.clone().unwrap_or_else(crate::state::session_db),
        follow_files,
        follow_sessions,
        follow_stdin,
        ssh: if common.follow {
            common.ssh.clone()
        } else {
            Vec::new()
        },
        docker: if common.follow {
            common.docker.clone()
        } else {
            Vec::new()
        },
        journald: if common.follow {
            common.journald.clone()
        } else {
            Vec::new()
        },
        remote_lines: common.remote_lines,
        redact_markdown: crate::redact::redaction_enabled(common.no_redact),
        enable_mcp,
    };
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(web::serve(engine, opts))
}

fn cmd_tui(common: Common) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        return Err(anyhow!("logfog tui needs a terminal"));
    }
    let engine = load_common(&common, true)?;
    tui::run(&engine)
}

fn load_common(common: &Common, allow_stdin: bool) -> Result<Engine> {
    let (engine, _) = load_common_with_attach(common, allow_stdin, false)?;
    Ok(engine)
}

fn load_common_with_attach(
    common: &Common,
    allow_stdin: bool,
    follow_attached: bool,
) -> Result<(Engine, Option<u32>)> {
    let mut req = request_from(common);
    // `mcp` owns stdin for JSON-RPC and must never ingest it as logs.
    req.read_stdin = allow_stdin && stdin_wanted(common) && !std::io::stdin().is_terminal();
    let mut engine = load_batch_with_drain_snapshot(&req, common.attach.as_deref())?;
    let attached = if let Some(id) = &common.attach {
        Some(engine.ingest_session(id, follow_attached)?)
    } else {
        None
    };
    Ok((engine, attached))
}

fn load_batch_with_drain_snapshot(req: &LoadRequest, attach: Option<&str>) -> Result<Engine> {
    let mut engine = Engine::new();
    let snap_path = if let Some(id) = attach {
        if crate::state::session_exists(id) {
            Some(crate::state::session_drain_path(id))
        } else {
            None
        }
    } else {
        crate::state::dataset_drain_path(&req.paths)
    };
    let prev = snap_path
        .as_deref()
        .and_then(|p| engine.load_drain_snapshot(p));
    engine::load_batch_into(&mut engine, req)?;
    if attach.is_none() {
        if let Some(path) = snap_path {
            engine.save_drain_snapshot_if_changed(&path, prev.as_ref());
        }
    }
    Ok(engine)
}

fn request_from(common: &Common) -> LoadRequest {
    LoadRequest {
        paths: common
            .paths
            .iter()
            .filter(|p| p.as_str() != "-")
            .cloned()
            .collect(),
        ssh: common.ssh.clone(),
        docker: common.docker.clone(),
        journald: common.journald.clone(),
        read_stdin: false,
        follow: common.follow,
        remote_lines: common.remote_lines,
    }
}

fn stdin_wanted(common: &Common) -> bool {
    common.paths.iter().any(|p| p == "-")
        || (common.paths.is_empty()
            && common.ssh.is_empty()
            && common.docker.is_empty()
            && common.journald.is_empty()
            && common.attach.is_none())
}

fn normalize_args<I>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    if args.len() <= 1 {
        let mut out = args;
        out.push("ui".into());
        return out;
    }
    if args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a == "--version" || a == "-V")
        && !args.iter().any(|a| is_command(a))
    {
        return args;
    }
    if args
        .iter()
        .skip(1)
        .any(|a| is_command(a) && !is_flag_value(&args, a))
    {
        return args;
    }
    let mut out = Vec::with_capacity(args.len() + 1);
    out.push(args[0].clone());
    out.push("ui".into());
    out.extend(args.into_iter().skip(1));
    out
}

fn is_command(arg: &str) -> bool {
    matches!(
        arg,
        "summary"
            | "patterns"
            | "query"
            | "trace"
            | "context"
            | "ui"
            | "tui"
            | "mcp"
            | "markdown"
            | "diff"
            | "run"
            | "setup"
    )
}

fn is_flag_value(args: &[String], arg: &str) -> bool {
    let values = [
        "--ssh",
        "--docker",
        "--journald",
        "--port",
        "--query",
        "-q",
        "--db",
        "--attach",
        "--budget",
        "--after",
        "--sort",
        "--level",
        "--service",
        "--remote-lines",
        "--name",
        "--id",
        "--file",
        "--line",
        "--offset",
        "--lines",
        "--client",
        "--command",
    ];
    args.windows(2)
        .any(|w| values.contains(&w[0].as_str()) && w[1] == arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_ui_for_bare_paths() {
        let args = normalize_args(["logfog".into(), "./app.log".into()]);
        assert_eq!(args, vec!["logfog", "ui", "./app.log"]);
    }

    #[test]
    fn keeps_explicit_commands() {
        let args = normalize_args(["logfog".into(), "summary".into(), "a.log".into()]);
        assert_eq!(args[1], "summary");
    }
}
