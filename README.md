# LogFog

Cut through the log fog. **One index, two faces:** an agent-first CLI and MCP server, and a browser log explorer that binds only to `127.0.0.1`.

LogFog is a fast, zero-setup, **read-only** viewer for logs you already have. It does not ship agents to remote hosts and it does not mutate the files it reads. Point it at local files, a pipe, an SSH tail, a Docker container, or a journald unit. Both faces share one in-memory index.

```text
files / stdin / ssh / docker / journald
                 │
                 ▼
        auto-detecting parser
        (JSON, logfmt, access, text, stacks)
                 │
                 ▼
     sparse block index  +  Drain templates
                 │
        ┌────────┴────────┐
        ▼                 ▼
  127.0.0.1:7474      logfog mcp / CLI
  browser explorer    summary, patterns, query
```

## Build

```bash
cargo build --release
# binary: target/release/logfog
```

Rust 1.88 or newer (`rust-version` in `Cargo.toml`). 1.85 is not enough for the locked dependency set. CI checks that MSRV with `cargo check --locked`.

## Usage

```bash
# Browser explorer on http://127.0.0.1:7474
logfog ui tests/fixtures/demo.log
logfog /var/log/*.log ./logs/**/*.jsonl          # same thing; `ui` is the default

# Pipe a dev server straight in. The UI opens immediately and tails stdin.
pnpm dev 2>&1 | logfog

# Agent-sized answers
logfog summary app.log --json
logfog patterns app.log --sort rare
logfog query 'level:error status:>=500' app.log
logfog query --json 'level:error' app.log    # newest-first; each row has file, line, offset
logfog markdown --id 0 app.log
logfog diff before.log after.log
logfog run --name dev -- npm run dev         # mirror output; spool a session
logfog mcp --attach dev                      # agent reads that session as it grows

# Terminal view (j/k, /, t, q)
logfog tui app.log

# MCP server on stdio
logfog mcp /var/log/app/app.log
```

### More sources

```bash
# Nothing is installed on the remote host. The local ssh binary runs sh and tail.
logfog --ssh user@host:/var/log/app/*.log

# Local docker CLI. Defaults to the last 5000 lines (`--remote-lines`).
logfog --docker api

# Local journalctl, JSON export, same line cap.
logfog --journald app.service

# Follow new bytes (files, and with --follow also ssh/docker/journald).
logfog ui --follow /var/log/app/app.log

# Transparent gzip and zstd. Offsets refer to the decompressed bytes.
logfog summary app.log.gz
```

The explorer listens on `127.0.0.1` only and prints a URL with a per-launch token (`/?token=…`). A foreign `Host` or `Origin` is rejected, and there is no `Access-Control-Allow-Origin: *`. Bookmarks live in the platform state directory (`$XDG_STATE_HOME/logfog/session.sqlite`, or `LOGFOG_STATE_DIR`). `--db` overrides the path. Lines with no timestamp use their ingest time, so `since:`, the histogram, and spikes work on dev-server output. A parsed timestamp is kept and preferred when the line has one.

## Query language

```text
level:error service:api status:>=500 -service:healthcheck "timeout" /disk full/ since:1h
```

| Form | Meaning |
| --- | --- |
| `field:value` | Facet equality. `level` compares the parsed severity. |
| `field:>=N` `>` `<` `<=` | Numeric compare. `status:500..599` is an inclusive range. |
| `-field:value` | Exclude rows whose facet matches. |
| `"substring"` | Case-insensitive substring over the raw event (ANSI stripped). |
| `/regex/i` | Regex. Add `i` for case-insensitive. |
| `since:1h` `from:` | Lower time bound. A duration is relative to the **newest event**, so historical files still match. An absolute RFC3339 timestamp is used as-is. |
| `until:` `to:` | Upper time bound. |
| `template:12` | Events assigned to Drain template id 12. |

## Browser explorer

`http://127.0.0.1:7474`

> The browser explorer is in maintenance mode (bug and security fixes only) while core agent/CLI/MCP milestones land.

- Stacked INFO / WARN / ERROR histogram. Drag across it to brush a time window. The chart itself stays on the text query so the brush does not collapse the range.
- Facet sidebar with discovered fields and top counts. `+` includes a value, `–` excludes it.
- Virtualized table. The server pages with `offset` and `limit`.
- Row drawer: facets, folded stack, **Show context (±20 lines)**, and **Correlate** on `trace_id` / `request_id` / `correlation_id`.
- Patterns tab: Drain templates, severity mix, sparkline, spike note. Click a row to filter `template:<id>`.
- Live tail via SSE `GET /api/stream` (pause by toggling **Live**). Bookmarks are stored in SQLite.

