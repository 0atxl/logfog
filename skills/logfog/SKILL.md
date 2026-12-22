---
name: logfog
description: Triage and debug structured or plain-text logs with LogFog (local files, globs, gzip/zstd, stdin pipes, dev-server `logfog run` sessions, agentless SSH, Docker, and journald) using counts-first, token-budgeted, secret-redacted CLI and MCP workflows.
---

# LogFog — Agent Log Triage Skill

LogFog is a **read-only**, deterministic structured log explorer. It indexes logs once in memory and exposes the same JSON contract over CLI (`--json`) and MCP (`logfog mcp`).

## Ground Rules

1. **Orient with counts and patterns before pulling raw lines.** Never dump raw log files with `cat`, `tail`, or unbounded `grep` when `logfog` is available.
2. **Always budget output.** Pass `--budget 2000` (or `token_budget` in MCP) on queries, traces, contexts, and markdown packets so large incidents do not blow your context window.
3. **Prefer `--json` on CLI.** Every data subcommand returns a uniform JSON object with `schema_version: 1`, `truncated`, `remaining`, `estimated_tokens`, and `redactions`.
4. **Keep secret redaction enabled.** LogFog redacts credentials (`<redacted:kind>`) by default across CLI and MCP. Never pass `--no-redact` or `LOGFOG_REDACT=0` unless the user explicitly asks and the target context is safe.
5. **Read-only guarantee.** LogFog never edits, truncates, or moves log files.

## Core Triage Loop

Follow this sequence for incident investigation or test-failure debugging:

### 1. Summary (under 500 tokens)

```bash
logfog summary --json <source>
```

Check `total`, `levels`, `top_error_templates`, `anomalies`, and record `next_cursor` for incremental polling. Add `-q '<expr>'` to scope the summary.

### 2. Patterns (surface novel or spiking failures)

```bash
logfog patterns --sort rare --json --budget 1500 <source>
logfog patterns --sort spike --json --budget 1500 <source>
```

Use `--level error` or `--service <svc>` to narrow templates. Note the `id` of any suspicious template to filter with `template:<id>`.

### 3. Targeted Query (newest-first, budgeted)

```bash
logfog query --json 'level:error' --budget 2000 <source>
```

Each returned row includes `id`, `seq`, `file_id`, `line`, and `offset`. Pass `--oldest` when you need chronological order. If `truncated: true`, narrow the query or inspect a specific event.

### 4. Event Context or Markdown Packet

```bash
logfog context --id <N> --lines 20 --json --budget 2000 <source>
logfog markdown --id <N> --lines 20 --budget 2000 <source>
```

Address by `--id <N>` (from `query`) or by `--file <F> --line <L>` / `--offset <O>`. Both include folded multi-line stack traces and surrounding context lines.

### 5. Cross-Service Trace

```bash
logfog trace <trace_or_request_id> --json --budget 2000 <source>
```

Follows `trace_id`, `request_id`, `req_id`, `span_id`, `correlation_id`, and camelCase equivalents across services in chronological order.

### 6. Compare Two Runs or Files

```bash
logfog diff <before> <after> --json --budget 1500
```

Works with file paths or named `logfog run` sessions to highlight template count regressions.

## Live Dev-Server Sessions & Cursor Polling

When observing a running local service, start it once through `logfog run` (which mirrors output to the terminal and writes a bounded rolling spool):

```bash
logfog run --name dev -- npm run dev
```

Use `--append` on restart only if you want to keep previous segments; otherwise a fresh `logfog run --name dev` starts a clean generation automatically.

### Polling Without Duplicates or Gaps

Attach with `--attach <session>` across any CLI command (`summary`, `patterns`, `query`, `trace`, `context`, `markdown`) or `logfog mcp --attach dev`:

```bash
# Initial poll
logfog query --attach dev --json 'level:error' --budget 2000
# Subsequent polls use previous next_cursor
logfog query --attach dev --json --after <next_cursor> 'level:error' --budget 2000
```

- `next_cursor` advances to the high-watermark even when a filter matches 0 new events.
- If `cursor_reset: true` appears (session restarted or rolling spool evicted past your cursor), LogFog returns the current live window in the same response; continue polling from the returned `next_cursor`.

## Sources

| Source | Flag / Argument |
| --- | --- |
| Local files, dirs, globs, `.gz`/`.zst` | Positional paths (`./logs/**/*.jsonl`) |
| Stdin pipe | `-` (or implicit piped stdin; never used in `mcp` mode) |
| Named `logfog run` session | `--attach <session>` |
| Agentless SSH tail | `--ssh user@host:/var/log/app/*.log` |
| Local Docker container | `--docker <container>` (`--remote-lines 5000`) |
| Local systemd unit | `--journald <unit>` (`--remote-lines 5000`) |

## Query Language Quick Reference

| Syntax | Meaning |
| --- | --- |
| `level:error` / `level:>=warn` | Severity filter |
| `service:api` / `-service:healthcheck` | Include or exclude facet value |
| `(level:error OR status:>=500)` / `NOT (...)` / `-(...)` | Boolean `OR`/`\|\|`, `AND`/`&&`, `NOT`, and grouping (uppercase operators only; lowercase stays literal) |
| `status:>=500` / `status:500..599` | Numeric comparison or inclusive range |
| `"connection refused"` | Case-insensitive substring match |
| `/disk full\|oom/i` | Regular expression (`i` for case-insensitive) |
| `since:15m` / `from:` / `until:` | Time window (relative to newest event or RFC3339) |
| `template:12` | Filter to Drain template ID 12 |

## MCP Tools (When Connected via `logfog mcp`)

All 6 MCP tools are read-only (`readOnlyHint: true`, `openWorldHint: false`) and return both concise text `content` and validated JSON `structuredContent`:

- `logfog_summary` (`q`, `after`, `token_budget`, default 500)
- `logfog_patterns` (`level`, `service`, `q`, `sort`, `limit`, `after`, `token_budget`)
- `logfog_query` (`q`, `limit`, `after`, `token_budget`, `newest_first`)
- `logfog_trace` (`id`, `token_budget`)
- `logfog_context` (`id` or `file_id` + `line`/`offset`, `lines`, `token_budget`)
- `logfog_markdown` (`id`, `lines`, `token_budget`)
