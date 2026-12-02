//! Rolling segmented on-disk spool for `logfog run`, live `stdin`, and
//! `--follow` remote streams (SSH, Docker, journald).
//!
//! Segments are named `seg-{seq:08}-{start_offset:016}.log` so any reader can
//! discover active logical byte ranges lock-free without a manifest file. When
//! total segment bytes exceed `LOGFOG_RETAIN_MB` (default 512 MiB), the oldest
//! segment is deleted and `min_retained_offset` advances.

use crate::index::read_file_at;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MIN_RETAIN_BYTES: u64 = 1024 * 1024;
const MIN_SEGMENT_BYTES: u64 = 256 * 1024;
const MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionMeta {
    pub id: String,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub generation: u64,
}

#[derive(Debug, Clone)]
pub struct SegmentInfo {
    pub seq: u64,
    pub start: u64,
    pub len: u64,
    pub path: PathBuf,
}

impl SegmentInfo {
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.len)
    }
}

pub fn segment_cap_for(retain_bytes: u64) -> u64 {
    let retain = retain_bytes.max(MIN_RETAIN_BYTES);
    (retain / 4).clamp(MIN_SEGMENT_BYTES, MAX_SEGMENT_BYTES)
}

pub fn segment_filename(seq: u64, start: u64) -> String {
    format!("seg-{seq:08}-{start:016}.log")
}

pub fn parse_segment_name(name: &str) -> Option<(u64, u64)> {
    let inner = name.strip_prefix("seg-")?.strip_suffix(".log")?;
    let (seq_s, start_s) = inner.split_once('-')?;
    let seq = seq_s.parse::<u64>().ok()?;
    let start = start_s.parse::<u64>().ok()?;
    Some((seq, start))
}

pub fn scan_segments(dir: &Path) -> std::io::Result<Vec<SegmentInfo>> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(err) => return Err(err),
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((seq, start)) = parse_segment_name(name) else {
            continue;
        };
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        out.push(SegmentInfo {
            seq,
            start,
            len: meta.len(),
            path: ent.path(),
        });
    }
    out.sort_by_key(|s| (s.seq, s.start));
    // Backward compatibility with legacy single-file `spool.log`.
    if out.is_empty() {
        let legacy = dir.join("spool.log");
        if let Ok(meta) = fs::metadata(&legacy) {
            if meta.is_file() {
                out.push(SegmentInfo {
                    seq: 0,
                    start: 0,
                    len: meta.len(),
                    path: legacy,
                });
            }
        }
    }
    Ok(out)
}

pub fn has_segments(dir: &Path) -> bool {
    scan_segments(dir).is_ok_and(|s| !s.is_empty())
}