HTTP:

| Method | Path |
| --- | --- |
| GET | `/api/summary` `/api/query` `/api/patterns` `/api/facets` `/api/histogram` `/api/context` `/api/trace` `/api/stream` |
| GET/POST | `/api/bookmarks` `/api/views` |

Context accepts `id`, or `file_id` plus `offset` or `line`, and `n` (default 20).

## CLI

| Command | What it prints |
| --- | --- |
| `summary` | Totals, span, severity, top error templates, anomaly lines. `--json` for the struct. |
| `patterns` | Templates. `--sort count\|spike\|rare`, `--level`, `--service`. |
| `query <EXPR>` | Matching lines. `--json` includes the page metadata. |
| `trace <ID>` | Chronological events for that trace, request, span, or correlation id. |
| `markdown` | Markdown packet (`--id` or `--file` + `--line`/`--offset`) with stack, context, and trace. |
| `diff <A> <B>` | Compare template counts between two files or `run` sessions. |
| `run` | Mirror a child process to the terminal and spool a named session for `--attach`. |
| `ui` | Loopback explorer. This is the default when the first argument is a path. |
| `tui` | Full-screen list. |
| `mcp` | JSON-RPC MCP server. Logs go to stderr; stdout is the protocol. |

Every command accepts `--json` where it prints data. `summary` and `patterns` also honor `-q`. `--attach <session>` works across `mcp`, `ui`, `summary`, `patterns`, `query`, `trace`, `markdown`, and `tui`.

## MCP

Tools, all read-only (`readOnlyHint: true`, `openWorldHint: false`):

| Tool | Budget |
| --- | --- |
| `logfog_summary` | Under 500 tokens: totals, span, severity, top 10 error templates, anomaly windows. |
| `logfog_patterns` | Templates filtered by `level`, `service`, or `q`. Sort `count`, `spike`, or `rare`. |
| `logfog_query` | Facet, regex, and time queries. Deduped, hard line cap and `token_budget` (default 2000). Each row includes `id`, `file`, `line`, `offset`. |
| `logfog_trace` | Chronological cross-service lifecycle for one id. |
| `logfog_context` | ±N lines and the folded stack for an event `id`, or `file_id` plus `line` or `offset`. |
| `logfog_markdown` | Markdown packet for one event `id`: stack, ±N context lines, and correlated trace. |

The server speaks newline-delimited JSON-RPC 2.0 on stdio, supporting both modern MCP `2026-07-28` (`server/discover` and per-request `_meta`) and legacy `initialize` clients (`2025-11-25`, `2025-06-18`, `2024-11-05`). Tool failures return `isError: true` results rather than protocol errors.

### Cursor

`.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "logfog": {
      "command": "logfog",
      "args": ["mcp", "./logs/app.jsonl"]
    }
  }
}
```

### Claude Code

```json
{
  "mcpServers": {
    "logfog": {
      "command": "logfog",
      "args": ["mcp", "/var/log/app/app.log"]
    }
  }
}
```

Pass every file, glob, `--ssh`, `--docker`, or `--journald` source as arguments to `logfog mcp`. The tools query that dataset; they do not open arbitrary paths later.

## What gets parsed

Per line, after a Docker Compose prefix (`api_1 | …`) is peeled off:

- **JSON / NDJSON** — pino, bunyan, zap, slog, winston, structlog. `level` may be a name or a pino number (`10..60` → TRACE..FATAL). `time` / `timestamp` / `ts` / `@timestamp` may be RFC3339 or unix s/ms/µs/ns. `msg` / `message` is the message. `err` / `error` / `stack` are kept. Correlation ids (`req_id`, `request_id`, `trace_id`, `span_id`, `correlation_id`, and the camelCase forms) are indexed for `trace`.
- **journald JSON** — `MESSAGE`, `PRIORITY`, `__REALTIME_TIMESTAMP`, `SYSLOG_IDENTIFIER`, `_SYSTEMD_UNIT`, `_HOSTNAME`.
- **logfmt** — the whole line must be `key=value` pairs, quotes included. Numbers stay numbers, which is why `status:>=500` works. The scanner is hand-written: the `logfmt` crate returns strings only, and a second parse would throw away the type.
- **Plain text** — leading timestamps, a level word, and inline `key=value` tokens. ANSI is stripped for indexing and kept in the raw bytes for display.
- **Nginx/Apache access logs** — client, method, path, status. `5xx` is error, `4xx` is warn.
- **Stacks** — Python tracebacks, Java/Node `at` frames, Go panics, Rust backtraces. Continuation lines fold into the parent event instead of becoming their own rows.

