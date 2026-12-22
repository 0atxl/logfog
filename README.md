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

Rust 1.91 or newer (`rust-version` in `Cargo.toml`). CI checks that MSRV with `cargo check --locked`.

## Usage

```bash
# Browser explorer on http://127.0.0.1:7474
logfog ui tests/fixtures/demo.log
logfog /var/log/*.log ./logs/**/*.jsonl          # same thing; `ui` is the default

# Pipe a dev server straight in. The UI opens immediately and tails stdin.
pnpm dev 2>&1 | logfog

# Agent-sized answers (redacted by default, uniform schema_version=1 JSON)
logfog summary app.log --json
logfog patterns app.log --sort rare --json --budget 1500
logfog query 'level:error status:>=500' app.log
logfog query --json 'level:error' --budget 2000 app.log  # newest-first; id, seq, file, line, offset
logfog context --id 0 --json app.log
logfog markdown --id 0 --budget 2000 app.log
logfog diff before.log after.log --json
logfog run --name dev -- npm run dev                     # mirror output; spool a rolling session
logfog run --name dev -n api -- npm run api -n web -- npm run web  # multi-process, tagged service:api/web
logfog mcp --attach dev                                  # agent reads that session as it grows
logfog query --attach dev --json --after 42 'level:error' # incremental cursor polling

# Install Agent Skill + MCP configs for Claude Code, Cursor, and Codex (dry-run by default)
logfog setup --client all --dry-run
logfog setup --client all --write

# Terminal view (j/k, /, t, q)
logfog tui app.log

# MCP server on stdio
logfog mcp /var/log/app/app.log

# One process serving both the loopback browser explorer and stateless Streamable HTTP MCP at /mcp
logfog ui --mcp /var/log/app/app.log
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
(level:error OR status:>=500) service:api -service:healthcheck "timeout" /disk full/ since:1h
```

| Form | Meaning |
| --- | --- |
| `field:value` | Facet equality. `level` compares the parsed severity. |
| `field:>=N` `>` `<` `<=` | Numeric compare. `status:500..599` is an inclusive range. |
| `-field:value` | Exclude rows whose facet matches. |
| `OR` / `\|\|` | Logical OR (must be uppercase `OR`). |
| `AND` / `&&` | Logical AND (optional; adjacent terms are implicitly ANDed). |
| `NOT` / `-( ... )` | Negate a term or grouped expression. |
| `( ... )` | Parenthesized grouping. Precedence (lowest to highest): `OR` < `AND` < `NOT` < `( ... )`. Lowercase `or`/`and`/`not` and quoted `"OR"` remain literal substring terms. |
| `"substring"` | Case-insensitive substring over the raw event (ANSI stripped). |
| `/regex/i` | Regex. Add `i` for case-insensitive. |
| `since:1h` `from:` | Lower time bound. For live sources (`stdin`, `run`/`--attach`, `--follow`), durations are relative to **wall-clock time** (`now - duration`). For static files, durations stay relative to the **newest event**, so historical files still match. Absolute RFC3339 timestamps are used as-is. |
| `until:` `to:` | Upper time bound (uses the same live wall-clock vs. static newest-event anchor for relative durations). |
| `template:12` | Events assigned to Drain template id 12. |

## Browser explorer

`http://127.0.0.1:7474`

- Stacked INFO / WARN / ERROR histogram. Drag across it to brush a time window. The chart itself stays on the text query so the brush does not collapse the range.
- Facet sidebar with discovered fields and top counts (backed by Space-Saving heavy-hitter sketches, `k = 256`, exact up to 256 distinct values per key). `+` includes a value, `–` excludes it.
- Virtualized table. The server pages with `offset` and `limit`.
- Row drawer: facets, folded stack, **Show context (±20 lines)**, **Copy Markdown** (secret-redacted by default via `GET /api/markdown`), and **Correlate** on `trace_id` / `request_id` / `correlation_id`.
- Patterns tab: Drain templates, severity mix, sparkline, spike note. Click a row to filter `template:<id>`.
- Live tail via SSE `GET /api/stream` (pause by toggling **Live**). Bookmarks are stored in SQLite.

HTTP:

| Method | Path |
| --- | --- |
| GET | `/api/summary` `/api/query` `/api/patterns` `/api/facets` `/api/histogram` `/api/context` `/api/trace` `/api/markdown` `/api/stream` |
| GET/POST | `/api/bookmarks` `/api/views` |

Context accepts `id`, or `file_id` plus `offset` or `line`, and `n` (default 20). The interactive browser views display raw local logs, while `GET /api/markdown` (Copy Markdown) redacts secrets by default unless `logfog ui --no-redact` or `LOGFOG_REDACT=0` is set.

## CLI

| Command | What it prints |
| --- | --- |
| `summary` | Totals, span, severity, top error templates, anomaly lines, `next_cursor`. Supports `-q`, `--after`, `--facets`, `--budget`. |
| `patterns` | Templates. `--sort count\|spike\|rare`, `--level`, `--service`, `--after`, `--budget`. |
| `query <EXPR>` | Matching lines. Supports `--after`, `--budget`, `--oldest`. `--json` defaults to newest-first. |
| `trace <ID>` | Chronological events for that trace, request, span, or correlation id. Supports `--budget`. |
| `context` | ±N lines and folded stack (`--id` or `--file` + `--line`/`--offset`, `--lines`, `--budget`). |
| `markdown` | Markdown packet (`--id` or `--file` + `--line`/`--offset`, `--lines`, `--budget`) with stack, context, and trace. |
| `diff <A> <B>` | Compare template counts between two files or `run` sessions. Supports `--budget`. |
| `run` | Mirror a child process to the terminal and spool a named rolling session (`--name`, `--append`) for `--attach`. |
| `setup` | Install `skills/logfog/SKILL.md` and MCP client configs (`--client claude-code\|cursor\|codex\|all`, `--project\|--user`, `--dry-run\|--write`, `--skill-only`, `--attach`). |
| `ui` | Loopback explorer. This is the default when the first argument is a path. |
| `tui` | Full-screen list. |
| `mcp` | JSON-RPC MCP server. Logs go to stderr; stdout is the protocol. |

Every data command accepts `--json` and emits a uniform root JSON object carrying `schema_version: 1`, `truncated`, `remaining`, `estimated_tokens`, and `redactions` (`{ total, by_kind }`), sharing the exact same schema as MCP `structuredContent`. `--attach <session>` works across `mcp`, `ui`, `summary`, `patterns`, `query`, `trace`, `context`, `markdown`, and `tui`.

### Token budgets & cursor polling

- **`--budget N`** (CLI) and **`token_budget`** (MCP) share one structural budgeting pipeline across `summary`, `patterns`, `query`, `trace`, `context`, `markdown`, and `diff`. CLI `--json --budget N` caps the actual serialized JSON size without ever emitting invalid JSON; CLI text and MCP cap rendered text and keep MCP `structuredContent` aligned to the identical kept items. CLI is unlimited unless `--budget N` is passed (except `summary` text, which defaults to 500 tokens); MCP defaults to 500 for `logfog_summary` and 2000 for the other 5 tools.
- **Monotonic `seq` & `--after`:** Every event carries a 1-based monotonic `seq`. Pass `--after <seq>` (CLI) or `after` (MCP) to `query`, `patterns`, or `summary` to fetch only events with `seq > after`. `next_cursor` always advances to the high-watermark even when a filter matches zero new events. If a rolling spool evicts events past your cursor or a `logfog run` session restarts fresh, `cursor_reset: true` is set and the current live window is returned so agents recover in a single call.

### Secret redaction

Secret redaction is **on by default** for all CLI outputs (text and `--json`), all MCP tools (`_meta.redactions` plus `redactions` in `structuredContent`), and browser Copy as Markdown (`GET /api/markdown`). Detectors cover PEM private keys, JWTs, Bearer tokens, `Authorization:` headers, AWS access keys and secret access keys, GitHub/Slack/Stripe/API tokens, URL credentials (`scheme://user:pass@host`), and sensitive `key=value`/JSON fields (`password`, `secret`, `api_key`, `token`, etc.), replacing them with `<redacted:kind>`. Redaction runs at the output projection layer (benign IPs, emails, and host:port URLs stay intact, and raw index bytes/queries stay untouched). Opt out with `--no-redact` or `LOGFOG_REDACT=0`.

## Agent Skill & Setup

