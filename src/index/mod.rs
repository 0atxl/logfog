//! Sparse block-offset index with per-block facet storage and rolling eviction.
//!
//! Each event is a 32-byte packed record inside a block of up to 128 events:
//! `(timestamp delta, file-relative offset, length, line, template id, level)`.
//! Raw payloads are never copied. Facets and high-cardinality strings live on
//! their owning `Block`, so evicting old rolling-spool segments frees blocks,
//! facets, local strings, and correlation entries in bounded RAM while keeping
//! monotonic event IDs so evicted lookups report a clear `"evicted"` error.

use crate::parser::{ParsedEvent, RawGroup};
use crate::spool::{RollingSpoolReader, RollingSpoolWriter};
use crate::types::{is_correlation_key, FacetValue, Level};
use memmap2::Mmap;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

pub const BLOCK_LINES: usize = 128;
const MAX_GLOBAL_INTERN: usize = 16_384;
const MAX_FACET_KEYS: usize = (u16::MAX as usize) - 1;

/// On-disk-equivalent size of one sparse index record.
pub fn sparse_record_size() -> usize {
    std::mem::size_of::<Packed>()
}

const _: () = assert!(std::mem::size_of::<Packed>() == 32);

#[repr(C)]
#[derive(Clone, Copy)]
struct Packed {
    ts_delta_ns: i64,
    offset_delta: u32,
    byte_len: u32,
    line_delta: u32,
    template_id: u32,
    span_lines: u16,
    level: u8,
    /// Bit 0 set when `ts` came from the log line rather than ingest time.
    flags: u8,
}

#[derive(Clone, Copy)]
enum PackedVal {
    GlobalStr(u32),
    LocalStr(u32),
    Int(i64),
    Float(u64),
    Bool(bool),
}

/// Zero-allocation view of a stored facet value for query evaluation.
#[derive(Clone, Copy, Debug)]
pub enum FacetRef<'a> {
    Str(&'a str),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl<'a> FacetRef<'a> {
    pub fn as_f64(self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(i as f64),
            Self::Float(f) if f.is_finite() => Some(f),
            Self::Float(_) => None,
            Self::Str(s) => s.parse::<f64>().ok(),
            Self::Bool(_) => None,
        }
    }

    pub fn eq_token(self, expected: &str) -> bool {
        match self {
            Self::Str(s) => s == expected,
            Self::Int(i) => expected.parse::<i64>().ok() == Some(i) || i.to_string() == expected,
            Self::Float(f) => {
                expected
                    .parse::<f64>()
                    .ok()
                    .is_some_and(|n| (n - f).abs() < 1e-9)
                    || FacetValue::Float(f).display() == expected
            }
            Self::Bool(b) => expected.eq_ignore_ascii_case(if b { "true" } else { "false" }),
        }
    }
}

struct Block {
    file_id: u32,
    base_offset: u64,
    end_offset: u64,
    base_line: u32,
    base_ts_ns: i64,
    len: u16,
    evicted: bool,
    entries: Vec<Packed>,
    facet_keys: Vec<u16>,
    facet_vals: Vec<PackedVal>,
    /// `facet_ranges[slot]..facet_ranges[slot + 1]` in `facet_keys`/`facet_vals`.
    facet_ranges: Vec<u32>,
    /// High-cardinality strings owned by this block and freed on eviction.
    local_strings: Vec<String>,
}

impl Block {
    fn new(file_id: u32, base_offset: u64, base_line: u32, base_ts_ns: i64) -> Self {
        Self {
            file_id,
            base_offset,
            end_offset: base_offset,
            base_line,
            base_ts_ns,
            len: 0,
            evicted: false,
            entries: Vec::with_capacity(BLOCK_LINES.min(32)),
            facet_keys: Vec::new(),
            facet_vals: Vec::new(),
            facet_ranges: vec![0],
            local_strings: Vec::new(),
        }
    }