Every event is tagged with `source`, `host`, and `service` when those are not already in the line.

## Architecture

The index does not copy payloads. Local files are `mmap`ed (read-only). Stdin, SSH, Docker, journald, and compressed files live in a buffer. Each event is a **32-byte** packed record inside a block of up to 128 events:

```text
ts delta (i64) | offset delta (u32) | length (u32) | line delta (u32)
template id (u32) | span (u16) | level (u8)
```

`summary` reports `index_bytes` and `payload_bytes`. Thirty-two bytes is under 2% when the average event is longer than 1600 bytes, and higher for short lines (a 200-byte line is about 16% for the record alone). Facet values and the per-file id list sit beside that. Raw bytes are never duplicated into the index.

Drain is an in-process fixed-depth prefix tree (depth 4, counting the length root). Before clustering, UUIDs, IPs, durations, paths, hex, and numbers are masked to `<*>`. Templates track count, severity, first/last seen, and per-minute buckets. A spike is an error bucket of at least 5 that is more than 3× the previous baseline, or a brand-new all-error template at the end of a long span.

## Tests

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Fixtures live in `tests/fixtures/`. Coverage includes mixed-format ingest (pino levels, logfmt, text, Python/Rust/Node/Go stacks, ANSI), byte-offset round trips, facet queries, Drain templates, the HTTP API, MCP JSON-RPC tool calls, and a live-append scaling check. GitHub Actions runs fmt, clippy, `cargo test`, and a locked `cargo check` on Rust 1.88.

## Limitations

- Live append used to rescan the whole buffer on every line (about 4.2s for 10k lines and 256s for 80k on the review machine, roughly 4× per doubling). It now parses only the new suffix, in 256KiB windows. On this machine a release build appended 40k piped lines in 166ms (10k in 41ms, the next 30k in 125ms). `logfog summary` of an 80k-line, 7.6MB file took 0.26s with peak RSS 27MB (end RSS 28MB: index 2.6MB, payload 7.6MB). A 172MB file (1.38M short lines) took 5.8s with peak RSS 431MB and end RSS 441MB, about 2.6× the file. The earlier report was 763MB RSS for a 164MB file, about 4.7×.
- The index record is 32 bytes and does not copy payloads, but facet values and Drain templates are still retained. `summary` prints `rss` from `/proc/self/statm`, which is the whole process, not just the record array. Short lines make the record array a larger fraction of the file than the 2% target.
- `logfog run`, a live stdin pipe, and `--follow` remote streams (SSH, Docker, journald) spill to rolling segmented spools (`seg-*.log`, up to 64 MiB per segment) under `$XDG_STATE_HOME/logfog/sessions/` (`LOGFOG_STATE_DIR`). Once total retained bytes exceed `LOGFOG_RETAIN_MB` (default 512), the oldest segment and its in-memory index blocks/facets are evicted while latest lines continue streaming. Lookups on evicted event IDs or offsets return a clear `"evicted"` error. Re-running `logfog run --name <id>` starts a fresh session generation by default (pass `--append` to keep prior segments); `--attach` detects the reset and re-syncs automatically. Ephemeral stream spools clean up on exit. `--follow` of an already-on-disk file keeps a `Vec` copy so rotation can be appended.
- Word path segments are not variables. `/api/v1/checkout` and `/api/v1/users` stay different templates. Numbers, UUIDs, and long hex inside a path still become `<*>`.
- The browser requires the launch token. Do not publish the URL.
- `.gz` and `.zst` are decompressed fully into memory. Offsets are into that buffer, not the compressed file.
- SSH, Docker, and journald require the local `ssh`, `docker`, and `journalctl` binaries. Remote globs may not contain shell metacharacters other than `* ? [`. Docker and journald batch reads default to 5000 lines.
- Follow mode polls and also watches the parent directory with `notify`. A rotated file is ingested as a new buffer; the previous bytes stay searchable. An unfinished stack is held for about 400ms so the next frame can join it.
- The query evaluator scans events. It is fine for a few million in-process rows and is not an inverted index.
- Pretty-printed multi-line JSON is not reassembled. One JSON object per line.
- The TUI is a keyboard list and a pattern view, not the full facet sidebar.
- The browser binds to loopback, checks `Host`, and does not emit permissive CORS. It has a launch token instead of a user account.
- Drain state is in-process and forgotten when the process exits. Spike notes need a real time range; a one-second fixture usually has none.
- `since:1h` is relative to the newest timestamp in the loaded data, not the wall clock.

## License

MIT. See [LICENSE](LICENSE).