LogFog ships an [Agent Skills](https://agentskills.io/specification)-compatible skill at [`skills/logfog/SKILL.md`](skills/logfog/SKILL.md) (embedded in the binary) and a safe installer command:

```bash
# Preview exact diffs without writing anything (default: --project, --client all, --dry-run)
logfog setup

# Install into the current project (.agents/skills, .claude/skills, .mcp.json, .cursor/mcp.json, .codex/config.toml)
logfog setup --write

# Install globally for one client, or attach MCP to a custom session / log files
logfog setup --write --user --client claude-code --attach api
logfog setup --write --client cursor ./logs/app.jsonl
logfog setup --write --skill-only
```

`logfog setup` defaults to `--dry-run`, backs up any modified existing file to `<file>.logfog.bak`, preserves unrelated keys and TOML comments, is idempotent on repeated runs, and never touches log files.

## MCP

Tools, all read-only (`readOnlyHint: true`, `openWorldHint: false`), each advertising a Draft 2020-12 `outputSchema` and returning both concise text `content` and validated JSON `structuredContent`:

| Tool | Budget & Parameters |
| --- | --- |
| `logfog_summary` | Default 500 tokens (`q`, `after`, `include_facets`, `token_budget`): totals, span, severity, top 10 error templates, anomaly windows, `next_cursor`. |
| `logfog_patterns` | Default 2000 tokens (`level`, `service`, `q`, `sort`: `count`\|`spike`\|`rare`, `limit`, `after`, `token_budget`). |
| `logfog_query` | Default 2000 tokens (`q`, `limit`, `after`, `token_budget`, `newest_first`). Deduped; each row includes `id`, `seq`, `file_id`, `line`, `offset`. |
| `logfog_trace` | Default 2000 tokens (`id`, `token_budget`): chronological cross-service lifecycle. |
| `logfog_context` | Default 2000 tokens (`id`, or `file_id` + `line`/`offset`, `lines`, `token_budget`): ±N lines and folded stack. |
| `logfog_markdown` | Default 2000 tokens (`id`, `lines`, `token_budget`): Markdown packet with stack, ±N context lines, and correlated trace. |

The server speaks newline-delimited JSON-RPC 2.0 on stdio, supporting both modern MCP `2026-07-28` (`server/discover` and per-request `_meta`) and legacy `initialize` clients (`2025-11-25`, `2025-06-18`, `2024-11-05`). Pass `--mcp` to `logfog ui` (`logfog ui --mcp ...`) to also serve stateless Streamable HTTP MCP at `http://127.0.0.1:<port>/mcp` from the same live index behind the existing Host/Origin/token gate (`x-logfog-token: <token>` or `Authorization: Bearer <token>`). Tool results carry `_meta.estimated_tokens` and `_meta.redactions`, and tool failures return `isError: true` results rather than protocol errors.

### Client configs

Run `logfog setup --write` to generate these automatically, or configure manually:

`.cursor/mcp.json` / `.mcp.json` (Claude Code):

```json
{
  "mcpServers": {
    "logfog": {
      "command": "logfog",
      "args": ["mcp", "--attach", "dev"]
    }
  }
}
```

`.codex/config.toml` (Codex):

```toml
[mcp_servers.logfog]
command = "logfog"
args = ["mcp", "--attach", "dev"]
```

Pass every file, glob, `--attach`, `--ssh`, `--docker`, or `--journald` source as arguments to `logfog mcp`. The tools query that dataset; they do not open arbitrary paths later.

## What gets parsed

Per line, after a Docker Compose prefix (`api_1 | …`) is peeled off:

- **JSON / NDJSON** — pino, bunyan, zap, slog, winston, structlog. Pretty-printed multi-line JSON objects (including behind Docker Compose prefixes) are reassembled via brace-balanced scanning, capped at 256 lines and 128 KiB (falling back cleanly to line-by-line parsing if malformed, unclosed at EOF, or over the cap). `level` may be a name or a pino number (`10..60` → TRACE..FATAL). `time` / `timestamp` / `ts` / `@timestamp` may be RFC3339 or unix s/ms/µs/ns. `msg` / `message` is the message. `err` / `error` / `stack` are kept. Correlation ids (`req_id`, `request_id`, `trace_id`, `span_id`, `correlation_id`, and the camelCase forms) are indexed for `trace`.
- **journald JSON** — `MESSAGE`, `PRIORITY`, `__REALTIME_TIMESTAMP`, `SYSLOG_IDENTIFIER`, `_SYSTEMD_UNIT`, `_HOSTNAME`.
- **logfmt** — the whole line must be `key=value` pairs, quotes included. Numbers stay numbers, which is why `status:>=500` works. The scanner is hand-written: the `logfmt` crate returns strings only, and a second parse would throw away the type.
- **Plain text** — leading timestamps, a level word, and inline `key=value` tokens. ANSI is stripped for indexing and kept in the raw bytes for display.
- **Nginx/Apache access logs** — client, method, path, status. `5xx` is error, `4xx` is warn.
- **Stacks** — Python tracebacks, Java/Node `at` frames, Go panics, Rust backtraces. Continuation lines fold into the parent event instead of becoming their own rows.

Every event is tagged with `source`, `host`, and `service` when those are not already in the line.

## Architecture

The index does not copy payloads. Local files are `mmap`ed (read-only). Stdin, SSH, Docker, journald, and compressed files live in a buffer or rolling spool. Open blocks (< 128 events) store **32-byte** packed records; once a block fills to 128 events it seals into **16-byte** lossless delta-encoded records (falling back to 32 bytes only when a single event exceeds 64 KiB, 255 folded lines, or lossless nanosecond scaling):

```text
open / overflow (32 B): ts delta (i64) | offset delta (u32) | length (u32) | line delta (u32) | template (u32) | span (u16) | level/flags (u16)
sealed compact  (16 B): scaled ts delta (i32) | offset delta (u32) | length (u16) | template (u16) | line delta (u16) | span (u8) | level/flags (u8)
```

Sealed blocks also elide default `source`/`host`/`service` origin facets, hoist block-constant facets and uniform key schemas once per block, pack facet values into 2-byte tagged integers/references, and keep high-cardinality strings in a flat per-block arena. `summary` reports `index_bytes`, `payload_bytes`, and process `resident_bytes` (`/proc/self/statm` on Linux). End-to-end memory budgets are **≤ 1.5× file size peak RSS** for static files (including the resident read-only `mmap`) and **flat bounded RSS** for rolling live streams. Raw bytes are never duplicated into the index.

Drain is an in-process fixed-depth prefix tree (depth 4, counting the length root). Before clustering, UUIDs, IPs, durations, paths, hex, and numbers are masked to `<*>`. Templates track count, severity, first/last seen, and per-minute buckets. A spike is an error bucket of at least 5 that is more than 3× the previous baseline, or a brand-new all-error template at the end of a long span.

## Tests

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo audit
cargo bench --bench core -- --save-baseline head
```

Fixtures live in `tests/fixtures/` (including pinned contract goldens in `tests/fixtures/golden/`). Coverage includes mixed-format ingest (pino levels, logfmt, text, Python/Rust/Node/Go stacks, pretty-printed multi-line JSON, ANSI), byte-offset round trips, facet and boolean `OR`/grouping queries, Drain templates, rolling spool eviction, unified JSON contract goldens, cursor polling and reset handling, `--budget` capping, secret redaction, Agent Skill frontmatter and `logfog setup` idempotency, the HTTP API, MCP JSON-RPC tool calls, external `rmcp` client conformance, and a live-append scaling check. GitHub Actions runs repo hygiene (including `rg` codename and tracked-docs guards), fmt, clippy, `cargo test`, `cargo deny` (configured in `deny.toml`), `cargo audit`, a Criterion benchmark regression gate (`benches/core.rs` + `scripts/check_bench_regression.py`, failing on `> 20%` median regressions), `@modelcontextprotocol/inspector --cli --strict` conformance, and a locked `cargo check` on Rust 1.91.

## Limitations

- Live append parses only the new suffix in 256 KiB windows (40k piped lines in 166 ms in release mode) and pre-parses/Drain-tokenizes live stream batches outside the engine write lock. For large static files, sealed-block compaction (16-byte records, 2-byte facet values, origin elision, schema deduplication, flat correlation slabs, and capped low-cardinality bitmaps) keeps peak RSS well under 1.5× file size with the full read-only `mmap` resident: a 161.6 MiB / 1.38M-line plain/logfmt file uses **214.2 MiB peak RSS (1.33×, 21.1 MiB index)** and a 173.0 MiB / 1.38M-line JSON file with 345k multi-event `trace_id`s uses **254.9 MiB peak RSS (1.47×, 21.1 MiB index)** — down from 431 MB (2.6×).
- Queries over `level`, `template`, correlation IDs, origin facets (`source`/`host`/`service`), low-cardinality facets (`<= 64` distinct values per key), and time ranges are backed by block-aligned sparse bitsets (`(block_seq, u128)`) and per-block time zone maps (`min_ts`/`max_ts` + `timed_band_counts` for O(blocks) histograms). High-cardinality fields, numeric ranges, substring, and regex predicates evaluate only the narrowed candidate blocks. On a 1M-line fixture in release mode, `level:error` plus a time-range brush completes in **< 1 ms** (~88 µs search / ~0.8 ms paged previews / ~0.24 ms 48-bucket histogram, well under the 20 ms brush target). All HTTP handlers run on `tokio::task::spawn_blocking` against a writer-fair `parking_lot::RwLock`, keeping live ingest throughput within ~5% under 10 concurrent HTTP query clients.
- `summary` prints `rss` from `/proc/self/statm`, which measures the whole process (including resident `mmap` pages), not just the record array.
- `logfog run`, a live stdin pipe, and `--follow` remote streams (SSH, Docker, journald) spill to rolling segmented spools (`seg-*.log`, up to 64 MiB per segment) under `$XDG_STATE_HOME/logfog/sessions/` (`LOGFOG_STATE_DIR`). Once total retained bytes exceed `LOGFOG_RETAIN_MB` (default 512), the oldest segment and its in-memory index blocks/facets are evicted while latest lines continue streaming. Lookups on evicted event IDs or offsets return a clear `"evicted"` error. Re-running `logfog run --name <id>` starts a fresh session generation by default (pass `--append` to keep prior segments); `--attach` detects the reset and re-syncs automatically. Ephemeral stream spools clean up on exit. `--follow` of an already-on-disk file reads directly from a read-only file handle (`pread`/seek) rather than copying the file into a `Vec`, so following large files adds no file-proportional RSS.
- Word path segments are not variables. `/api/v1/checkout` and `/api/v1/users` stay different templates. Numbers, UUIDs, and long hex inside a path still become `<*>`.
- The browser requires the launch token. Do not publish the URL.
- `.gz` and `.zst` are decompressed fully into memory. Offsets are into that buffer, not the compressed file.
- SSH, Docker, and journald require the local `ssh`, `docker`, and `journalctl` binaries. Remote globs may not contain shell metacharacters other than `* ? [`. Docker and journald batch reads default to 5000 lines.
- Follow mode is event-driven via `notify` v9 (watching the parent directory with filename filtering, plus a slow 10 s fallback poll only for network filesystems). A rotated file is opened as a new read-only handle while the previous descriptor stays searchable. An unfinished stack is held for about 400ms so the next frame can join it.
- Full-text substring (`"..."`) and `/regex/` predicates scan the raw bytes of candidate blocks remaining after bitmap and time-zone-map pruning (no trigram/inverted text index).
- Pretty-printed multi-line JSON is not reassembled. One JSON object per line.
- The TUI is a keyboard list and a pattern view, not the full facet sidebar.
- The browser binds to loopback, checks `Host`, and does not emit permissive CORS. It has a launch token instead of a user account.
- Drain template snapshots are persisted under `$XDG_STATE_HOME/logfog/` (`sessions/<id>/drain.json` for `run`/`--attach` sessions and `drain/<hash>.json` for file datasets) so template IDs stay stable across separate processes and session restarts. Spike notes need a real time range; a one-second fixture usually has none.
- Relative time bounds (`since:`, `from:`, `until:`, `to:`) anchor to **wall-clock time** whenever any loaded source is live (`stdin`, `run`/`--attach`, `--follow`), and stay relative to the **newest event timestamp** for static files. `logfog run` stamps each spooled line with its wall-clock arrival time (`@@@LOGFOG-STREAM <stream> ts=<unix_ns>`) so detached `--attach` queries remain accurate even on timeless output.

## License

MIT. See [LICENSE](LICENSE).
