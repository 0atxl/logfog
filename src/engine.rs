//! The in-memory engine: files + sparse index + Drain miner.

use crate::drain::{self, DrainSnapshot, Miner};
use crate::index::{FileBytes, IndexedFile, LogIndex, Record};
use crate::parser::{self, ParsedEvent, RawGroup};
use crate::query::{self, FieldOp, Pred, Query};
use crate::timeutil::format_ns;
use crate::types::{estimate_tokens, Level, Origin, SourceKind};
use anyhow::{anyhow, Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub struct Engine {
    pub index: LogIndex,
    pub drain: Miner,
    stdin_id: Option<u32>,
    pub hold_since: HashMap<u32, Instant>,
    clock_override_ns: Option<i64>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            index: LogIndex::new(),
            drain: Miner::new(),
            stdin_id: None,
            hold_since: HashMap::new(),
            clock_override_ns: None,
        }
    }

    /// Override the wall-clock anchor used by live-source relative time queries (`since:`/`until:`),
    /// primarily for deterministic tests. Pass `None` to restore real wall-clock time.
    pub fn set_clock_override_ns(&mut self, now_ns: Option<i64>) {
        self.clock_override_ns = now_ns;
    }

    fn current_wall_ns(&self) -> i64 {
        self.clock_override_ns.unwrap_or_else(now_unix_ns)
    }

    /// Reference timestamp (unix nanoseconds) for relative time bounds (`since:`, `from:`,
    /// `until:`, `to:`): wall-clock time when any loaded source is live (`stdin`, `run`/`--attach`,
    /// `--follow`), or the newest event timestamp (`index.max_ts`) for static files.
    pub fn query_anchor_ns(&self) -> i64 {
        if self.index.has_live_source() {
            self.current_wall_ns()
        } else {
            self.index.max_ts
        }
    }

    fn parse_query(&self, q: &str) -> Result<Query> {
        query::parse(q, self.query_anchor_ns())
    }

    pub fn ingest_bytes(&mut self, origin: Origin, data: Vec<u8>) -> Result<u32> {
        self.ingest_bytes_with_mode(origin, data, false)
    }

    pub fn ingest_live_bytes(&mut self, origin: Origin, data: Vec<u8>) -> Result<u32> {
        self.ingest_bytes_with_mode(origin, data, true)
    }

    fn ingest_bytes_with_mode(&mut self, origin: Origin, data: Vec<u8>, live: bool) -> Result<u32> {
        let has_ansi = data.contains(&0x1b);
        let id = self.index.add_file(IndexedFile {
            origin,
            bytes: FileBytes::Buf(data),
            path: None,
            inode: None,
            indexed_upto: 0,
            next_line: 1,
            last_ts_ns: 0,
            live,
            has_ansi,
            min_retained_offset: 0,
            initial_min_retained_offset: 0,
            origin_overrides: 0,
            block_seqs: VecDeque::new(),
        });
        self.consume(id, false);
        Ok(id)
    }

    /// Create an ephemeral rolling-spool file for a live stream (stdin, SSH,
    /// Docker, journald) so long-running tails never grow unbounded in RAM.
    pub fn ingest_live_stream(&mut self, origin: Origin) -> u32 {
        let dir = crate::state::ephemeral_spool_dir(origin.kind.as_str());
        let bytes =
            FileBytes::open_rolling_writer(dir.clone(), crate::state::retain_bytes(), true, true)
                .unwrap_or_else(|_| FileBytes::Buf(Vec::new()));
        self.index.add_file(IndexedFile {
            origin,
            bytes,
            path: Some(dir),
            inode: None,
            indexed_upto: 0,
            next_line: 1,
            last_ts_ns: 0,
            live: true,
            has_ansi: false,
            min_retained_offset: 0,
            initial_min_retained_offset: 0,
            origin_overrides: 0,
            block_seqs: VecDeque::new(),
        })
    }

    /// Seed an empty engine's Drain miner from a persisted snapshot on disk.
    pub fn load_drain_snapshot(&mut self, path: &Path) -> Option<DrainSnapshot> {
        let snap = DrainSnapshot::load(path)?;
        self.drain.seed_from_snapshot(&snap);
        Some(snap)
    }

    /// Persist the current Drain snapshot atomically if it changed since `previous`.
    pub fn save_drain_snapshot_if_changed(&self, path: &Path, previous: Option<&DrainSnapshot>) {
        let current = self.drain.to_snapshot();
        if current.templates.is_empty() || previous == Some(&current) {
            return;
        }
        let _ = current.save(path);
    }

    pub fn ingest_session(&mut self, session_id: &str, _followable: bool) -> Result<u32> {
        if !crate::state::session_exists(session_id) {
            anyhow::bail!("no session {session_id}");
        }
        let dir = crate::state::session_dir(session_id);
        self.ingest_session_dir(&dir, &format!("session:{session_id}"))
    }

    pub fn ingest_session_dir(&mut self, dir: &Path, label: &str) -> Result<u32> {
        let drain_path = dir.join("drain.json");
        let prev_snap = if self.drain.clusters.is_empty() {
            self.load_drain_snapshot(&drain_path)
        } else {
            None
        };
        let bytes = FileBytes::open_rolling_reader(dir.to_path_buf())?;
        let min_retained = bytes.min_retained_offset();
        let id = self.index.add_file(IndexedFile {
            origin: Origin::named(SourceKind::File, label, ""),
            bytes,
            path: Some(dir.to_path_buf()),
            inode: None,
            indexed_upto: min_retained,
            next_line: 1,
            last_ts_ns: 0,
            live: true,
            has_ansi: false,
            min_retained_offset: min_retained,
            initial_min_retained_offset: min_retained,
            origin_overrides: 0,
            block_seqs: VecDeque::new(),
        });
        self.consume(id, false);
        self.save_drain_snapshot_if_changed(&drain_path, prev_snap.as_ref());
        Ok(id)
    }

    pub fn ingest_path(&mut self, path: &Path, followable: bool) -> Result<u32> {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let compressed = is_compressed(path);
        let (bytes, inode) = if compressed {
            (read_compressed(path)?, None)
        } else if followable {
            let meta =
                std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
            let inode = file_inode(&meta);
            let disk =
                FileBytes::open_disk(path).with_context(|| format!("open {}", path.display()))?;
            (disk, inode)
        } else {
            let meta =
                std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
            let inode = file_inode(&meta);
            (map_file(path, meta.len())?, inode)
        };
        let has_ansi = bytes.as_slice().contains(&0x1b);
        let id = self.index.add_file(IndexedFile {
            origin: Origin::file(name),
            bytes,
            path: Some(path.to_path_buf()),
            inode,
            indexed_upto: 0,
            next_line: 1,
            last_ts_ns: 0,
            live: followable,
            has_ansi,
            min_retained_offset: 0,
            initial_min_retained_offset: 0,
            origin_overrides: 0,
            block_seqs: VecDeque::new(),
        });
        self.consume(id, false);
        Ok(id)
    }

    pub fn ingest_paths(&mut self, paths: &[String], followable: bool) -> Result<usize> {
        let mut n = 0;
        for p in paths {
            if p == "-" {
                n += self.ingest_stdin()?;
                continue;
            }
            let expanded = crate::sources::expand_input(p)?;
            for path in expanded {
                self.ingest_path(&path, followable)?;
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn ingest_stdin(&mut self) -> Result<usize> {
        let mut buf = Vec::new();
        std::io::stdin().read_to_end(&mut buf)?;
        self.ingest_live_bytes(Origin::named(SourceKind::Stdin, "stdin", "stdin"), buf)?;
        Ok(1)
    }

    pub fn ensure_stdin(&mut self) -> u32 {
        if let Some(id) = self.stdin_id {
            return id;
        }
        let id = self.ingest_live_stream(Origin::named(SourceKind::Stdin, "stdin", "stdin"));
        self.stdin_id = Some(id);
        id
    }

    pub fn append_bytes(&mut self, file_id: u32, extra: &[u8], streaming: bool) -> Vec<u32> {
        if extra.is_empty() && !streaming {
            return self.consume(file_id, false);
        }
        if !extra.is_empty() {
            if extra.contains(&0x1b) {
                self.index.file_mut(file_id).has_ansi = true;
            }
            if !self.index.file_mut(file_id).bytes.extend_buf(extra) {
                return Vec::new();
            }
            let min_off = self.index.file(file_id).bytes.min_retained_offset();
            if min_off > self.index.file(file_id).min_retained_offset {
                self.index.evict_file_before(file_id, min_off);
                if min_off > self.index.file(file_id).indexed_upto {
                    self.index.note_evicted_gap();
                }
            }
        }
        self.consume(file_id, streaming)
    }

    /// Pre-parse and Drain-tokenize a live chunk **without holding any lock** on `Engine`.
    /// Call `append_prepared` under a brief write lock to commit the parsed batch.
    pub fn prepare_lines(chunk: &[u8], origin: &Origin, streaming: bool) -> PreparedLines {
        if chunk.is_empty() {
            return PreparedLines {
                events: Vec::new(),
                consumed: 0,
                newlines: 0,
                has_ansi: false,
            };
        }
        let has_ansi = memchr::memchr(0x1b, chunk).is_some();
        let (groups, new_upto) = parser::extract_groups(chunk, 0, streaming);
        let consumed = usize::try_from(new_upto).unwrap_or(0).min(chunk.len());
        let tagged = memchr::memmem::find(chunk, b"@@@LOGFOG-STREAM ").is_some();
        let mut scanned = 0usize;
        let mut marker_state = StreamMarkerState::default();
        let mut events = Vec::with_capacity(groups.len());
        let arrival_now = now_unix_ns();
        for group in groups {
            let mut parsed = parser::interpret(&group.first, &group.rest, origin);
            if tagged {
                let rel = usize::try_from(group.offset).unwrap_or(chunk.len());
                note_stream(chunk, &mut scanned, rel, &mut marker_state);
                if let Some(stream) = marker_state.stream.clone() {
                    parsed
                        .facets
                        .push(("stream".into(), crate::types::FacetValue::Str(stream)));
                }
                if let Some(service) = marker_state.service.clone() {
                    if !parsed.facets.iter().any(|(k, _)| k == "service") {
                        parsed
                            .facets
                            .push(("service".into(), crate::types::FacetValue::Str(service)));
                    }
                }
            }
            let fallback_ts = if parsed.ts_ns > 0 {
                0
            } else if let Some(ts) = marker_state.ts_ns.filter(|&t| t > 0) {
                ts
            } else {
                arrival_now
            };
            let event_ts = if parsed.ts_ns > 0 {
                parsed.ts_ns
            } else {
                fallback_ts
            };
            let tokens = drain::tokenize(&parsed.message);
            events.push(PreparedEvent {
                group,
                parsed,
                tokens,
                fallback_ts,
                event_ts,
            });
        }
        let newlines = memchr::memchr_iter(b'\n', &chunk[..consumed]).count() as u32;
        PreparedLines {
            events,
            consumed,
            newlines,
            has_ansi,
        }
    }

    /// Commit a pre-parsed chunk under a brief write lock. Falls back to `append_bytes`
    /// if the file had an unindexed held tail (e.g. an open stack frame from an earlier batch).
    pub fn append_prepared(
        &mut self,
        file_id: u32,
        raw_chunk: &[u8],
        prepared: PreparedLines,
        streaming: bool,
    ) -> Vec<u32> {
        if raw_chunk.is_empty() {
            return if streaming {
                Vec::new()
            } else {
                self.consume(file_id, false)
            };
        }
        let file = self.index.file(file_id);
        let base_offset = file.bytes.byte_len();
        let clean_tail = file.indexed_upto == base_offset;
        if !clean_tail {
            return self.append_bytes(file_id, raw_chunk, streaming);
        }
        if prepared.has_ansi {
            self.index.file_mut(file_id).has_ansi = true;
        }
        if !self.index.file_mut(file_id).bytes.extend_buf(raw_chunk) {
            return Vec::new();
        }
        let min_off = self.index.file(file_id).bytes.min_retained_offset();
        if min_off > self.index.file(file_id).min_retained_offset {
            self.index.evict_file_before(file_id, min_off);
            if min_off > self.index.file(file_id).indexed_upto {
                self.index.note_evicted_gap();
            }
        }
        let before = self.index.event_count();
        let next_line_start = self.index.file(file_id).next_line.max(1);
        let base_line = next_line_start.saturating_sub(1);
        for mut ev in prepared.events {
            ev.group.offset = ev.group.offset.saturating_add(base_offset);
            ev.group.line = ev.group.line.saturating_add(base_line);
            let tid = self
                .drain
                .observe_tokens(&ev.tokens, ev.parsed.level, ev.event_ts);
            let eid = self
                .index
                .append(file_id, &ev.group, &ev.parsed, tid, ev.fallback_ts);
            self.drain.note_event(tid, eid);
        }
        let new_pos = base_offset.saturating_add(prepared.consumed as u64);
        let new_line = next_line_start.saturating_add(prepared.newlines);
        self.index.set_indexed(file_id, new_pos, new_line);
        let total = self.index.file(file_id).bytes.byte_len();
        if streaming && new_pos < total {
            self.hold_since.entry(file_id).or_insert_with(Instant::now);
        } else {
            self.hold_since.remove(&file_id);
        }
        (before..self.index.event_count()).collect()
    }

    /// Re-read a followed file or attached rolling spool session.
    pub fn poll_file(&mut self, file_id: u32) -> Result<Vec<u32>> {
        let refresh = match &mut self.index.file_mut(file_id).bytes {
            FileBytes::RollingReader(reader) => Some(reader.refresh()?),
            _ => None,
        };
        if let Some(status) = refresh {
            if status.generation_changed {
                self.index.evict_all_for_file(file_id);
                let f = self.index.file_mut(file_id);
                f.indexed_upto = status.min_retained_offset;
                f.next_line = 1;
                f.last_ts_ns = 0;
                f.min_retained_offset = status.min_retained_offset;
                let mut ids = self.consume(file_id, true);
                ids.extend(self.flush_if_stale(file_id)?);
                return Ok(ids);
            }
            if status.min_retained_offset > self.index.file(file_id).min_retained_offset {
                self.index
                    .evict_file_before(file_id, status.min_retained_offset);
            }
            let skipped_unindexed = {
                let f = self.index.file_mut(file_id);
                if f.indexed_upto < status.min_retained_offset {
                    f.indexed_upto = status.min_retained_offset;
                    true
                } else {
                    false
                }
            };
            if skipped_unindexed {
                self.index.note_evicted_gap();
            }
            if status.logical_len <= self.index.file(file_id).indexed_upto {
                return self.flush_if_stale(file_id);
            }
            let mut ids = self.consume(file_id, true);
            ids.extend(self.flush_if_stale(file_id)?);
            return Ok(ids);
        }
        let Some(path) = self.index.file(file_id).path.clone() else {
            return Ok(Vec::new());
        };
        self.poll_path(&path)
    }

    pub fn poll_path(&mut self, path: &Path) -> Result<Vec<u32>> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return Ok(Vec::new()),
        };
        let inode = file_inode(&meta);
        let disk_len = meta.len();
        let found = self
            .index
            .files()
            .iter()
            .enumerate()
            .rev()
            .find(|(_, f)| f.path.as_deref() == Some(path))
            .map(|(idx, f)| (idx as u32, f.bytes.len() as u64, f.inode, f.origin.clone()));
        let Some((file_id, cur_len, cur_inode, origin)) = found else {
            return Ok(Vec::new());
        };
        let rotated = cur_inode.zip(inode).is_some_and(|(a, b)| a != b) || disk_len < cur_len;
        if rotated {
            let mut origin = origin;
            origin.name = format!("{}#rotated", origin.name.trim_end_matches("#rotated"));
            let disk = FileBytes::open_disk(path)?;
            let id = self.index.add_file(IndexedFile {
                origin,
                bytes: disk,
                path: Some(path.to_path_buf()),
                inode,
                indexed_upto: 0,
                next_line: 1,
                last_ts_ns: 0,
                live: true,
                has_ansi: false,
                min_retained_offset: 0,
                initial_min_retained_offset: 0,
                origin_overrides: 0,
                block_seqs: VecDeque::new(),
            });
            let mut ids = self.consume(id, true);
            ids.extend(self.flush_if_stale(id)?);
            return Ok(ids);
        }
        if disk_len == cur_len {
            return self.flush_if_stale(file_id);
        }
        if self.index.file_mut(file_id).bytes.set_disk_len(disk_len) {
            let mut ids = self.consume(file_id, true);
            ids.extend(self.flush_if_stale(file_id)?);
            return Ok(ids);
        }
        let mut fh = File::open(path)?;
        fh.seek(SeekFrom::Start(cur_len))?;
        let mut extra = Vec::new();
        fh.read_to_end(&mut extra)?;
        let mut ids = self.append_bytes(file_id, &extra, true);
        ids.extend(self.flush_if_stale(file_id)?);
        Ok(ids)
    }

    /// True if any followed file currently holds an unfinished trailing stack frame or partial line.
    pub fn has_held_tail(&self) -> bool {
        !self.hold_since.is_empty()
    }

    fn flush_if_stale(&mut self, file_id: u32) -> Result<Vec<u32>> {
        let file = self.index.file(file_id);
        let pending = file.bytes.byte_len() > file.indexed_upto;
        if !pending {
            self.hold_since.remove(&file_id);
            return Ok(Vec::new());
        }
        let since = self.hold_since.entry(file_id).or_insert_with(Instant::now);
        if since.elapsed().as_millis() > 400 {
            self.hold_since.remove(&file_id);
            return Ok(self.consume(file_id, false));
        }
        Ok(Vec::new())
    }

    pub fn flush_all(&mut self) -> Vec<u32> {
        let ids: Vec<u32> = (0..self.index.files().len() as u32).collect();
        let mut out = Vec::new();
        for id in ids {
            out.extend(self.consume(id, false));
        }
        out
    }

    fn consume(&mut self, file_id: u32, streaming: bool) -> Vec<u32> {
        let before = self.index.event_count();
        let min_retained = self.index.file(file_id).bytes.min_retained_offset();
        let start = self.index.file(file_id).indexed_upto.max(min_retained);
        let total = self.index.file(file_id).bytes.byte_len();
        if start > total {
            return Vec::new();
        }
        let origin = self.index.file(file_id).origin.clone();
        // Existing on-disk bytes in `--follow` files are historical until newly appended
        // (`streaming == true`), whereas live streams, piped stdin, and session spools stamp
        // timeless lines with wall-clock arrival time (when no explicit or marker timestamp exists).
        let live_arrival = {
            let f = self.index.file(file_id);
            streaming
                || (f.live && (f.path.is_none() || matches!(f.bytes, FileBytes::RollingReader(_))))
        };
        let mut last_ts = self.index.file(file_id).last_ts_ns;
        let mut pos = start;
        let mut marker_state = StreamMarkerState::default();
        let mut next_line = self.index.file(file_id).next_line.max(1);
        while pos < total {
            let (end, at_end) = self.chunk_end(file_id, pos, total);
            let chunk = self.index.file(file_id).bytes.read_range(pos, end);
            if !self.index.file(file_id).has_ansi && memchr::memchr(0x1b, &chunk).is_some() {
                self.index.file_mut(file_id).has_ansi = true;
            }
            let hold_tail = !at_end || streaming;
            let (groups, new_upto) = parser::extract_groups(&chunk, pos, hold_tail);
            let tagged = memchr::memmem::find(chunk.as_slice(), b"@@@LOGFOG-STREAM ").is_some();
            let mut scanned = 0usize;
            let base_line = next_line.saturating_sub(1);
            for mut group in groups {
                group.line += base_line;
                let mut parsed = parser::interpret(&group.first, &group.rest, &origin);
                if tagged {
                    let rel =
                        usize::try_from(group.offset.saturating_sub(pos)).unwrap_or(chunk.len());
                    note_stream(&chunk, &mut scanned, rel, &mut marker_state);
                }
                if let Some(stream) = marker_state.stream.clone() {
                    parsed
                        .facets
                        .push(("stream".into(), crate::types::FacetValue::Str(stream)));
                }
                if let Some(service) = marker_state.service.clone() {
                    if !parsed.facets.iter().any(|(k, _)| k == "service") {
                        parsed
                            .facets
                            .push(("service".into(), crate::types::FacetValue::Str(service)));
                    }
                }
                let fallback_ts = if parsed.ts_ns > 0 {
                    0
                } else if let Some(ts) = marker_state.ts_ns.filter(|&t| t > 0) {
                    ts
                } else if live_arrival {
                    self.current_wall_ns()
                } else {
                    last_ts
                };
                let event_ts = if parsed.ts_ns > 0 {
                    parsed.ts_ns
                } else {
                    fallback_ts
                };
                if event_ts > 0 {
                    last_ts = event_ts;
                }
                let tid = self.drain.observe(&parsed.message, parsed.level, event_ts);
                let eid = self
                    .index
                    .append(file_id, &group, &parsed, tid, fallback_ts);
                self.drain.note_event(tid, eid);
            }
            if new_upto <= pos {
                break;
            }
            let committed = usize::try_from(new_upto - pos)
                .unwrap_or(0)
                .min(chunk.len());
            if tagged && scanned < committed {
                note_stream(&chunk, &mut scanned, committed, &mut marker_state);
            }
            let newlines = memchr::memchr_iter(b'\n', &chunk[..committed]).count() as u32;
            next_line = next_line.saturating_add(newlines);
            pos = new_upto;
            if hold_tail && at_end {
                break;
            }
        }
        self.index.set_indexed(file_id, pos, next_line);
        if streaming && pos < total {
            self.hold_since.entry(file_id).or_insert_with(Instant::now);
        } else {
            self.hold_since.remove(&file_id);
        }
        (before..self.index.event_count()).collect()
    }

    /// End offset of the next ingest window. Windows stop on a newline so a
    /// line is not split, and stay far below the size of the source.
    fn chunk_end(&self, file_id: u32, pos: u64, total: u64) -> (u64, bool) {
        const CHUNK: u64 = 256 * 1024;
        if pos.saturating_add(CHUNK) >= total {
            return (total, true);
        }
        let mut end = pos + CHUNK;
        let probe = self
            .index
            .file(file_id)
            .bytes
            .slice_range(end, end.saturating_add(8 * 1024).min(total));
        if let Some(i) = probe.iter().position(|b| *b == b'\n') {
            end += i as u64 + 1;
        } else {
            end = end.saturating_add(probe.len() as u64).min(total);
        }
        (end, end >= total)
    }

    pub fn len(&self) -> u32 {
        self.index.live_count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn record(&self, id: u32) -> Option<Record> {
        self.index.record(id)
    }

    /// Resolve an incremental cursor (`after`) against the engine's monotonic
    /// sequence high-watermark, session generation resets, and rolling eviction.
    pub fn resolve_cursor(&self, after: Option<u64>) -> CursorWindow {
        let next_cursor = self.index.high_watermark_seq();
        let Some(after_seq) = after else {
            return CursorWindow {
                min_seq_exclusive: 0,
                next_cursor,
                cursor_reset: false,
            };
        };
        if after_seq == 0 {
            return CursorWindow {
                min_seq_exclusive: 0,
                next_cursor,
                cursor_reset: false,
            };
        }
        let reset = after_seq > next_cursor
            || self.index.last_reset_seq() >= after_seq
            || self.index.evicted_max_seq() > after_seq
            || self.index.has_pre_evicted_source();
        if reset {
            CursorWindow {
                min_seq_exclusive: 0,
                next_cursor,
                cursor_reset: true,
            }
        } else {
            CursorWindow {
                min_seq_exclusive: after_seq,
                next_cursor,
                cursor_reset: false,
            }
        }
    }

    pub fn query(&self, q: &str) -> Result<Vec<u32>> {
        let parsed = self.parse_query(q)?;
        Ok(self.search(&parsed, None, None))
    }

    pub fn search(&self, q: &Query, from_ns: Option<i64>, to_ns: Option<i64>) -> Vec<u32> {
        self.search_since(q, from_ns, to_ns, 0)
    }

    pub fn search_since(
        &self,
        q: &Query,
        from_ns: Option<i64>,
        to_ns: Option<i64>,
        min_seq_exclusive: u64,
    ) -> Vec<u32> {
        query::plan::search_since(&self.index, q, from_ns, to_ns, min_seq_exclusive)
    }

    pub fn search_unsorted_since(
        &self,
        q: &Query,
        from_ns: Option<i64>,
        to_ns: Option<i64>,
        min_seq_exclusive: u64,
    ) -> Vec<u32> {
        query::plan::search_unsorted_since(&self.index, q, from_ns, to_ns, min_seq_exclusive)
    }

    fn cmp_time(&self, a: u32, b: u32) -> Ordering {
        self.index.order_key_of(a).cmp(&self.index.order_key_of(b))
    }

    pub fn preview(&self, id: u32) -> Option<EventPreview> {
        let rec = self.index.record(id)?;
        let file = self.index.file(rec.file_id);
        let facets = self.index.facets_of(id);
        let message = self.display_message(id, &rec);
        let template = self
            .drain
            .clusters
            .get(rec.template_id as usize)
            .map(|c| c.template.clone())
            .unwrap_or_default();
        let mut map = BTreeMap::new();
        for (k, v) in &facets {
            if k == "stack" {
                continue;
            }
            map.insert(k.clone(), v.display());
        }
        Some(EventPreview {
            id,
            seq: u64::from(id) + 1,
            file_id: rec.file_id,
            offset: rec.offset,
            len: rec.len,
            line: rec.line,
            span_lines: rec.span_lines,
            ts_ns: rec.ts_ns,
            ts: format_ns(rec.ts_ns),
            time_is_parsed: rec.time_is_parsed,
            level: rec.level.as_str().to_string(),
            source: map
                .get("source")
                .cloned()
                .unwrap_or_else(|| file.origin.name.clone()),
            host: map
                .get("host")
                .cloned()
                .unwrap_or_else(|| file.origin.host.clone()),
            service: map.get("service").cloned().unwrap_or_default(),
            message,
            template_id: rec.template_id,
            template,
            facets: map,
            format: file.origin.kind.as_str().to_string(),
        })
    }

    fn display_message(&self, id: u32, rec: &Record) -> String {
        let Some(raw) = self.index.raw_slice(id) else {
            return String::new();
        };
        let text = String::from_utf8_lossy(&raw);
        let stripped = if raw.contains(&0x1b) {
            parser::strip_ansi(&text)
        } else {
            text.into_owned()
        };
        let mut lines = stripped.split('\n');
        let first = lines
            .next()
            .unwrap_or("")
            .trim_end_matches('\r')
            .to_string();
        let rest = lines.collect::<Vec<_>>().join("\n");
        let origin = &self.index.file(rec.file_id).origin;
        parser::interpret(&first, &rest, origin).message
    }

    pub fn summary(&self, q: &str) -> Result<Summary> {
        Ok(self.summary_since(q, None)?.0)
    }

    pub fn summary_since(&self, q: &str, after: Option<u64>) -> Result<(Summary, CursorWindow)> {
        let cursor = self.resolve_cursor(after);
        let query = if q.trim().is_empty() {
            None
        } else {
            Some(self.parse_query(q)?)
        };
        let ids = if let Some(q) = query.as_ref() {
            self.search_unsorted_since(q, None, None, cursor.min_seq_exclusive)
        } else {
            self.index.live_ids_after(cursor.min_seq_exclusive)
        };
        let restricted = query.is_some() || cursor.min_seq_exclusive > 0;
        Ok((self.summarize(&ids, restricted), cursor))
    }

    pub fn summary_filtered(&self, q: Option<&Query>) -> Summary {
        let ids = if let Some(q) = q {
            self.search(q, None, None)
        } else {
            self.index.live_ids()
        };
        self.summarize(&ids, q.is_some())
    }

    fn summarize(&self, ids: &[u32], restricted: bool) -> Summary {
        let mut levels = [0u64; 7];
        let mut tmin = 0i64;
        let mut tmax = 0i64;
        let mut by_tpl: HashMap<u32, Acc> = HashMap::new();
        for &id in ids {
            let Some(rec) = self.index.record(id) else {
                continue;
            };
            levels[rec.level as usize] += 1;
            if rec.ts_ns > 0 {
                if tmin == 0 || rec.ts_ns < tmin {
                    tmin = rec.ts_ns;
                }
                if rec.ts_ns > tmax {
                    tmax = rec.ts_ns;
                }
            }
            let acc = by_tpl.entry(rec.template_id).or_default();
            acc.count += 1;
            acc.levels[rec.level as usize] += 1;
            if rec.level.is_error() {
                acc.errors += 1;
            }
        }
        let anomalies = if restricted {
            self.anomaly_lines_for(&by_tpl)
        } else {
            self.anomaly_lines()
        };
        let mut top: Vec<TemplateBrief> = by_tpl
            .into_iter()
            .filter_map(|(tid, acc)| {
                if acc.errors == 0 {
                    return None;
                }
                let template = self
                    .drain
                    .clusters
                    .get(tid as usize)
                    .map(|c| c.template.clone())
                    .unwrap_or_else(|| format!("#{tid}"));
                Some(TemplateBrief {
                    id: tid,
                    template,
                    count: acc.count,
                    error_count: acc.errors,
                })
            })
            .collect();
        top.sort_by(|a, b| {
            b.error_count
                .cmp(&a.error_count)
                .then(a.template.cmp(&b.template))
        });
        top.truncate(10);
        let sources = self
            .index
            .files()
            .iter()
            .map(|f| f.origin.name.clone())
            .collect();
        Summary {
            total: ids.len(),
            files: self.index.files().len(),
            payload_bytes: self.index.payload_bytes(),
            index_bytes: self.index.sparse_index_bytes(),
            resident_bytes: resident_rss(),
            tmin_ns: (tmin > 0).then_some(tmin),
            tmax_ns: (tmax > 0).then_some(tmax),
            levels: level_map(&levels),
            top_error_templates: top,
            anomalies,
            sources,
        }
    }

    fn anomaly_lines(&self) -> Vec<String> {
        self.drain
            .clusters
            .iter()
            .filter_map(|c| {
                self.drain
                    .spike_text(c.id, self.index.min_ts, self.index.max_ts)
                    .map(|spike| format!("{} — {spike}", c.template))
            })
            .take(8)
            .collect()
    }

    fn anomaly_lines_for(&self, by_tpl: &HashMap<u32, Acc>) -> Vec<String> {
        self.drain
            .clusters
            .iter()
            .filter(|c| by_tpl.contains_key(&c.id))
            .filter_map(|c| {
                self.drain
                    .spike_text(c.id, self.index.min_ts, self.index.max_ts)
                    .map(|spike| format!("{} — {spike}", c.template))
            })
            .take(8)
            .collect()
    }

    pub fn summary_text(&self, q: &str, max_tokens: usize) -> Result<String> {
        let summary = self.summary(q)?;
        Ok(render_summary(&summary, max_tokens))
    }

    pub fn patterns(&self, q: &str, sort: &str) -> Result<Vec<PatternRow>> {
        Ok(self.patterns_since(q, sort, None)?.0)
    }

    pub fn patterns_since(
        &self,
        q: &str,
        sort: &str,
        after: Option<u64>,
    ) -> Result<(Vec<PatternRow>, CursorWindow)> {
        let cursor = self.resolve_cursor(after);
        let ids = if q.trim().is_empty() {
            self.index.live_ids_after(cursor.min_seq_exclusive)
        } else {
            let parsed = self.parse_query(q)?;
            self.search_unsorted_since(&parsed, None, None, cursor.min_seq_exclusive)
        };
        let mut acc: HashMap<u32, PatAcc> = HashMap::new();
        for id in ids {
            let Some(rec) = self.index.record(id) else {
                continue;
            };
            let row = acc.entry(rec.template_id).or_default();
            row.count += 1;
            row.levels[rec.level as usize] += 1;
            if rec.ts_ns > 0 {
                if row.first_ns == 0 || rec.ts_ns < row.first_ns {
                    row.first_ns = rec.ts_ns;
                }
                if rec.ts_ns > row.last_ns {
                    row.last_ns = rec.ts_ns;
                }
                let bucket = rec.ts_ns - rec.ts_ns.rem_euclid(60_000_000_000);
                insert_pat_bucket(&mut row.buckets, &mut row.bucket_n, bucket);
            }
        }
        let mut rows = Vec::new();
        for (tid, row) in acc {
            let template = self
                .drain
                .clusters
                .get(tid as usize)
                .map(|c| c.template.clone())
                .unwrap_or_else(|| format!("#{tid}"));
            let spike = self
                .drain
                .spike_text(tid, self.index.min_ts, self.index.max_ts);
            let buckets: Vec<(i64, u32, u32)> = row
                .buckets
                .iter()
                .zip(row.bucket_n.iter())
                .map(|(b, n)| (*b, *n, 0))
                .collect();
            rows.push(PatternRow {
                id: tid,
                template,
                count: row.count,
                levels: level_map(&row.levels),
                first: format_ns(row.first_ns),
                last: format_ns(row.last_ns),
                spike,
                spark: drain::sparkline(&buckets, 16),
            });
        }
        match sort {
            "spike" => rows.sort_by(|a, b| {
                let as_ = u8::from(a.spike.is_some());
                let bs = u8::from(b.spike.is_some());
                bs.cmp(&as_)
                    .then(b.count.cmp(&a.count))
                    .then(a.template.cmp(&b.template))
            }),
            "rare" | "rarest" => {
                rows.sort_by(|a, b| a.count.cmp(&b.count).then(a.template.cmp(&b.template)));
            }
            _ => rows.sort_by(|a, b| b.count.cmp(&a.count).then(a.template.cmp(&b.template))),
        }
        Ok((rows, cursor))
    }

    pub fn context(
        &self,
        id: Option<u32>,
        file_id: Option<u32>,
        offset: Option<u64>,
        line: Option<u32>,
        n: u32,
    ) -> Result<ContextView> {
        let id = if let Some(id) = id {
            if self.index.is_evicted(id) {
                anyhow::bail!("event {id} was evicted from the rolling spool");
            }
            id
        } else {
            let file_id = file_id.ok_or_else(|| anyhow!("file_id is required"))?;
            if let Some(off) = offset {
                match self.index.find_by_offset(file_id, off) {
                    Some(found) => found,
                    None => {
                        if self
                            .index
                            .files()
                            .get(file_id as usize)
                            .is_some_and(|f| off < f.min_retained_offset)
                        {
                            anyhow::bail!("offset {off} was evicted from the rolling spool");
                        }
                        anyhow::bail!("no event at offset {off}");
                    }
                }
            } else if let Some(line) = line {
                self.index
                    .find_by_line(file_id, line)
                    .ok_or_else(|| anyhow!("no event at line {line}"))?
            } else {
                return Err(anyhow!("pass id, or file_id plus offset or line"));
            }
        };
        if self.index.is_evicted(id) {
            anyhow::bail!("event {id} was evicted from the rolling spool");
        }
        let rec = self
            .index
            .record(id)
            .ok_or_else(|| anyhow!("unknown event {id}"))?;
        let file = self.index.file(rec.file_id);
        let total = file.bytes.byte_len();
        let ev_end = rec.offset.saturating_add(u64::from(rec.len)).min(total);
        let ev_raw = file.bytes.read_range(rec.offset, ev_end);
        let event_lines = trim_event_lines(&ev_raw);
        let before = read_lines_before(&file.bytes, rec.offset, n as usize);
        let after = read_lines_after(&file.bytes, ev_end, n as usize);
        let stack = if event_lines.contains('\n') {
            if parser::is_multiline_json_text(&event_lines) {
                self.index
                    .facets_of(id)
                    .into_iter()
                    .find(|(k, _)| k == "stack")
                    .map(|(_, v)| v.display())
                    .unwrap_or_default()
            } else {
                event_lines
                    .split_once('\n')
                    .map(|(_, r)| r.to_string())
                    .unwrap_or_default()
            }
        } else {
            String::new()
        };
        let preview = self.preview(id).ok_or_else(|| anyhow!("missing event"))?;
        Ok(ContextView {
            event: preview,
            before,
            after,
            stack,
            event_text: event_lines,
        })
    }

    pub fn trace(&self, id: &str) -> Vec<EventPreview> {
        let mut ids: Vec<u32> = self.index.correlation(id);
        if ids.is_empty() {
            // Fall back to a facet equality scan across the well-known keys.
            for key in [
                "req_id",
                "request_id",
                "trace_id",
                "span_id",
                "correlation_id",
                "requestId",
                "traceId",
            ] {
                let q = Query::from_pred(Pred::Field {
                    key: key.into(),
                    op: FieldOp::Eq(id.to_string()),
                    neg: false,
                });
                ids.extend(self.search(&q, None, None));
            }
            ids.sort_unstable();
            ids.dedup();
        }
        ids.sort_by(|&a, &b| self.cmp_time(a, b));
        ids.into_iter().filter_map(|id| self.preview(id)).collect()
    }

    pub fn histogram(&self, q: &str, buckets: usize) -> Result<Histogram> {
        let buckets = buckets.max(1);
        if q.trim().is_empty() {
            let bh = self.index.histogram_all_blocks(buckets);
            return Ok(Histogram {
                tmin_ns: bh.tmin_ns,
                tmax_ns: bh.tmax_ns,
                buckets: bh
                    .buckets
                    .into_iter()
                    .map(|b| HistBucket {
                        start_ns: b.start_ns,
                        end_ns: b.end_ns,
                        info: b.info,
                        warn: b.warn,
                        error: b.error,
                    })
                    .collect(),
            });
        }
        let parsed = self.parse_query(q)?;
        let ids = self.search_unsorted_since(&parsed, None, None, 0);
        Ok(self.histogram_ids(&ids, buckets))
    }

    pub fn histogram_ids(&self, ids: &[u32], buckets: usize) -> Histogram {
        let mut tmin = 0i64;
        let mut tmax = 0i64;
        let mut timed = Vec::new();
        let mut info = 0u64;
        let mut warn = 0u64;
        let mut error = 0u64;
        for &id in ids {
            let Some(rec) = self.index.record(id) else {
                continue;
            };
            match rec.level.band() {
                "warn" => warn += 1,
                "error" => error += 1,
                _ => info += 1,
            }
            if rec.ts_ns > 0 {
                if tmin == 0 || rec.ts_ns < tmin {
                    tmin = rec.ts_ns;
                }
                if rec.ts_ns > tmax {
                    tmax = rec.ts_ns;
                }
                timed.push(rec);
            }
        }
        if timed.is_empty() || tmax <= tmin {
            return Histogram {
                tmin_ns: (tmin > 0).then_some(tmin),
                tmax_ns: (tmax > 0).then_some(tmax),
                buckets: vec![HistBucket {
                    start_ns: tmin,
                    end_ns: tmax,
                    info,
                    warn,
                    error,
                }],
            };
        }
        let buckets = buckets.max(1);
        let span = (tmax - tmin).max(1);
        let mut rows = vec![
            HistBucket {
                start_ns: 0,
                end_ns: 0,
                info: 0,
                warn: 0,
                error: 0
            };
            buckets
        ];
        for (i, row) in rows.iter_mut().enumerate() {
            let a = tmin + span * i as i64 / buckets as i64;
            let b = if i + 1 == buckets {
                tmax
            } else {
                tmin + span * (i as i64 + 1) / buckets as i64
            };
            row.start_ns = a;
            row.end_ns = b;
        }
        for rec in timed {
            let mut idx = ((rec.ts_ns - tmin) as i128 * buckets as i128 / span as i128) as usize;
            if idx >= buckets {
                idx = buckets - 1;
            }
            match rec.level.band() {
                "warn" => rows[idx].warn += 1,
                "error" => rows[idx].error += 1,
                _ => rows[idx].info += 1,
            }
        }
        Histogram {
            tmin_ns: Some(tmin),
            tmax_ns: Some(tmax),
            buckets: rows,
        }
    }

    pub fn query_page(&self, req: PageQuery<'_>) -> Result<QueryPage> {
        let cursor = self.resolve_cursor(req.after);
        let parsed = if req.query.trim().is_empty() {
            Query { expr: None }
        } else {
            self.parse_query(req.query)?
        };
        let mut ids = self.search_since(&parsed, req.from_ns, req.to_ns, cursor.min_seq_exclusive);
        if req.newest_first {
            ids.reverse();
        }
        let total = ids.len();
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        let mut tokens = 0usize;
        let mut skipped = 0usize;
        let mut truncated = false;
        let mut visited = 0usize;
        for id in ids {
            visited += 1;
            let Some(preview) = self.preview(id) else {
                continue;
            };
            if req.dedup {
                let key = (preview.template_id, preview.message.clone());
                if !seen.insert(key) {
                    continue;
                }
            }
            let cost = estimate_tokens(&preview.message) + 8;
            if skipped < req.offset {
                skipped += 1;
                continue;
            }
            if events.len() >= req.limit {
                truncated = true;
                visited -= 1;
                break;
            }
            if let Some(budget) = req.token_budget {
                if !events.is_empty() && tokens + cost > budget {
                    truncated = true;
                    visited -= 1;
                    break;
                }
            }
            tokens += cost;
            events.push(preview);
        }
        let remaining = if req.dedup {
            if truncated {
                total.saturating_sub(visited)
            } else {
                0
            }
        } else {
            total.saturating_sub(req.offset.saturating_add(events.len()))
        };
        if !req.dedup && remaining > 0 && events.len() >= req.limit {
            truncated = true;
        }
        Ok(QueryPage {
            total,
            offset: req.offset,
            limit: req.limit,
            truncated,
            remaining,
            estimated_tokens: tokens,
            next_cursor: cursor.next_cursor,
            cursor_reset: cursor.cursor_reset,
            events,
        })
    }

    pub fn facets_for(&self, q: &str, limit: usize) -> Result<Vec<FacetCount>> {
        self.facets_since(q, None, limit)
    }

    pub fn facets_since(
        &self,
        q: &str,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<FacetCount>> {
        let cursor = self.resolve_cursor(after);
        if q.trim().is_empty() && cursor.min_seq_exclusive == 0 {
            return Ok(self
                .index
                .global_facets(limit)
                .into_iter()
                .map(|(key, values)| FacetCount { key, values })
                .collect());
        }
        let ids = if q.trim().is_empty() {
            self.index.live_ids_after(cursor.min_seq_exclusive)
        } else {
            let parsed = self.parse_query(q)?;
            self.search_unsorted_since(&parsed, None, None, cursor.min_seq_exclusive)
        };
        Ok(self.facets_for_ids(&ids, limit))
    }

    pub fn facets_for_ids(&self, ids: &[u32], limit: usize) -> Vec<FacetCount> {
        let mut sketches: HashMap<String, crate::index::sketch::SpaceSaving> = HashMap::new();
        for &id in ids {
            self.index.visit_facets_ref(id, |k, v| {
                if k == "stack" || k == "format_detail" {
                    return;
                }
                if let Some(sketch) = sketches.get_mut(k) {
                    sketch.observe_facet_ref(v);
                } else {
                    let mut sketch = crate::index::sketch::SpaceSaving::new();
                    sketch.observe_facet_ref(v);
                    sketches.insert(k.to_string(), sketch);
                }
            });
        }
        let mut keys: Vec<String> = sketches.keys().cloned().collect();
        keys.sort_by(|a, b| facet_rank(a).cmp(&facet_rank(b)).then(a.cmp(b)));
        let mut out = Vec::new();
        for key in keys {
            if let Some(sketch) = sketches.remove(&key) {
                let values = sketch.top(limit);
                if !values.is_empty() {
                    out.push(FacetCount { key, values });
                }
            }
        }
        out
    }
}

fn facet_rank(name: &str) -> u8 {
    match name {
        "level" => 0,
        "service" => 1,
        "source" => 2,
        "status" => 3,
        "host" => 4,
        "method" => 5,
        _ => 9,
    }
}

fn now_unix_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

struct PreparedEvent {
    group: RawGroup,
    parsed: ParsedEvent,
    tokens: Vec<String>,
    fallback_ts: i64,
    event_ts: i64,
}

/// Pre-parsed and Drain-tokenized batch prepared outside `Engine`'s write lock.
pub struct PreparedLines {
    events: Vec<PreparedEvent>,
    consumed: usize,
    newlines: u32,
    has_ansi: bool,
}

fn resident_rss() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: u64 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages.saturating_mul(4096)
}

#[derive(Default)]
struct StreamMarkerState {
    stream: Option<String>,
    ts_ns: Option<i64>,
    service: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StreamMarker {
    pub stream: String,
    pub ts_ns: Option<i64>,
    pub service: Option<String>,
}

/// Parse an extensible `@@@LOGFOG-STREAM <stream>[ k=v ...]` marker line.
/// Supports legacy `@@@LOGFOG-STREAM stdout`, R11 `ts=<unix_ns>`, R13 `service=<name>`,
/// and ignores unknown future `k=v` tags.
pub(crate) fn parse_stream_marker(line: &str) -> Option<StreamMarker> {
    let rest = line
        .trim_end_matches('\r')
        .strip_prefix("@@@LOGFOG-STREAM ")?;
    let mut parts = rest.split_whitespace();
    let stream = parts.next()?.to_string();
    let mut ts_ns = None;
    let mut service = None;
    for kv in parts {
        if let Some(raw_ts) = kv.strip_prefix("ts=") {
            if let Ok(parsed) = raw_ts.parse::<i64>() {
                ts_ns = Some(parsed);
            }
        } else if let Some(svc) = kv.strip_prefix("service=") {
            if !svc.is_empty() {
                service = Some(svc.to_string());
            }
        }
    }
    Some(StreamMarker {
        stream,
        ts_ns,
        service,
    })
}

fn note_stream(suffix: &[u8], scanned: &mut usize, rel: usize, current: &mut StreamMarkerState) {
    let end = rel.min(suffix.len());
    let start = (*scanned).min(end);
    if start == end {
        return;
    }
    let chunk = String::from_utf8_lossy(&suffix[start..end]);
    for line in chunk.split('\n') {
        if let Some(marker) = parse_stream_marker(line) {
            current.stream = Some(marker.stream);
            current.ts_ns = marker.ts_ns;
            current.service = marker.service;
        }
    }
    *scanned = end;
}

fn insert_pat_bucket(buckets: &mut Vec<i64>, counts: &mut Vec<u32>, bucket: i64) {
    if let Some(&last) = buckets.last() {
        if last == bucket {
            if let Some(n) = counts.last_mut() {
                *n = n.saturating_add(1);
            }
            return;
        }
        if bucket > last {
            buckets.push(bucket);
            counts.push(1);
            return;
        }
    }
    match buckets.binary_search(&bucket) {
        Ok(idx) => counts[idx] = counts[idx].saturating_add(1),
        Err(idx) => {
            buckets.insert(idx, bucket);
            counts.insert(idx, 1);
        }
    }
}

fn trim_event_lines(raw: &[u8]) -> String {
    let mut slice = raw;
    if slice.ends_with(b"\n") {
        slice = &slice[..slice.len() - 1];
    }
    if slice.ends_with(b"\r") {
        slice = &slice[..slice.len() - 1];
    }
    let text = String::from_utf8_lossy(slice);
    let stripped = if slice.contains(&0x1b) {
        parser::strip_ansi(&text)
    } else {
        text.into_owned()
    };
    stripped
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect::<Vec<_>>()
        .join("\n")
}

fn read_lines_before(bytes: &FileBytes, offset: u64, n: usize) -> Vec<String> {
    const MAX_WINDOW: u64 = 4 * 1024 * 1024;
    let floor = bytes.min_retained_offset();
    if n == 0 || offset <= floor {
        return Vec::new();
    }
    let mut window = 8 * 1024u64;
    let slice = loop {
        let start = offset.saturating_sub(window).max(floor);
        let raw = bytes.read_range(start, offset);
        let trimmed = raw.strip_suffix(b"\n").unwrap_or(&raw);
        let newlines = trimmed.iter().filter(|&&b| b == b'\n').count();
        if newlines >= n || start <= floor || window >= MAX_WINDOW {
            break trimmed.to_vec();
        }
        window = window.saturating_mul(2).min(MAX_WINDOW);
    };
    if slice.is_empty() && offset <= floor.saturating_add(1) {
        return Vec::new();
    }
    let mut lines = physical_lines(&slice);
    if lines.len() > n {
        let drain = lines.len() - n;
        lines.drain(..drain);
    }
    lines
}

fn read_lines_after(bytes: &FileBytes, end: u64, n: usize) -> Vec<String> {
    const MAX_WINDOW: u64 = 4 * 1024 * 1024;
    let total = bytes.byte_len();
    if n == 0 || end >= total {
        return Vec::new();
    }
    let mut window = 8 * 1024u64;
    let slice = loop {
        let stop = end.saturating_add(window).min(total);
        let raw = bytes.read_range(end, stop);
        let newlines = raw.iter().filter(|&&b| b == b'\n').count();
        if newlines >= n || stop >= total || window >= MAX_WINDOW {
            break raw;
        }
        window = window.saturating_mul(2).min(MAX_WINDOW);
    };
    let trimmed = slice.strip_suffix(b"\n").unwrap_or(&slice);
    if trimmed.is_empty() && slice.is_empty() {
        return Vec::new();
    }
    let mut lines = physical_lines(trimmed);
    lines.truncate(n);
    lines
}

fn physical_lines(data: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(data);
    let stripped = if data.contains(&0x1b) {
        parser::strip_ansi(&text)
    } else {
        text.into_owned()
    };
    stripped
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect()
}

fn level_map(levels: &[u64; 7]) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    for (i, n) in levels.iter().enumerate() {
        if *n == 0 {
            continue;
        }
        let name = level_from_u8(i as u8).as_str().to_string();
        map.insert(name, *n);
    }
    map
}

fn level_from_u8(v: u8) -> Level {
    match v {
        1 => Level::Trace,
        2 => Level::Debug,
        3 => Level::Info,
        4 => Level::Warn,
        5 => Level::Error,
        6 => Level::Fatal,
        _ => Level::Unknown,
    }
}

pub fn render_summary(summary: &Summary, max_tokens: usize) -> String {
    let span = match (
        summary.tmin_ns.and_then(format_ns),
        summary.tmax_ns.and_then(format_ns),
    ) {
        (Some(a), Some(b)) => format!("{a} .. {b}"),
        _ => "n/a".into(),
    };
    let levels = summary
        .levels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![
        format!("events {}", summary.total),
        format!("span {span}"),
        format!("levels {levels}"),
        format!(
            "sources {}",
            summary
                .sources
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        ),
        format!(
            "index {} bytes / payload {} bytes / rss {} bytes",
            summary.index_bytes, summary.payload_bytes, summary.resident_bytes
        ),
        "top_error_templates:".into(),
    ];
    if summary.top_error_templates.is_empty() {
        lines.push("  (none)".into());
    }
    for (i, t) in summary.top_error_templates.iter().enumerate() {
        lines.push(format!("  {}. ({}) {}", i + 1, t.error_count, t.template));
    }
    lines.push("anomalies:".into());
    if summary.anomalies.is_empty() {
        lines.push("  (none)".into());
    } else {
        for a in &summary.anomalies {
            lines.push(format!("  - {a}"));
        }
    }
    // Drop template/anomaly lines from the bottom until the token budget fits.
    while estimate_tokens(&lines.join("\n")) > max_tokens && lines.len() > 6 {
        lines.pop();
    }
    let mut text = lines.join("\n");
    if estimate_tokens(&text) > max_tokens {
        let bytes = max_tokens.saturating_mul(4);
        let mut end = bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

#[derive(Debug, Default)]
struct Acc {
    count: u64,
    errors: u64,
    levels: [u64; 7],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorWindow {
    pub min_seq_exclusive: u64,
    pub next_cursor: u64,
    pub cursor_reset: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct TemplateDelta {
    pub template: String,
    pub left: u64,
    pub right: u64,
    pub delta: i64,
}

pub fn diff_templates(left: &Engine, right: &Engine) -> Vec<TemplateDelta> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut a: BTreeMap<String, u64> = BTreeMap::new();
    let mut b: BTreeMap<String, u64> = BTreeMap::new();
    for cluster in &left.drain.clusters {
        if cluster.count > 0 {
            *a.entry(cluster.template.clone()).or_default() += cluster.count;
        }
    }
    for cluster in &right.drain.clusters {
        if cluster.count > 0 {
            *b.entry(cluster.template.clone()).or_default() += cluster.count;
        }
    }
    let mut names = BTreeSet::new();
    names.extend(a.keys().cloned());
    names.extend(b.keys().cloned());
    let mut rows = Vec::new();
    for template in names {
        let left_n = a.get(&template).copied().unwrap_or(0);
        let right_n = b.get(&template).copied().unwrap_or(0);
        if left_n == right_n {
            continue;
        }
        rows.push(TemplateDelta {
            template,
            left: left_n,
            right: right_n,
            delta: right_n as i64 - left_n as i64,
        });
    }
    rows.sort_by(|x, y| {
        y.delta
            .abs()
            .cmp(&x.delta.abs())
            .then(x.template.cmp(&y.template))
    });
    rows
}

pub fn correlation_id_for(ev: &EventPreview) -> Option<String> {
    [
        "trace_id",
        "traceId",
        "request_id",
        "requestId",
        "req_id",
        "reqId",
        "correlation_id",
        "correlationId",
        "span_id",
        "spanId",
    ]
    .iter()
    .find_map(|key| ev.facets.get(*key))
    .or_else(|| {
        ev.facets
            .iter()
            .find(|(k, _)| crate::types::is_correlation_key(k))
            .map(|(_, v)| v)
    })
    .cloned()
}

pub fn to_markdown(engine: &Engine, id: u32, lines: u32) -> Result<String> {
    let ctx = engine.context(Some(id), None, None, None, lines)?;
    let trace = correlation_id_for(&ctx.event).map(|cid| {
        let events = engine.trace(&cid);
        (cid, events)
    });
    Ok(format_markdown_parts(&ctx, trace.as_ref()))
}

pub fn format_markdown_parts(
    ctx: &ContextView,
    trace: Option<&(String, Vec<EventPreview>)>,
) -> String {
    let ev = &ctx.event;
    let mut out = String::new();
    out.push_str(&format!(
        "## {} {} {}\n\n",
        ev.level, ev.service, ev.message
    ));
    out.push_str(&format!(
        "- file_id: {}\n- line: {}\n- offset: {}\n",
        ev.file_id, ev.line, ev.offset
    ));
    if let Some(ts) = &ev.ts {
        let source = if ev.time_is_parsed {
            "parsed"
        } else {
            "arrival"
        };
        out.push_str(&format!("- time: {ts} ({source})\n"));
    }
    out.push('\n');
    if !ctx.stack.is_empty() {
        out.push_str("### stack\n\n```text\n");
        out.push_str(ctx.stack.trim_end());
        out.push_str("\n```\n\n");
    }
    out.push_str("### context\n\n```text\n");
    for line in &ctx.before {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&ctx.event_text);
    out.push('\n');
    for line in &ctx.after {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("```\n");
    if let Some((cid, events)) = trace {
        out.push_str(&format!("\n### trace {cid}\n\n"));
        for event in events {
            out.push_str(&format!(
                "- file {} line {} {} {} {}\n",
                event.file_id,
                event.line,
                event.ts.as_deref().unwrap_or("-"),
                event.service,
                event.message
            ));
        }
    }
    out
}

#[derive(Default)]
struct PatAcc {
    count: u64,
    levels: [u64; 7],
    first_ns: i64,
    last_ns: i64,
    buckets: Vec<i64>,
    bucket_n: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct EventPreview {
    pub id: u32,
    pub seq: u64,
    pub file_id: u32,
    pub offset: u64,
    pub len: u32,
    pub line: u32,
    pub span_lines: u16,
    pub ts_ns: i64,
    pub ts: Option<String>,
    pub time_is_parsed: bool,
    pub level: String,
    pub source: String,
    pub host: String,
    pub service: String,
    pub message: String,
    pub template_id: u32,
    pub template: String,
    pub facets: BTreeMap<String, String>,
    pub format: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub total: usize,
    pub files: usize,
    pub payload_bytes: u64,
    pub index_bytes: u64,
    /// Process resident set at summary time (`/proc/self/statm` on Linux).
    pub resident_bytes: u64,
    pub tmin_ns: Option<i64>,
    pub tmax_ns: Option<i64>,
    pub levels: BTreeMap<String, u64>,
    pub top_error_templates: Vec<TemplateBrief>,
    pub anomalies: Vec<String>,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct TemplateBrief {
    pub id: u32,
    pub template: String,
    pub count: u64,
    pub error_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PatternRow {
    pub id: u32,
    pub template: String,
    pub count: u64,
    pub levels: BTreeMap<String, u64>,
    pub first: Option<String>,
    pub last: Option<String>,
    pub spike: Option<String>,
    pub spark: Vec<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistBucket {
    pub start_ns: i64,
    pub end_ns: i64,
    pub info: u64,
    pub warn: u64,
    pub error: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Histogram {
    pub tmin_ns: Option<i64>,
    pub tmax_ns: Option<i64>,
    pub buckets: Vec<HistBucket>,
}

/// A bounded page of query hits. MCP sets `token_budget` and `dedup`.
pub struct PageQuery<'a> {
    pub query: &'a str,
    pub from_ns: Option<i64>,
    pub to_ns: Option<i64>,
    pub after: Option<u64>,
    pub offset: usize,
    pub limit: usize,
    pub token_budget: Option<usize>,
    pub dedup: bool,
    /// MCP and `--json` default to newest-first. The browser keeps oldest-first.
    pub newest_first: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueryPage {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub truncated: bool,
    pub remaining: usize,
    pub estimated_tokens: usize,
    pub next_cursor: u64,
    pub cursor_reset: bool,
    pub events: Vec<EventPreview>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FacetCount {
    pub key: String,
    pub values: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContextView {
    pub event: EventPreview,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub stack: String,
    pub event_text: String,
}

fn is_compressed(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name.ends_with(".gz") || name.ends_with(".zst") || name.ends_with(".zstd")
}

fn read_compressed(path: &Path) -> Result<FileBytes> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = Vec::new();
    if name.ends_with(".gz") {
        let mut dec = flate2::read::GzDecoder::new(file);
        dec.read_to_end(&mut buf)
            .with_context(|| format!("gunzip {}", path.display()))?;
    } else {
        let mut dec =
            zstd::Decoder::new(file).with_context(|| format!("zstd {}", path.display()))?;
        dec.read_to_end(&mut buf)
            .with_context(|| format!("unzstd {}", path.display()))?;
    }
    Ok(FileBytes::Buf(buf))
}

fn map_file(path: &Path, len: u64) -> Result<FileBytes> {
    if len == 0 {
        return Ok(FileBytes::Buf(Vec::new()));
    }
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // SAFETY: read-only map of a local log. Follow mode uses a Vec instead so
    // appends do not race a live mapping. Callers do not mutate the file
    // through this map.
    let map = unsafe { memmap2::MmapOptions::new().map(&file)? };
    Ok(FileBytes::Map(map))
}

fn file_inode(meta: &std::fs::Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        Some(meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Load every source named by the CLI into a fresh `Engine`, in batch mode.
pub fn load_batch(opts: &LoadRequest) -> Result<Engine> {
    let mut engine = Engine::new();
    load_batch_into(&mut engine, opts)?;
    Ok(engine)
}

/// Load every source named by the CLI into an existing (optionally Drain-seeded) `Engine`.
pub fn load_batch_into(engine: &mut Engine, opts: &LoadRequest) -> Result<()> {
    if opts.read_stdin {
        engine.ingest_stdin()?;
    }
    engine.ingest_paths(&opts.paths, opts.follow)?;
    for spec in &opts.ssh {
        let host = crate::sources::ssh_host(spec)?;
        for (name, bytes) in crate::sources::read_ssh(spec)? {
            let mut origin = Origin::named(SourceKind::Ssh, name, "");
            origin.host = host.clone();
            engine.ingest_bytes(origin, bytes)?;
        }
    }
    for container in &opts.docker {
        let bytes = crate::sources::read_docker(container, opts.remote_lines)?;
        engine.ingest_bytes(
            Origin::named(SourceKind::Docker, format!("docker:{container}"), container),
            bytes,
        )?;
    }
    for unit in &opts.journald {
        let bytes = crate::sources::read_journal(unit, opts.remote_lines)?;
        engine.ingest_bytes(
            Origin::named(SourceKind::Journald, format!("journal:{unit}"), unit),
            bytes,
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LoadRequest {
    pub paths: Vec<String>,
    pub ssh: Vec<String>,
    pub docker: Vec<String>,
    pub journald: Vec<String>,
    pub read_stdin: bool,
    pub follow: bool,
    pub remote_lines: usize,
}

impl LoadRequest {
    pub fn paths_only(paths: Vec<String>) -> Self {
        Self {
            paths,
            ssh: Vec::new(),
            docker: Vec::new(),
            journald: Vec::new(),
            read_stdin: false,
            follow: false,
            remote_lines: 5_000,
        }
    }
}

pub fn followed_paths(paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in paths {
        if p == "-" {
            continue;
        }
        for path in crate::sources::expand_input(p)? {
            if path.is_file() && !is_compressed(&path) {
                out.push(path);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stream_marker_supports_legacy_ts_and_future_tags() {
        assert_eq!(
            parse_stream_marker("@@@LOGFOG-STREAM stdout"),
            Some(StreamMarker {
                stream: "stdout".to_string(),
                ts_ns: None,
                service: None,
            })
        );
        assert_eq!(
            parse_stream_marker("@@@LOGFOG-STREAM stderr ts=1796200000000000000\r"),
            Some(StreamMarker {
                stream: "stderr".to_string(),
                ts_ns: Some(1_796_200_000_000_000_000),
                service: None,
            })
        );
        assert_eq!(
            parse_stream_marker(
                "@@@LOGFOG-STREAM stdout service=api ts=1796200000123456789 pid=42"
            ),
            Some(StreamMarker {
                stream: "stdout".to_string(),
                ts_ns: Some(1_796_200_000_123_456_789),
                service: Some("api".to_string()),
            })
        );
        assert_eq!(
            parse_stream_marker("@@@LOGFOG-STREAM stderr ts=notanumber service=worker"),
            Some(StreamMarker {
                stream: "stderr".to_string(),
                ts_ns: None,
                service: Some("worker".to_string()),
            })
        );
        assert_eq!(parse_stream_marker("INFO ordinary log line"), None);
    }

    #[test]
    fn consume_carries_stream_marker_across_256k_chunk_boundary() {
        let mut raw = Vec::new();
        // Fill just under one 256 KiB chunk with plain lines, then place a marker at the
        // chunk tail so its payload line lands in the next chunk.
        let filler = b"INFO padding line for chunk boundary test 0123456789abcdef\n";
        while raw.len() < 256 * 1024 - 10 {
            raw.extend_from_slice(filler);
        }
        let marker_ts: i64 = 1_796_200_123_000_000_000;
        raw.extend_from_slice(format!("@@@LOGFOG-STREAM stderr ts={marker_ts}\n").as_bytes());
        raw.extend_from_slice(b"ERROR line_after_chunk_boundary\n");

        let mut engine = Engine::new();
        engine
            .ingest_live_bytes(Origin::named(SourceKind::File, "spool", "spool"), raw)
            .unwrap();
        let hits = engine.query("\"line_after_chunk_boundary\"").unwrap();
        assert_eq!(hits.len(), 1);
        let id = hits[0];
        let rec = engine.record(id).unwrap();
        assert_eq!(rec.ts_ns, marker_ts);
        let prev = engine.preview(id).unwrap();
        assert_eq!(
            prev.facets.get("stream").map(String::as_str),
            Some("stderr")
        );
    }
}