    fn push_facets(&mut self, pairs: &[(u16, PackedVal)]) {
        for &(k, v) in pairs {
            self.facet_keys.push(k);
            self.facet_vals.push(v);
        }
        self.facet_ranges.push(self.facet_keys.len() as u32);
    }

    fn push_local_str(&mut self, s: &str) -> u32 {
        let idx = self.local_strings.len() as u32;
        self.local_strings.push(s.to_string());
        idx
    }

    fn facet_range(&self, slot: usize) -> Option<(usize, usize)> {
        let start = *self.facet_ranges.get(slot)? as usize;
        let end = *self.facet_ranges.get(slot + 1)? as usize;
        Some((start, end))
    }

    fn clear_payload(&mut self) {
        self.evicted = true;
        self.entries = Vec::new();
        self.facet_keys = Vec::new();
        self.facet_vals = Vec::new();
        self.facet_ranges = Vec::new();
        self.local_strings = Vec::new();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Record {
    pub id: u32,
    pub file_id: u32,
    pub offset: u64,
    pub len: u32,
    pub line: u32,
    pub span_lines: u16,
    pub ts_ns: i64,
    /// True when `ts_ns` was parsed from the line. Otherwise it is inferred or arrival time.
    pub time_is_parsed: bool,
    pub level: Level,
    pub template_id: u32,
}

impl Record {
    /// 1-based monotonic sequence number across the engine (`id + 1`).
    pub fn seq(&self) -> u64 {
        u64::from(self.id) + 1
    }
}

pub struct Interner {
    values: Vec<String>,
    buckets: HashMap<u64, Vec<u32>>,
}

impl Interner {
    fn new() -> Self {
        Self {
            values: Vec::new(),
            buckets: HashMap::new(),
        }
    }

    fn hash_str(s: &str) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        s.hash(&mut hasher);
        hasher.finish()
    }

    pub fn get(&self, s: &str) -> Option<u32> {
        let hash = Self::hash_str(s);
        let ids = self.buckets.get(&hash)?;
        ids.iter()
            .find(|&&id| self.values[id as usize] == s)
            .copied()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn intern(&mut self, s: &str) -> u32 {
        let hash = Self::hash_str(s);
        if let Some(ids) = self.buckets.get(&hash) {
            for &id in ids {
                if self.values[id as usize] == s {
                    return id;
                }
            }
        }
        let id = self.values.len() as u32;
        self.values.push(s.to_string());
        self.buckets.entry(hash).or_default().push(id);
        id
    }

    pub fn resolve(&self, id: u32) -> &str {
        &self.values[id as usize]
    }
}

pub enum FileBytes {
    Map(Mmap),
    Buf(Vec<u8>),
    RollingWriter(RollingSpoolWriter),
    RollingReader(RollingSpoolReader),
}

impl FileBytes {
    pub fn open_rolling_writer(
        dir: PathBuf,
        retain_bytes: u64,
        fresh: bool,
        auto_cleanup: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self::RollingWriter(RollingSpoolWriter::open(
            dir,
            retain_bytes,
            fresh,
            auto_cleanup,
        )?))
    }

    pub fn open_rolling_reader(dir: PathBuf) -> anyhow::Result<Self> {
        Ok(Self::RollingReader(RollingSpoolReader::open(dir)?))
    }

    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Map(m) => m,
            Self::Buf(b) => b,
            Self::RollingWriter(_) | Self::RollingReader(_) => &[],
        }
    }

    pub fn len(&self) -> usize {
        self.byte_len() as usize
    }

    /// Logical total bytes written/seen (monotonic across rolling evictions).
    pub fn byte_len(&self) -> u64 {
        match self {
            Self::Map(m) => m.len() as u64,
            Self::Buf(b) => b.len() as u64,
            Self::RollingWriter(w) => w.logical_len(),
            Self::RollingReader(r) => r.logical_len(),
        }
    }

    /// Bytes currently retained in memory or on disk.
    pub fn retained_bytes(&self) -> u64 {
        match self {
            Self::Map(m) => m.len() as u64,
            Self::Buf(b) => b.len() as u64,
            Self::RollingWriter(w) => w.disk_bytes(),
            Self::RollingReader(r) => r.disk_bytes(),
        }
    }

    /// Lowest logical offset still available (bytes strictly below this were evicted).
    pub fn min_retained_offset(&self) -> u64 {
        match self {
            Self::Map(_) | Self::Buf(_) => 0,
            Self::RollingWriter(w) => w.min_retained_offset(),
            Self::RollingReader(r) => r.min_retained_offset(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }

    pub fn read_range(&self, start: u64, end: u64) -> Vec<u8> {
        let end = end.min(self.byte_len());
        if start >= end {
            return Vec::new();
        }
        match self {
            Self::Map(m) => m[start as usize..end as usize].to_vec(),
            Self::Buf(b) => b[start as usize..end as usize].to_vec(),
            Self::RollingWriter(w) => w.read_range(start, end),
            Self::RollingReader(r) => r.read_range(start, end),
        }
    }

    pub fn append(&mut self, extra: &[u8]) -> bool {
        if extra.is_empty() {
            return true;
        }
        match self {
            Self::Buf(buf) => {
                buf.extend_from_slice(extra);
                true
            }
            Self::RollingWriter(w) => w.write_record(extra).is_ok(),
            Self::Map(_) | Self::RollingReader(_) => false,
        }
    }

    pub fn extend_buf(&mut self, extra: &[u8]) -> bool {
        self.append(extra)
    }
}

pub struct IndexedFile {
    pub origin: crate::types::Origin,
    pub bytes: FileBytes,
    pub path: Option<PathBuf>,
    pub inode: Option<u64>,
    pub indexed_upto: u64,
    /// Next 1-based line number, counting every physical line already consumed.
    pub next_line: u32,
    /// Most recent timestamp observed in this file (for static-file timeless fallback).
    pub last_ts_ns: i64,
    /// Whether timeless lines from this source should be stamped with arrival time.
    pub live: bool,
    pub has_ansi: bool,
    /// Lowest logical offset still available on disk for this file.
    pub min_retained_offset: u64,
    /// Lowest logical offset when this file was first opened (non-zero if a rolling
    /// spool had already evicted segments before this process attached).
    pub initial_min_retained_offset: u64,
    /// Live (non-evicted) event IDs belonging to this file in offset order.
    pub events: VecDeque<u32>,
}

pub struct LogIndex {
    files: Vec<IndexedFile>,
    blocks: VecDeque<Block>,
    block_first: VecDeque<u32>,
    intern: Interner,
    key_ids: HashMap<String, u16>,
    key_names: Vec<String>,
    /// key id -> display value -> count. Capped per key.
    facet_counts: HashMap<u16, HashMap<String, u64>>,
    correlation: HashMap<String, Vec<u32>>,
    pub level_counts: [u64; 7],
    pub min_ts: i64,
    pub max_ts: i64,
    pub events_with_ts: u64,
    /// Monotonic total events ever appended (IDs are `0..count`, 1-based seqs `1..=count`).
    count: u32,
    /// Number of currently live (non-evicted) events.
    live_events: u32,
    /// Highest 1-based `seq` ever evicted by rolling spool rotation.
    evicted_max_seq: u64,
    /// High-watermark `seq` at the most recent session generation reset (`evict_all_for_file`).
    last_reset_seq: u64,
}

impl LogIndex {
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            blocks: VecDeque::new(),
            block_first: VecDeque::new(),
            intern: Interner::new(),
            key_ids: HashMap::new(),
            key_names: Vec::new(),
            facet_counts: HashMap::new(),
            correlation: HashMap::new(),
            level_counts: [0; 7],
            min_ts: 0,
            max_ts: 0,
            events_with_ts: 0,
            count: 0,
            live_events: 0,
            evicted_max_seq: 0,
            last_reset_seq: 0,
        }
    }

    pub fn add_file(&mut self, file: IndexedFile) -> u32 {
        let id = self.files.len() as u32;
        self.files.push(file);
        id
    }

    pub fn file(&self, id: u32) -> &IndexedFile {
        &self.files[id as usize]
    }

    pub fn file_mut(&mut self, id: u32) -> &mut IndexedFile {
        &mut self.files[id as usize]
    }

    pub fn files(&self) -> &[IndexedFile] {
        &self.files
    }

    pub fn len(&self) -> u32 {
        self.live_events
    }

    /// Monotonic total event IDs ever assigned (`0..event_count()`).
    pub fn event_count(&self) -> u32 {
        self.count
    }

    /// Highest 1-based `seq` assigned so far (`0` when empty).
    pub fn high_watermark_seq(&self) -> u64 {
        u64::from(self.count)
    }

    /// Highest 1-based `seq` evicted due to rolling spool rotation.
    pub fn evicted_max_seq(&self) -> u64 {
        self.evicted_max_seq
    }

    /// High-watermark `seq` recorded when a session generation reset occurred.
    pub fn last_reset_seq(&self) -> u64 {
        self.last_reset_seq
    }

    /// True if any attached source opened on an already-rolled spool (`min_retained_offset > 0`),
    /// meaning cross-process integer `seq` cursors cannot be mapped onto prior evicted bytes.
    pub fn has_pre_evicted_source(&self) -> bool {
        self.files.iter().any(|f| f.initial_min_retained_offset > 0)
    }

    pub fn live_count(&self) -> u32 {
        self.live_events
    }

    pub fn is_empty(&self) -> bool {
        self.live_events == 0
    }

    /// All currently live (non-evicted) event IDs in monotonic order.
    pub fn live_ids(&self) -> Vec<u32> {
        self.live_ids_after(0)
    }

    /// Currently live event IDs with 1-based `seq > min_seq_exclusive`, in monotonic order.
    pub fn live_ids_after(&self, min_seq_exclusive: u64) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.live_events as usize);
        for (block, &first) in self.blocks.iter().zip(self.block_first.iter()) {
            if block.evicted {
                continue;
            }
            let block_last_seq = u64::from(first).saturating_add(block.entries.len() as u64);
            if block_last_seq <= min_seq_exclusive {
                continue;
            }
            let min_off = self.files[block.file_id as usize].min_retained_offset;
            for (slot, p) in block.entries.iter().enumerate() {
                let id = first + slot as u32;
                if u64::from(id) < min_seq_exclusive {
                    continue;
                }
                if block.base_offset + u64::from(p.offset_delta) >= min_off {
                    out.push(id);
                }
            }
        }
        out
    }

    /// True if `id` existed previously but was evicted by rolling spool rotation.
    pub fn is_evicted(&self, id: u32) -> bool {
        if id >= self.count {
            return false;
        }
        let Some((bi, slot)) = self.locate_raw(id) else {
            return true;
        };
        let block = &self.blocks[bi];
        if block.evicted {
            return true;
        }
        let Some(p) = block.entries.get(slot) else {
            return true;
        };
        let offset = block.base_offset + u64::from(p.offset_delta);
        offset < self.files[block.file_id as usize].min_retained_offset
    }

    pub fn append(
        &mut self,
        file_id: u32,
        group: &RawGroup,
        parsed: &ParsedEvent,
        template_id: u32,
        fallback_ts_ns: i64,
    ) -> u32 {
        let parsed_ts = parsed.ts_ns;
        let ts = if parsed_ts > 0 {
            parsed_ts
        } else {
            fallback_ts_ns
        };
        let level = parsed.level;
        let id = self.count;
        self.push_packed(file_id, group, ts, level, template_id, parsed_ts > 0);
        let pairs = self.pack_facets_into_last_block(&parsed.facets);
        self.observe_facets(id, &parsed.facets);
        if let Some(block) = self.blocks.back_mut() {
            block.push_facets(&pairs);
        }
        let file = &mut self.files[file_id as usize];
        file.events.push_back(id);
        if ts > 0 {
            file.last_ts_ns = ts;
        }
        self.count = self.count.saturating_add(1);
        self.live_events = self.live_events.saturating_add(1);
        self.level_counts[level as usize] += 1;
        if ts > 0 {
            if self.min_ts == 0 || ts < self.min_ts {
                self.min_ts = ts;
            }
            if ts > self.max_ts {
                self.max_ts = ts;
            }
            self.events_with_ts += 1;
        }
        id
    }

    /// Record that unindexed bytes were evicted before this reader could consume them,
    /// invalidating any cursor at or before the current high-watermark.
    pub fn note_evicted_gap(&mut self) {
        self.last_reset_seq = self.last_reset_seq.max(u64::from(self.count));
    }

    /// Evict all blocks for `file_id` whose bytes fall completely before `min_offset`.
    pub fn evict_file_before(&mut self, file_id: u32, min_offset: u64) -> usize {
        if let Some(file) = self.files.get_mut(file_id as usize) {
            if min_offset <= file.min_retained_offset {
                return 0;
            }
            file.min_retained_offset = min_offset;
        } else {
            return 0;
        }
        let mut evicted_events = 0usize;
        let mut to_evict = Vec::new();
        for (bi, block) in self.blocks.iter().enumerate() {
            if !block.evicted && block.file_id == file_id && block.end_offset <= min_offset {
                to_evict.push(bi);
            }
        }
        for bi in to_evict {
            evicted_events += self.evict_block_at(bi);
        }
        self.prune_file_events_before(file_id, min_offset);
        self.pop_leading_evicted_blocks();
        evicted_events
    }

    /// Evict every indexed event belonging to `file_id` (used on session generation reset).
    pub fn evict_all_for_file(&mut self, file_id: u32) -> usize {
        self.last_reset_seq = self.last_reset_seq.max(u64::from(self.count));
        let mut evicted_events = 0usize;
        let mut to_evict = Vec::new();
        for (bi, block) in self.blocks.iter().enumerate() {
            if !block.evicted && block.file_id == file_id {
                to_evict.push(bi);
            }
        }
        for bi in to_evict {
            evicted_events += self.evict_block_at(bi);
        }
        if let Some(file) = self.files.get_mut(file_id as usize) {
            file.events.clear();
            file.min_retained_offset = 0;
            file.initial_min_retained_offset = 0;
        }
        self.pop_leading_evicted_blocks();
        evicted_events
    }

    fn evict_block_at(&mut self, bi: usize) -> usize {
        let first_id = self.block_first[bi];
        let count = self.blocks[bi].entries.len();
        let last_id = first_id.saturating_add(count as u32);
        if count > 0 {
            self.evicted_max_seq = self.evicted_max_seq.max(u64::from(last_id));
        }
        // Prune correlation entries owned by this block before freeing its facets/strings.
        let mut corr_vals: Vec<String> = Vec::new();
        {
            let block = &self.blocks[bi];
            for p in &block.entries {
                let lv = p.level as usize;
                if lv < self.level_counts.len() {
                    self.level_counts[lv] = self.level_counts[lv].saturating_sub(1);
                }
            }
            for (&kid, &val) in block.facet_keys.iter().zip(block.facet_vals.iter()) {
                if let Some(kname) = self.key_name(kid) {
                    if is_correlation_key(kname) {
                        let s = self.resolve_val_display(block, val);
                        if !s.is_empty() && s != "null" {
                            corr_vals.push(s);
                        }
                    }
                }
            }
        }
        for key in corr_vals {
            if let Some(ids) = self.correlation.get_mut(&key) {
                ids.retain(|&id| id < first_id || id >= last_id);
                if ids.is_empty() {
                    self.correlation.remove(&key);
                }
            }
        }
        self.blocks[bi].clear_payload();
        self.live_events = self.live_events.saturating_sub(count as u32);
        count
    }

    fn prune_file_events_before(&mut self, file_id: u32, min_offset: u64) {
        while let Some(&front_id) = self.files[file_id as usize].events.front() {
            let drop_it = match self.record(front_id) {
                None => true,
                Some(rec) => rec.offset.saturating_add(u64::from(rec.len)) <= min_offset,
            };
            if drop_it {
                self.files[file_id as usize].events.pop_front();
                self.evicted_max_seq = self.evicted_max_seq.max(u64::from(front_id) + 1);
            } else {
                break;
            }
        }
    }

    fn pop_leading_evicted_blocks(&mut self) {
        while self.blocks.front().is_some_and(|b| b.evicted) {
            self.blocks.pop_front();
            self.block_first.pop_front();
        }
    }

    /// Record how far ingest has committed without rescanning earlier bytes.
    pub fn set_indexed(&mut self, file_id: u32, indexed_upto: u64, next_line: u32) {
        let file = &mut self.files[file_id as usize];
        file.indexed_upto = indexed_upto;
        file.next_line = next_line.max(1);
    }

    fn push_packed(
        &mut self,
        file_id: u32,
        group: &RawGroup,
        ts_ns: i64,
        level: Level,
        template_id: u32,
        parsed_time: bool,
    ) {
        let offset = group.offset;
        let line = group.line;
        let need_new = match self.blocks.back() {
            None => true,
            Some(b) => {
                b.evicted
                    || b.file_id != file_id
                    || b.entries.len() >= BLOCK_LINES
                    || offset < b.base_offset
                    || offset - b.base_offset > u32::MAX as u64
                    || line < b.base_line
            }
        };
        if need_new {
            self.block_first.push_back(self.count);
            self.blocks
                .push_back(Block::new(file_id, offset, line, ts_ns));
        }
        let block = self.blocks.back_mut().expect("block");
        let packed = Packed {
            ts_delta_ns: ts_ns.saturating_sub(block.base_ts_ns),
            offset_delta: (offset - block.base_offset) as u32,
            byte_len: group.len,
            line_delta: line.saturating_sub(block.base_line),
            template_id,
            span_lines: group.span_lines.max(1),
            level: level as u8,
            flags: u8::from(parsed_time),
        };
        block.entries.push(packed);
        block.len = block.entries.len() as u16;
        let end_off = offset.saturating_add(u64::from(group.len));
        if end_off > block.end_offset {
            block.end_offset = end_off;
        }
    }

    fn pack_facets_into_last_block(
        &mut self,
        facets: &[(String, FacetValue)],
    ) -> Vec<(u16, PackedVal)> {
        let mut out = Vec::with_capacity(facets.len());
        for (k, v) in facets {
            let Some(kid) = self.key_id(k) else {
                continue;
            };
            let pv = match v {
                FacetValue::Str(s) => {
                    if !is_correlation_key(k)
                        && (self.intern.get(s).is_some() || self.intern.len() < MAX_GLOBAL_INTERN)
                    {
                        PackedVal::GlobalStr(self.intern.intern(s))
                    } else {
                        let local_id = self.blocks.back_mut().expect("block").push_local_str(s);
                        PackedVal::LocalStr(local_id)
                    }
                }
                FacetValue::Int(i) => PackedVal::Int(*i),
                FacetValue::Float(f) => PackedVal::Float(f.to_bits()),
                FacetValue::Bool(b) => PackedVal::Bool(*b),
            };
            out.push((kid, pv));
        }
        out
    }

    fn key_id(&mut self, key: &str) -> Option<u16> {
        if let Some(&id) = self.key_ids.get(key) {
            return Some(id);
        }
        if self.key_names.len() >= MAX_FACET_KEYS {
            return None;
        }
        let id = self.key_names.len() as u16;
        self.key_names.push(key.to_string());
        self.key_ids.insert(key.to_string(), id);
        Some(id)
    }

    fn key_name(&self, id: u16) -> Option<&str> {
        self.key_names.get(id as usize).map(String::as_str)
    }

    fn observe_facets(&mut self, event_id: u32, facets: &[(String, FacetValue)]) {
        for (k, v) in facets {
            if is_correlation_key(k) {
                let display = v.display();
                if !display.is_empty() && display != "null" {
                    self.correlation.entry(display).or_default().push(event_id);
                }
            }
            let Some(&kid) = self.key_ids.get(k) else {
                continue;
            };
            let display = v.display();
            let bucket = self.facet_counts.entry(kid).or_default();
            if let Some(n) = bucket.get_mut(&display) {
                *n += 1;
            } else if bucket.len() < 200 {
                bucket.insert(display, 1);
            }
        }
    }

    pub fn record(&self, id: u32) -> Option<Record> {
        let (bi, slot) = self.locate_raw(id)?;
        let block = &self.blocks[bi];
        if block.evicted {
            return None;
        }
        let p = block.entries.get(slot)?;
        let offset = block.base_offset + u64::from(p.offset_delta);
        if offset < self.files[block.file_id as usize].min_retained_offset {
            return None;
        }
        Some(Record {
            id,
            file_id: block.file_id,
            offset,
            len: p.byte_len,
            line: block.base_line + p.line_delta,
            span_lines: p.span_lines,
            ts_ns: block.base_ts_ns.saturating_add(p.ts_delta_ns),
            time_is_parsed: p.flags & 1 == 1,
            level: level_from_u8(p.level),
            template_id: p.template_id,
        })
    }

    fn locate_raw(&self, id: u32) -> Option<(usize, usize)> {
        if self.block_first.is_empty() || id >= self.count {
            return None;
        }
        let bi = self.block_first.partition_point(|start| *start <= id);
        let bi = bi.checked_sub(1)?;
        let slot = (id - self.block_first[bi]) as usize;
        if slot < self.blocks[bi].len as usize {
            Some((bi, slot))
        } else {
            None
        }
    }

    pub fn raw_bytes(&self, id: u32) -> Option<Vec<u8>> {
        let rec = self.record(id)?;
        let file = self.files.get(rec.file_id as usize)?;
        if rec.offset < file.min_retained_offset {
            return None;
        }
        let end = rec.offset.saturating_add(u64::from(rec.len));
        let got = file.bytes.read_range(rec.offset, end);
        if got.is_empty() && rec.len > 0 {
            None
        } else {
            Some(got)
        }
    }

    fn resolve_val_ref<'a>(&'a self, block: &'a Block, val: PackedVal) -> FacetRef<'a> {
        match val {
            PackedVal::GlobalStr(sid) => FacetRef::Str(self.intern.resolve(sid)),
            PackedVal::LocalStr(lid) => FacetRef::Str(&block.local_strings[lid as usize]),
            PackedVal::Int(n) => FacetRef::Int(n),
            PackedVal::Float(bits) => FacetRef::Float(f64::from_bits(bits)),
            PackedVal::Bool(b) => FacetRef::Bool(b),
        }
    }

    fn resolve_val_display(&self, block: &Block, val: PackedVal) -> String {
        match val {
            PackedVal::GlobalStr(sid) => self.intern.resolve(sid).to_string(),
            PackedVal::LocalStr(lid) => block.local_strings[lid as usize].clone(),
            PackedVal::Int(n) => n.to_string(),
            PackedVal::Float(bits) => FacetValue::Float(f64::from_bits(bits)).display(),
            PackedVal::Bool(b) => if b { "true" } else { "false" }.to_string(),
        }
    }

    pub fn facets_of(&self, id: u32) -> Vec<(String, FacetValue)> {
        let Some((bi, slot)) = self.locate_raw(id) else {
            return Vec::new();
        };
        let block = &self.blocks[bi];
        if block.evicted {
            return Vec::new();
        }
        let Some((start, end)) = block.facet_range(slot) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(end - start);
        for i in start..end {
            let key = self.key_name(block.facet_keys[i]).unwrap_or("").to_string();
            let value = match block.facet_vals[i] {
                PackedVal::GlobalStr(sid) => FacetValue::Str(self.intern.resolve(sid).to_string()),
                PackedVal::LocalStr(lid) => {
                    FacetValue::Str(block.local_strings[lid as usize].clone())
                }
                PackedVal::Int(n) => FacetValue::Int(n),
                PackedVal::Float(bits) => FacetValue::Float(f64::from_bits(bits)),
                PackedVal::Bool(b) => FacetValue::Bool(b),
            };
            out.push((key, value));
        }
        out
    }

    pub fn facet_match_ref(&self, id: u32, key: &str, test: impl Fn(FacetRef<'_>) -> bool) -> bool {
        let Some(&kid) = self.key_ids.get(key) else {
            return false;
        };
        let Some((bi, slot)) = self.locate_raw(id) else {
            return false;
        };
        let block = &self.blocks[bi];
        if block.evicted {
            return false;
        }
        let Some((start, end)) = block.facet_range(slot) else {
            return false;
        };
        for i in start..end {
            if block.facet_keys[i] != kid {
                continue;
            }
            if test(self.resolve_val_ref(block, block.facet_vals[i])) {
                return true;
            }
        }
        false
    }

    pub fn correlation(&self, id: &str) -> &[u32] {
        self.correlation.get(id).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn find_by_offset(&self, file_id: u32, offset: u64) -> Option<u32> {
        let events = &self.files.get(file_id as usize)?.events;
        let idx = events.partition_point(|&id| {
            self.record(id)
                .map(|r| r.offset + u64::from(r.len) <= offset)
                .unwrap_or(true)
        });
        let id = *events.get(idx)?;
        let rec = self.record(id)?;
        if offset >= rec.offset && offset < rec.offset + u64::from(rec.len) {
            Some(id)
        } else if idx > 0 {
            let prev = events[idx - 1];
            let rec = self.record(prev)?;
            if offset >= rec.offset && offset < rec.offset + u64::from(rec.len) {
                Some(prev)
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn find_by_line(&self, file_id: u32, line: u32) -> Option<u32> {
        let events = &self.files.get(file_id as usize)?.events;
        let idx = events.partition_point(|&id| {
            self.record(id)
                .map(|r| r.line.saturating_add(u32::from(r.span_lines.max(1))) <= line)
                .unwrap_or(true)
        });
        let id = *events.get(idx)?;
        let rec = self.record(id)?;
        let end = rec.line.saturating_add(u32::from(rec.span_lines.max(1)));
        if line >= rec.line && line < end {
            Some(id)
        } else {
            None
        }
    }

    pub fn global_facets(&self, limit: usize) -> Vec<(String, Vec<(String, u64)>)> {
        let mut keys: Vec<(u16, String)> = self
            .key_names
            .iter()
            .enumerate()
            .map(|(id, k)| (id as u16, k.clone()))
            .collect();
        keys.sort_by(|a, b| facet_rank(&a.1).cmp(&facet_rank(&b.1)).then(a.1.cmp(&b.1)));
        let mut out = Vec::new();
        for (id, name) in keys {
            if name == "format_detail" || name == "stack" {
                continue;
            }
            let Some(map) = self.facet_counts.get(&id) else {
                continue;
            };
            let mut vals: Vec<(String, u64)> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
            vals.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            vals.truncate(limit);
            if !vals.is_empty() {
                out.push((name, vals));
            }
        }
        out
    }

    pub fn sparse_index_bytes(&self) -> u64 {
        self.blocks
            .iter()
            .map(|b| b.entries.len() as u64 * std::mem::size_of::<Packed>() as u64)
            .sum()
    }

    pub fn payload_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes.retained_bytes()).sum()
    }
}

impl Default for LogIndex {
    fn default() -> Self {
        Self::new()
    }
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

pub(crate) fn read_file_at(
    file: &std::fs::File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<usize> {
    let mut total = 0;
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = {
            use std::os::unix::fs::FileExt;
            file.read_at(buf, offset)?
        };
        #[cfg(windows)]
        let n = {
            use std::os::windows::fs::FileExt;
            file.seek_read(buf, offset)?
        };
        #[cfg(not(any(unix, windows)))]
        let n = {
            use std::io::{Read, Seek, SeekFrom};
            let mut handle = file.try_clone()?;
            handle.seek(SeekFrom::Start(offset))?;
            handle.read(buf)?
        };
        if n == 0 {
            break;
        }
        total += n;
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(total)
}