pub fn read_session_meta(dir: &Path) -> Option<SessionMeta> {
    let bytes = fs::read(dir.join("meta.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Write `meta.json` atomically. When `fresh` is true, increments `generation`
/// so attached readers know to reset offsets and re-ingest cleanly.
pub fn write_session_meta(dir: &Path, id: &str, cmd: &[String], fresh: bool) -> Result<u64> {
    fs::create_dir_all(dir)?;
    let prev = read_session_meta(dir).map(|m| m.generation).unwrap_or(0);
    let generation = if fresh || prev == 0 {
        prev.saturating_add(1)
    } else {
        prev
    };
    let meta = SessionMeta {
        id: id.to_string(),
        cmd: cmd.to_vec(),
        generation,
    };
    let tmp = dir.join("meta.json.tmp");
    let final_path = dir.join("meta.json");
    fs::write(&tmp, serde_json::to_vec_pretty(&meta)?)?;
    fs::rename(&tmp, &final_path)?;
    Ok(generation)
}

/// Remove all existing spool segments (and legacy `spool.log`) in `dir`.
pub fn clear_segments(dir: &Path) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == "spool.log" || parse_segment_name(name).is_some() {
            let _ = fs::remove_file(ent.path());
        }
    }
    Ok(())
}

/// Single-writer rolling segmented spool (also readable in-process for live
/// `stdin` / SSH / Docker / journald streams).
pub struct RollingSpoolWriter {
    dir: PathBuf,
    retain_bytes: u64,
    segment_cap: u64,
    segments: Vec<SegmentInfo>,
    active_file: File,
    /// Cached read-only file descriptors per active segment so concurrent
    /// `read_range` queries avoid per-row `open()`/`close()` VFS churn.
    handles: HashMap<u64, File>,
    total_disk_bytes: u64,
    auto_cleanup: bool,
}

impl RollingSpoolWriter {
    pub fn open(dir: PathBuf, retain_bytes: u64, fresh: bool, auto_cleanup: bool) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("create spool dir {}", dir.display()))?;
        let retain_bytes = retain_bytes.max(MIN_RETAIN_BYTES);
        let segment_cap = segment_cap_for(retain_bytes);
        if fresh {
            clear_segments(&dir)?;
        }
        let mut segments = scan_segments(&dir)?;
        // Drop legacy `spool.log` only if mixing with new segmented format when appending.
        let (active_file, total_disk_bytes) = if let Some(last) = segments.last() {
            if last.seq == 0 {
                // Upgrade from legacy single file: start a new segment right after it.
                let next_start = last.end();
                let seg_path = dir.join(segment_filename(1, next_start));
                let file = OpenOptions::new()
                    .read(true)
                    .create(true)
                    .append(true)
                    .open(&seg_path)?;
                let existing = last.len;
                segments.push(SegmentInfo {
                    seq: 1,
                    start: next_start,
                    len: 0,
                    path: seg_path,
                });
                (file, existing)
            } else {
                let file = OpenOptions::new()
                    .read(true)
                    .create(true)
                    .append(true)
                    .open(&last.path)?;
                let total: u64 = segments.iter().map(|s| s.len).sum();
                (file, total)
            }
        } else {
            let seg_path = dir.join(segment_filename(1, 0));
            let file = OpenOptions::new()
                .read(true)
                .create(true)
                .append(true)
                .open(&seg_path)?;
            segments.push(SegmentInfo {
                seq: 1,
                start: 0,
                len: 0,
                path: seg_path,
            });
            (file, 0)
        };
        let mut writer = Self {
            dir,
            retain_bytes,
            segment_cap,
            segments,
            active_file,
            handles: HashMap::new(),
            total_disk_bytes,
            auto_cleanup,
        };
        writer.evict_if_over_cap();
        writer.sync_handles();
        Ok(writer)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn min_retained_offset(&self) -> u64 {
        self.segments.first().map(|s| s.start).unwrap_or(0)
    }

    pub fn logical_len(&self) -> u64 {
        self.segments.last().map(SegmentInfo::end).unwrap_or(0)
    }

    pub fn disk_bytes(&self) -> u64 {
        self.total_disk_bytes
    }

    /// Write an atomic record (e.g. stream marker + full line). Rotates before
    /// exceeding `segment_cap` and deletes the oldest segment(s) once total
    /// retained bytes exceed `retain_bytes`.
    pub fn write_record(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let need_rotate = self.segments.last().is_some_and(|s| {
            s.len > 0 && s.len.saturating_add(bytes.len() as u64) > self.segment_cap
        });
        if need_rotate {
            self.rotate()?;
        }
        self.active_file.write_all(bytes)?;
        if let Some(last) = self.segments.last_mut() {
            last.len = last.len.saturating_add(bytes.len() as u64);
        }
        self.total_disk_bytes = self.total_disk_bytes.saturating_add(bytes.len() as u64);
        self.evict_if_over_cap();
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        let (next_seq, next_start) = match self.segments.last() {
            Some(last) => (last.seq.saturating_add(1), last.end()),
            None => (1, 0),
        };
        let path = self.dir.join(segment_filename(next_seq, next_start));
        let file = OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .open(&path)?;
        self.active_file = file;
        if let Ok(read_handle) = File::open(&path) {
            self.handles.insert(next_seq, read_handle);
        }
        self.segments.push(SegmentInfo {
            seq: next_seq,
            start: next_start,
            len: 0,
            path,
        });
        Ok(())
    }

    fn evict_if_over_cap(&mut self) {
        while self.segments.len() > 1 && self.total_disk_bytes > self.retain_bytes {
            let oldest = self.segments.remove(0);
            self.handles.remove(&oldest.seq);
            self.total_disk_bytes = self.total_disk_bytes.saturating_sub(oldest.len);
            let _ = fs::remove_file(&oldest.path);
        }
    }

    fn sync_handles(&mut self) {
        for seg in &self.segments {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.handles.entry(seg.seq) {
                if let Ok(file) = File::open(&seg.path) {
                    entry.insert(file);
                }
            }
        }
    }

    pub fn read_range(&self, start: u64, end: u64) -> Vec<u8> {
        read_segments_range(&self.segments, Some(&self.handles), start, end)
    }
}

impl Drop for RollingSpoolWriter {
    fn drop(&mut self) {
        if self.auto_cleanup {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RefreshStatus {
    pub generation_changed: bool,
    pub generation: u64,
    pub min_retained_offset: u64,
    pub logical_len: u64,
}

/// Lock-free reader over a rolling segmented session directory (used by `--attach`).
pub struct RollingSpoolReader {
    dir: PathBuf,
    generation: u64,
    segments: Vec<SegmentInfo>,
    handles: HashMap<u64, File>,
}

impl RollingSpoolReader {
    pub fn open(dir: PathBuf) -> Result<Self> {
        let generation = read_session_meta(&dir).map(|m| m.generation).unwrap_or(0);
        let segments = scan_segments(&dir)?;
        let mut reader = Self {
            dir,
            generation,
            segments,
            handles: HashMap::new(),
        };
        reader.sync_handles();
        Ok(reader)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn min_retained_offset(&self) -> u64 {
        self.segments.first().map(|s| s.start).unwrap_or(0)
    }

    pub fn logical_len(&self) -> u64 {
        self.segments.last().map(SegmentInfo::end).unwrap_or(0)
    }

    pub fn disk_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.len).sum()
    }

    pub fn refresh(&mut self) -> Result<RefreshStatus> {
        let meta_gen = read_session_meta(&self.dir)
            .map(|m| m.generation)
            .unwrap_or(self.generation);
        let generation_changed = meta_gen != self.generation && meta_gen > 0;
        if generation_changed {
            self.generation = meta_gen;
            self.handles.clear();
        }
        self.segments = scan_segments(&self.dir)?;
        self.sync_handles();
        Ok(RefreshStatus {
            generation_changed,
            generation: self.generation,
            min_retained_offset: self.min_retained_offset(),
            logical_len: self.logical_len(),
        })
    }

    fn sync_handles(&mut self) {
        let active_seqs: std::collections::HashSet<u64> =
            self.segments.iter().map(|s| s.seq).collect();
        self.handles.retain(|seq, _| active_seqs.contains(seq));
        for seg in &self.segments {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.handles.entry(seg.seq) {
                if let Ok(file) = File::open(&seg.path) {
                    entry.insert(file);
                }
            }
        }
    }

    pub fn read_range(&self, start: u64, end: u64) -> Vec<u8> {
        read_segments_range(&self.segments, Some(&self.handles), start, end)
    }
}

fn read_segments_range(
    segments: &[SegmentInfo],
    handles: Option<&HashMap<u64, File>>,
    start: u64,
    end: u64,
) -> Vec<u8> {
    let Some(first) = segments.first() else {
        return Vec::new();
    };
    let Some(last) = segments.last() else {
        return Vec::new();
    };
    let clamped_start = start.max(first.start);
    let clamped_end = end.min(last.end());
    if clamped_start >= clamped_end {
        return Vec::new();
    }
    let want = usize::try_from(clamped_end - clamped_start).unwrap_or(0);
    if want == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(want);
    let idx = segments.partition_point(|s| s.end() <= clamped_start);
    let mut pos = clamped_start;
    for seg in &segments[idx..] {
        if pos >= clamped_end || seg.start >= clamped_end {
            break;
        }
        let seg_start = pos.max(seg.start);
        let seg_end = clamped_end.min(seg.end());
        if seg_start >= seg_end {
            continue;
        }
        let to_read = (seg_end - seg_start) as usize;
        let rel = seg_start - seg.start;
        let mut chunk = vec![0u8; to_read];
        let read_res = if let Some(file) = handles.and_then(|h| h.get(&seg.seq)) {
            read_file_at(file, &mut chunk, rel)
        } else {
            File::open(&seg.path).and_then(|f| read_file_at(&f, &mut chunk, rel))
        };
        match read_res {
            Ok(n) => {
                chunk.truncate(n);
                out.extend_from_slice(&chunk);
                pos = seg_start + n as u64;
                if n < to_read {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolls_segments_and_caps_disk_usage() {
        let dir = tempfile::tempdir().unwrap();
        let retain = 2 * 1024 * 1024; // 2 MiB -> 512 KiB segments
        let mut writer =
            RollingSpoolWriter::open(dir.path().to_path_buf(), retain, true, false).unwrap();
        let line = format!("INFO payload {}\n", "x".repeat(900));
        for _ in 0..11_000 {
            writer.write_record(line.as_bytes()).unwrap();
        }
        // ~10 MB written; disk usage must stay <= retain + 1 segment.
        assert!(writer.logical_len() > 9 * 1024 * 1024);
        assert!(writer.min_retained_offset() > 0);
        assert!(
            writer.disk_bytes() <= retain + segment_cap_for(retain),
            "disk {} > cap {}",
            writer.disk_bytes(),
            retain + segment_cap_for(retain)
        );
        // Reader sees latest bytes and returns empty for evicted bytes.
        let reader = RollingSpoolReader::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(reader.logical_len(), writer.logical_len());
        assert!(reader.read_range(0, 100).is_empty());
        let tail = reader.read_range(
            reader.logical_len() - line.len() as u64,
            reader.logical_len(),
        );
        assert_eq!(tail, line.as_bytes());
    }
}
