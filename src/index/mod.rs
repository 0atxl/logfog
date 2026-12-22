//! Sparse block-offset index with compact per-block facet storage and rolling eviction.
//!
//! Open blocks store 32-byte `Packed` records. When a block reaches `BLOCK_LINES`
//! (128 events), it seals into 16-byte lossless `Packed16` records (falling back
//! to 32-byte `Wide` boxed slices if any delta or length overflows), compacts
//! facet values into 4-byte tagged `PackedVal`s with `u8` key IDs and a flat
//! per-block string arena, and elides default origin facets (`source`, `host`,
//! `service`) using per-event flag bits. Raw payloads are never copied.

mod compact;
pub mod posting;
pub mod sketch;

use crate::index::compact::{
    format_event_ts_utc, hash_str64, BlockEntries, CorrelationMap, DecodedVal, FacetStorage,
    Packed, PackedVal, FLAG_ELIDED_HOST, FLAG_ELIDED_SERVICE, FLAG_ELIDED_SOURCE, FLAG_TIME_PARSED,
};
use crate::index::posting::{BlockBitmap, FacetKeyVal, PostingIndex};
use crate::index::sketch::SpaceSaving;
use crate::parser::{ParsedEvent, RawGroup};
use crate::spool::{RollingSpoolReader, RollingSpoolWriter};
use crate::types::{is_correlation_key, FacetValue, Level};
use memmap2::Mmap;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

pub const BLOCK_LINES: usize = 128;
const MAX_GLOBAL_INTERN: usize = 16_384;
const MAX_FACET_KEYS: usize = (u16::MAX as usize) - 1;

/// On-disk-equivalent size of one wide sparse index record (32 bytes; sealed full
/// blocks compact to 16 bytes when lossless deltas fit).
pub fn sparse_record_size() -> usize {
    std::mem::size_of::<Packed>()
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

    pub fn to_owned_value(self) -> FacetValue {
        match self {
            Self::Str(s) => FacetValue::Str(s.to_string()),
            Self::Int(n) => FacetValue::Int(n),
            Self::Float(f) => FacetValue::Float(f),
            Self::Bool(b) => FacetValue::Bool(b),
        }
    }
}

pub(crate) const OVERRIDE_SOURCE: u8 = 1 << 0;
pub(crate) const OVERRIDE_HOST: u8 = 1 << 1;
pub(crate) const OVERRIDE_SERVICE: u8 = 1 << 2;

struct Block {
    file_id: u32,
    base_offset: u64,
    end_offset: u64,
    base_line: u32,
    end_line: u32,
    base_ts_ns: i64,
    min_ts_ns: i64,
    max_ts_ns: i64,
    /// Counts of timed (`ts_ns > 0`) events per histogram band `[info, warn, error]`.
    timed_band_counts: [u16; 3],
    all_have_ts: bool,
    len: u16,
    evicted: bool,
    entries: BlockEntries,
    facets: FacetStorage,
}

impl Block {
    fn new(file_id: u32, base_offset: u64, base_line: u32, base_ts_ns: i64) -> Self {
        Self {
            file_id,
            base_offset,
            end_offset: base_offset,
            base_line,
            end_line: base_line,
            base_ts_ns,
            min_ts_ns: 0,
            max_ts_ns: 0,
            timed_band_counts: [0; 3],
            all_have_ts: true,
            len: 0,
            evicted: false,
            entries: BlockEntries::new_open(BLOCK_LINES.min(32)),
            facets: FacetStorage::new_open(),
        }
    }

    #[inline]
    fn full_mask(&self) -> u128 {
        if self.len as usize >= BLOCK_LINES {
            u128::MAX
        } else if self.len == 0 {
            0
        } else {
            (1u128 << self.len) - 1
        }
    }

    #[inline]
    fn overlaps_time(&self, lo: Option<i64>, hi: Option<i64>) -> bool {
        if lo.is_none() && hi.is_none() {
            return true;
        }
        if self.max_ts_ns <= 0 {
            return false;
        }
        if lo.is_some_and(|l| self.max_ts_ns < l) {
            return false;
        }
        if hi.is_some_and(|h| self.min_ts_ns > h) {
            return false;
        }
        true
    }

    #[inline]
    fn contained_in_time(&self, lo: Option<i64>, hi: Option<i64>) -> bool {
        if lo.is_none() && hi.is_none() {
            return true;
        }
        self.all_have_ts
            && self.min_ts_ns > 0
            && lo.is_none_or(|l| self.min_ts_ns >= l)
            && hi.is_none_or(|h| self.max_ts_ns <= h)
    }

    fn seal(&mut self) {
        self.entries.seal();
        self.facets.seal(self.base_ts_ns, &self.entries);
    }

    fn clear_payload(&mut self) {
        self.evicted = true;
        self.entries.clear();
        self.facets.clear();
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

    pub fn get(&self, s: &str) -> Option<u32> {
        let hash = hash_str64(s);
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
        self.intern_capped(s, usize::MAX).expect("uncapped intern")
    }

    pub fn intern_capped(&mut self, s: &str, cap: usize) -> Option<u32> {
        let hash = hash_str64(s);
        if let Some(ids) = self.buckets.get(&hash) {
            for &id in ids {
                if self.values[id as usize] == s {
                    return Some(id);
                }
            }
        }
        if self.values.len() >= cap {
            return None;
        }
        let id = self.values.len() as u32;
        self.values.push(s.to_string());
        self.buckets.entry(hash).or_default().push(id);
        Some(id)
    }

    pub fn resolve(&self, id: u32) -> &str {
        &self.values[id as usize]
    }
}

pub struct DiskFile {
    file: std::fs::File,
    len: u64,
}

impl DiskFile {
    pub fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn set_len(&mut self, len: u64) {
        self.len = len;
    }

    pub fn read_range(&self, start: u64, end: u64) -> Vec<u8> {
        let end = end.min(self.len);
        if start >= end {
            return Vec::new();
        }
        let Ok(want) = usize::try_from(end - start) else {
            return Vec::new();
        };
        let mut buf = vec![0u8; want];
        match read_file_at(&self.file, &mut buf, start) {
            Ok(n) => {
                buf.truncate(n);
                buf
            }
            Err(_) => Vec::new(),
        }
    }
}

pub enum FileBytes {
    Map(Mmap),
    Buf(Vec<u8>),
    /// Read-only handle to a live followed on-disk file; reads via `pread`/seek
    /// without copying the file into RAM or mapping growing pages.
    DiskFile(DiskFile),
    RollingWriter(RollingSpoolWriter),
    RollingReader(RollingSpoolReader),
}

impl FileBytes {
    pub fn open_disk(path: &std::path::Path) -> anyhow::Result<Self> {
        Ok(Self::DiskFile(DiskFile::open(path)?))
    }

    pub fn set_disk_len(&mut self, len: u64) -> bool {
        match self {
            Self::DiskFile(d) => {
                d.set_len(len);
                true
            }
            _ => false,
        }
    }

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
            Self::DiskFile(_) | Self::RollingWriter(_) | Self::RollingReader(_) => &[],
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
            Self::DiskFile(d) => d.len(),
            Self::RollingWriter(w) => w.logical_len(),
            Self::RollingReader(r) => r.logical_len(),
        }
    }

    /// Bytes currently retained in memory or on disk.
    pub fn retained_bytes(&self) -> u64 {
        match self {
            Self::Map(m) => m.len() as u64,
            Self::Buf(b) => b.len() as u64,
            Self::DiskFile(d) => d.len(),
            Self::RollingWriter(w) => w.disk_bytes(),
            Self::RollingReader(r) => r.disk_bytes(),
        }
    }

    /// Lowest logical offset still available (bytes strictly below this were evicted).
    pub fn min_retained_offset(&self) -> u64 {
        match self {
            Self::Map(_) | Self::Buf(_) | Self::DiskFile(_) => 0,
            Self::RollingWriter(w) => w.min_retained_offset(),
            Self::RollingReader(r) => r.min_retained_offset(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }

    /// Zero-copy slice borrow for `Map`/`Buf` sources; allocates only for on-disk files/spools.
    pub fn slice_range(&self, start: u64, end: u64) -> Cow<'_, [u8]> {
        let end = end.min(self.byte_len());
        if start >= end {
            return Cow::Borrowed(&[]);
        }
        match self {
            Self::Map(m) => Cow::Borrowed(&m[start as usize..end as usize]),
            Self::Buf(b) => Cow::Borrowed(&b[start as usize..end as usize]),
            Self::DiskFile(d) => Cow::Owned(d.read_range(start, end)),
            Self::RollingWriter(w) => Cow::Owned(w.read_range(start, end)),
            Self::RollingReader(r) => Cow::Owned(r.read_range(start, end)),
        }
    }

    pub fn read_range(&self, start: u64, end: u64) -> Vec<u8> {
        self.slice_range(start, end).into_owned()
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
            Self::Map(_) | Self::DiskFile(_) | Self::RollingReader(_) => false,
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
    /// Bitmask of `OVERRIDE_*` flags indicating whether any event in this file overrode
    /// its default `source`, `host`, or `service` origin facet.
    pub origin_overrides: u8,
    /// Monotonic block sequence IDs owned by this file in offset/line order.
    pub block_seqs: VecDeque<u64>,
}

pub struct LogIndex {
    files: Vec<IndexedFile>,
    blocks: VecDeque<Block>,
    block_first: VecDeque<u32>,
    /// Monotonic sequence ID of `blocks[0]` (incremented on leading block eviction).
    block_seq_base: u64,
    /// Next monotonic block sequence ID to assign.
    next_block_seq: u64,
    intern: Interner,
    key_ids: HashMap<String, u16>,
    key_names: Vec<String>,
    /// key id -> Space-Saving heavy-hitter sketch (`k = 256`).
    facet_counts: HashMap<u16, SpaceSaving>,
    correlation: CorrelationMap,
    pub(crate) postings: PostingIndex,
    /// True while every appended event is non-decreasing in `(ts_ns <= 0, ts_ns, file_id, offset)`.
    ts_monotonic: bool,
    last_order_key: Option<(bool, i64, u32, u64)>,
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
            block_seq_base: 0,
            next_block_seq: 0,
            intern: Interner::new(),
            key_ids: HashMap::new(),
            key_names: Vec::new(),
            facet_counts: HashMap::new(),
            correlation: CorrelationMap::new(),
            postings: PostingIndex::new(),
            ts_monotonic: true,
            last_order_key: None,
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

    /// True if any loaded source is live (`stdin`, `run`/`--attach`, or `--follow`),
    /// meaning relative time queries (`since:`, `until:`, etc.) anchor to wall-clock time.
    pub fn has_live_source(&self) -> bool {
        self.files.iter().any(|f| f.live)
    }

    pub fn live_count(&self) -> u32 {
        self.live_events
    }

    pub fn is_empty(&self) -> bool {
        self.live_events == 0
    }

    fn block_by_seq(&self, seq: u64) -> Option<(usize, &Block)> {
        let bi = usize::try_from(seq.checked_sub(self.block_seq_base)?).ok()?;
        self.blocks.get(bi).map(|b| (bi, b))
    }

    /// All currently live (non-evicted) event IDs belonging to one file.
    pub fn file_event_ids(&self, file_id: u32) -> Vec<u32> {
        let Some(file) = self.files.get(file_id as usize) else {
            return Vec::new();
        };
        let min_off = file.min_retained_offset;
        let mut out = Vec::new();
        for &bseq in &file.block_seqs {
            let Some((bi, block)) = self.block_by_seq(bseq) else {
                continue;
            };
            if block.evicted {
                continue;
            }
            let first = self.block_first[bi];
            for slot in 0..block.entries.len() {
                if let Some(off_delta) = block.entries.offset_delta(slot) {
                    if block.base_offset + u64::from(off_delta) >= min_off {
                        out.push(first + slot as u32);
                    }
                }
            }
        }
        out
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
            let n = block.entries.len();
            let block_last_seq = u64::from(first).saturating_add(n as u64);
            if block_last_seq <= min_seq_exclusive {
                continue;
            }
            let min_off = self.files[block.file_id as usize].min_retained_offset;
            let skip_off_check = block.base_offset >= min_off;
            for slot in 0..n {
                let id = first + slot as u32;
                if u64::from(id) < min_seq_exclusive {
                    continue;
                }
                if skip_off_check
                    || block
                        .entries
                        .offset_delta(slot)
                        .is_some_and(|d| block.base_offset + u64::from(d) >= min_off)
                {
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
        let Some(off_delta) = block.entries.offset_delta(slot) else {
            return true;
        };
        let offset = block.base_offset + u64::from(off_delta);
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

        let elided_flags = {
            let origin = &self.files[file_id as usize].origin;
            let mut flags = 0u8;
            for (k, v) in &parsed.facets {
                if let FacetValue::Str(s) = v {
                    if k == "source" && s == &origin.name {
                        flags |= FLAG_ELIDED_SOURCE;
                    } else if k == "host" && s == &origin.host {
                        flags |= FLAG_ELIDED_HOST;
                    } else if k == "service" && !origin.service.is_empty() && s == &origin.service {
                        flags |= FLAG_ELIDED_SERVICE;
                    }
                }
            }
            flags
        };

        let flags = if parsed_ts > 0 { FLAG_TIME_PARSED } else { 0 } | elided_flags;
        let (block_seq, slot) = self.push_packed(file_id, group, ts, level, template_id, flags);
        let packed_facets = self.pack_facets_into_last_block(file_id, &parsed.facets, elided_flags);
        let pairs: Vec<(u16, PackedVal)> =
            packed_facets.iter().map(|&(k, pv, _, _)| (k, pv)).collect();
        self.observe_facets(id, &parsed.facets);
        self.postings
            .record_event(block_seq as u32, slot, level, template_id);
        for &(_, _, posting_kid, fkv) in &packed_facets {
            if let Some(kid) = posting_kid {
                self.postings.record_facet(kid, fkv, block_seq as u32, slot);
            }
        }
        if let Some(block) = self.blocks.back_mut() {
            block.facets.push_event_facets(&pairs);
            if block.len as usize >= BLOCK_LINES {
                block.seal();
            }
        }
        let order_key = (ts <= 0, ts, file_id, group.offset);
        if let Some(prev) = self.last_order_key {
            if order_key < prev {
                self.ts_monotonic = false;
            }
        }
        self.last_order_key = Some(order_key);
        let file = &mut self.files[file_id as usize];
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
        self.prune_file_blocks_before(file_id, min_offset);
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
            file.block_seqs.clear();
            file.min_retained_offset = 0;
            file.initial_min_retained_offset = 0;
            file.origin_overrides = 0;
        }
        self.pop_leading_evicted_blocks();
        if self.live_events == 0 {
            self.ts_monotonic = true;
            self.last_order_key = None;
            self.postings.prune_all_before(self.next_block_seq as u32);
        }
        evicted_events
    }

    fn evict_block_at(&mut self, bi: usize) -> usize {
        let first_id = self.block_first[bi];
        let count = self.blocks[bi].entries.len();
        let last_id = first_id.saturating_add(count as u32);
        if count > 0 {
            self.evicted_max_seq = self.evicted_max_seq.max(u64::from(last_id));
        }
        let mut corr_hashes: Vec<u64> = Vec::new();
        let mut dec_facets: Vec<(u16, String)> = Vec::new();
        let mut elided_source_count = 0u64;
        let mut elided_host_count = 0u64;
        let mut elided_service_count = 0u64;
        let block_file_id = self.blocks[bi].file_id;
        let evicted_bseq = self.block_seq_base.saturating_add(bi as u64);
        {
            let block = &self.blocks[bi];
            for slot in 0..count {
                if let Some(lv) = block.entries.level_at(slot) {
                    let lv_idx = lv as usize;
                    if lv_idx < self.level_counts.len() {
                        self.level_counts[lv_idx] = self.level_counts[lv_idx].saturating_sub(1);
                    }
                }
                let flags = block.entries.flags_at(slot).unwrap_or(0);
                if flags & FLAG_ELIDED_SOURCE != 0 {
                    elided_source_count += 1;
                }
                if flags & FLAG_ELIDED_HOST != 0 {
                    elided_host_count += 1;
                }
                if flags & FLAG_ELIDED_SERVICE != 0 {
                    elided_service_count += 1;
                }
            }
            block
                .facets
                .visit_all_pairs(block.base_ts_ns, &block.entries, |kid, decoded| {
                    let s = self.resolve_decoded_display(block, decoded);
                    if let Some(kname) = self.key_name(kid) {
                        if is_correlation_key(kname) && !s.is_empty() && s != "null" {
                            corr_hashes.push(hash_str64(&s));
                        }
                    }
                    dec_facets.push((kid, s));
                });
        }
        for (kid, s) in dec_facets {
            if let Some(sketch) = self.facet_counts.get_mut(&kid) {
                sketch.decrement_str(&s);
            }
        }
        if elided_source_count > 0 {
            if let Some(&kid) = self.key_ids.get("source") {
                let name = self.files[block_file_id as usize].origin.name.clone();
                if let Some(sketch) = self.facet_counts.get_mut(&kid) {
                    for _ in 0..elided_source_count {
                        sketch.decrement_str(&name);
                    }
                }
            }
        }
        if elided_host_count > 0 {
            if let Some(&kid) = self.key_ids.get("host") {
                let host = self.files[block_file_id as usize].origin.host.clone();
                if let Some(sketch) = self.facet_counts.get_mut(&kid) {
                    for _ in 0..elided_host_count {
                        sketch.decrement_str(&host);
                    }
                }
            }
        }
        if elided_service_count > 0 {
            if let Some(&kid) = self.key_ids.get("service") {
                let svc = self.files[block_file_id as usize].origin.service.clone();
                if let Some(sketch) = self.facet_counts.get_mut(&kid) {
                    for _ in 0..elided_service_count {
                        sketch.decrement_str(&svc);
                    }
                }
            }
        }
        for h in corr_hashes {
            self.correlation.prune_hash_range(h, first_id, last_id);
        }
        self.blocks[bi].clear_payload();
        self.live_events = self.live_events.saturating_sub(count as u32);
        self.postings
            .evict_block(evicted_bseq as u32, self.block_seq_base as u32);
        count
    }

    fn prune_file_blocks_before(&mut self, file_id: u32, min_offset: u64) {
        while let Some(&front_seq) = self.files[file_id as usize].block_seqs.front() {
            let drop_block = match self.block_by_seq(front_seq) {
                None => true,
                Some((_, b)) => b.evicted || b.end_offset <= min_offset,
            };
            if drop_block {
                self.files[file_id as usize].block_seqs.pop_front();
                continue;
            }
            // Account for any straddling events inside the front partial block whose bytes
            // fell below `min_offset`.
            if let Some((bi, block)) = self.block_by_seq(front_seq) {
                let first = self.block_first[bi];
                let mut max_evicted = self.evicted_max_seq;
                for slot in 0..block.entries.len() {
                    if let Some(u) = block.entries.get(slot) {
                        let end = block
                            .base_offset
                            .saturating_add(u64::from(u.offset_delta))
                            .saturating_add(u64::from(u.byte_len));
                        if end <= min_offset {
                            max_evicted = max_evicted.max(u64::from(first + slot as u32) + 1);
                        } else {
                            break;
                        }
                    }
                }
                self.evicted_max_seq = max_evicted;
            }
            break;
        }
    }

    fn pop_leading_evicted_blocks(&mut self) {
        while self.blocks.front().is_some_and(|b| b.evicted) {
            self.blocks.pop_front();
            self.block_first.pop_front();
            self.block_seq_base = self.block_seq_base.saturating_add(1);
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
        flags: u8,
    ) -> (u64, usize) {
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
            let bseq = self.next_block_seq;
            self.next_block_seq = self.next_block_seq.saturating_add(1);
            self.block_first.push_back(self.count);
            self.blocks
                .push_back(Block::new(file_id, offset, line, ts_ns));
            self.files[file_id as usize].block_seqs.push_back(bseq);
        }
        let block_seq = self.next_block_seq.saturating_sub(1);
        let block = self.blocks.back_mut().expect("block");
        let slot = block.entries.len();
        let span = group.span_lines.max(1);
        let packed = Packed {
            ts_delta_ns: ts_ns.saturating_sub(block.base_ts_ns),
            offset_delta: (offset - block.base_offset) as u32,
            byte_len: group.len,
            line_delta: line.saturating_sub(block.base_line),
            template_id,
            span_lines: span,
            level: level as u8,
            flags,
        };
        block.entries.push(packed);
        block.len = block.entries.len() as u16;
        if ts_ns > 0 {
            if block.min_ts_ns == 0 || ts_ns < block.min_ts_ns {
                block.min_ts_ns = ts_ns;
            }
            if ts_ns > block.max_ts_ns {
                block.max_ts_ns = ts_ns;
            }
            let band = match level {
                Level::Warn => 1,
                Level::Error | Level::Fatal => 2,
                _ => 0,
            };
            block.timed_band_counts[band] = block.timed_band_counts[band].saturating_add(1);
        } else {
            block.all_have_ts = false;
        }
        let end_off = offset.saturating_add(u64::from(group.len));
        if end_off > block.end_offset {
            block.end_offset = end_off;
        }
        let end_line = line.saturating_add(u32::from(span));
        if end_line > block.end_line {
            block.end_line = end_line;
        }
        (block_seq, slot)
    }

    fn pack_facets_into_last_block(
        &mut self,
        file_id: u32,
        facets: &[(String, FacetValue)],
        elided_flags: u8,
    ) -> Vec<(u16, PackedVal, Option<u16>, Option<FacetKeyVal>)> {
        let mut out = Vec::with_capacity(facets.len());
        for (k, v) in facets {
            if (elided_flags & FLAG_ELIDED_SOURCE != 0 && k == "source")
                || (elided_flags & FLAG_ELIDED_HOST != 0 && k == "host")
                || (elided_flags & FLAG_ELIDED_SERVICE != 0 && k == "service")
            {
                continue;
            }
            if k == "source" {
                self.files[file_id as usize].origin_overrides |= OVERRIDE_SOURCE;
            } else if k == "host" {
                self.files[file_id as usize].origin_overrides |= OVERRIDE_HOST;
            } else if k == "service" {
                self.files[file_id as usize].origin_overrides |= OVERRIDE_SERVICE;
            }
            let Some(kid) = self.key_id(k) else {
                continue;
            };
            let is_corr = is_correlation_key(k);
            let is_ts_key = matches!(k.as_str(), "time" | "ts" | "timestamp" | "@timestamp" | "t");
            let (pv, fkv) = match v {
                FacetValue::Str(s) => {
                    if !is_corr && !is_ts_key {
                        if let Some(sid) = self.intern.intern_capped(s, MAX_GLOBAL_INTERN) {
                            (
                                PackedVal::global_str(sid),
                                Some(FacetKeyVal::GlobalStr(sid)),
                            )
                        } else {
                            let lid = self
                                .blocks
                                .back_mut()
                                .expect("block")
                                .facets
                                .push_local_str(s);
                            (PackedVal::local_str(lid), None)
                        }
                    } else {
                        let lid = self
                            .blocks
                            .back_mut()
                            .expect("block")
                            .facets
                            .push_local_str(s);
                        (PackedVal::local_str(lid), None)
                    }
                }
                FacetValue::Int(i) => {
                    let pv = match PackedVal::small_int(*i) {
                        Some(pv) => pv,
                        None => self
                            .blocks
                            .back_mut()
                            .expect("block")
                            .facets
                            .push_wide_int(*i),
                    };
                    (pv, Some(FacetKeyVal::Int(*i)))
                }
                FacetValue::Float(f) => (
                    self.blocks
                        .back_mut()
                        .expect("block")
                        .facets
                        .push_wide_float(*f),
                    None,
                ),
                FacetValue::Bool(b) => (PackedVal::bool_val(*b), Some(FacetKeyVal::Bool(*b))),
            };
            let posting_kid = if is_corr || is_ts_key {
                None
            } else {
                Some(kid)
            };
            out.push((kid, pv, posting_kid, fkv));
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
                    self.correlation.insert(&display, event_id);
                }
            }
            let Some(kid) = self.key_id(k) else {
                continue;
            };
            self.facet_counts
                .entry(kid)
                .or_default()
                .observe_facet_value(v);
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
            time_is_parsed: p.flags & FLAG_TIME_PARSED != 0,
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

    pub fn raw_slice(&self, id: u32) -> Option<Cow<'_, [u8]>> {
        let rec = self.record(id)?;
        let file = self.files.get(rec.file_id as usize)?;
        if rec.offset < file.min_retained_offset {
            return None;
        }
        let end = rec.offset.saturating_add(u64::from(rec.len));
        let got = file.bytes.slice_range(rec.offset, end);
        if got.is_empty() && rec.len > 0 {
            None
        } else {
            Some(got)
        }
    }

    pub fn raw_bytes(&self, id: u32) -> Option<Vec<u8>> {
        self.raw_slice(id).map(Cow::into_owned)
    }

    fn resolve_decoded_ref<'a>(
        &'a self,
        block: &'a Block,
        val: DecodedVal,
        ts_buf: &'a mut [u8; 32],
    ) -> FacetRef<'a> {
        match val {
            DecodedVal::GlobalStr(sid) => FacetRef::Str(self.intern.resolve(sid)),
            DecodedVal::LocalStr(lid) => FacetRef::Str(block.facets.local_str(lid)),
            DecodedVal::Int(n) => FacetRef::Int(n),
            DecodedVal::Float(f) => FacetRef::Float(f),
            DecodedVal::Bool(b) => FacetRef::Bool(b),
            DecodedVal::EventTsStr(ts_ns, mode) => {
                FacetRef::Str(format_event_ts_utc(ts_ns, mode, ts_buf))
            }
        }
    }

    fn resolve_decoded_display(&self, block: &Block, val: DecodedVal) -> String {
        match val {
            DecodedVal::GlobalStr(sid) => self.intern.resolve(sid).to_string(),
            DecodedVal::LocalStr(lid) => block.facets.local_str(lid).to_string(),
            DecodedVal::Int(n) => n.to_string(),
            DecodedVal::Float(f) => FacetValue::Float(f).display(),
            DecodedVal::Bool(b) => if b { "true" } else { "false" }.to_string(),
            DecodedVal::EventTsStr(ts_ns, mode) => {
                let mut buf = [0u8; 32];
                format_event_ts_utc(ts_ns, mode, &mut buf).to_string()
            }
        }
    }

    /// Visit every facet of event `id` (including elided default origin facets) without
    /// allocating owned key/value `String`s.
    pub fn visit_facets_ref(&self, id: u32, mut f: impl FnMut(&str, FacetRef<'_>)) {
        let Some((bi, slot)) = self.locate_raw(id) else {
            return;
        };
        let block = &self.blocks[bi];
        if block.evicted {
            return;
        }
        let ts = block
            .base_ts_ns
            .saturating_add(block.entries.ts_delta_ns(slot).unwrap_or(0));
        block.facets.visit_slot(slot, ts, |kid, decoded| {
            let kname = self.key_name(kid).unwrap_or("");
            let mut ts_buf = [0u8; 32];
            f(kname, self.resolve_decoded_ref(block, decoded, &mut ts_buf));
        });
        let flags = block.entries.flags_at(slot).unwrap_or(0);
        if flags & (FLAG_ELIDED_SOURCE | FLAG_ELIDED_HOST | FLAG_ELIDED_SERVICE) != 0 {
            let origin = &self.files[block.file_id as usize].origin;
            if flags & FLAG_ELIDED_SOURCE != 0 {
                f("source", FacetRef::Str(&origin.name));
            }
            if flags & FLAG_ELIDED_HOST != 0 {
                f("host", FacetRef::Str(&origin.host));
            }
            if flags & FLAG_ELIDED_SERVICE != 0 {
                f("service", FacetRef::Str(&origin.service));
            }
        }
    }

    pub fn facets_of(&self, id: u32) -> Vec<(String, FacetValue)> {
        let mut out = Vec::new();
        self.visit_facets_ref(id, |k, v| {
            out.push((k.to_string(), v.to_owned_value()));
        });
        out
    }

    pub fn facet_match_ref(&self, id: u32, key: &str, test: impl Fn(FacetRef<'_>) -> bool) -> bool {
        let Some((bi, slot)) = self.locate_raw(id) else {
            return false;
        };
        let block = &self.blocks[bi];
        if block.evicted {
            return false;
        }
        let flags = block.entries.flags_at(slot).unwrap_or(0);
        if key == "source" && flags & FLAG_ELIDED_SOURCE != 0 {
            return test(FacetRef::Str(
                &self.files[block.file_id as usize].origin.name,
            ));
        }
        if key == "host" && flags & FLAG_ELIDED_HOST != 0 {
            return test(FacetRef::Str(
                &self.files[block.file_id as usize].origin.host,
            ));
        }
        if key == "service" && flags & FLAG_ELIDED_SERVICE != 0 {
            return test(FacetRef::Str(
                &self.files[block.file_id as usize].origin.service,
            ));
        }
        let Some(&kid) = self.key_ids.get(key) else {
            return false;
        };
        let ts = block
            .base_ts_ns
            .saturating_add(block.entries.ts_delta_ns(slot).unwrap_or(0));
        let mut matched = false;
        block.facets.visit_slot(slot, ts, |pair_kid, decoded| {
            if !matched && pair_kid == kid {
                let mut ts_buf = [0u8; 32];
                if test(self.resolve_decoded_ref(block, decoded, &mut ts_buf)) {
                    matched = true;
                }
            }
        });
        matched
    }

    fn has_correlation_value(&self, id: u32, expected: &str) -> bool {
        let Some((bi, slot)) = self.locate_raw(id) else {
            return false;
        };
        let block = &self.blocks[bi];
        if block.evicted {
            return false;
        }
        let ts = block
            .base_ts_ns
            .saturating_add(block.entries.ts_delta_ns(slot).unwrap_or(0));
        let mut matched = false;
        block.facets.visit_slot(slot, ts, |kid, decoded| {
            if !matched && self.key_name(kid).is_some_and(is_correlation_key) {
                let mut ts_buf = [0u8; 32];
                if self
                    .resolve_decoded_ref(block, decoded, &mut ts_buf)
                    .eq_token(expected)
                {
                    matched = true;
                }
            }
        });
        matched
    }

    pub fn correlation(&self, id: &str) -> Vec<u32> {
        let mut out = self.correlation.candidates(id);
        out.retain(|&eid| self.has_correlation_value(eid, id));
        out
    }

    pub fn find_by_offset(&self, file_id: u32, offset: u64) -> Option<u32> {
        let seqs = &self.files.get(file_id as usize)?.block_seqs;
        let bidx = seqs.partition_point(|&bseq| {
            self.block_by_seq(bseq)
                .map(|(_, b)| b.evicted || b.end_offset <= offset)
                .unwrap_or(true)
        });
        for candidate_bidx in [bidx, bidx.saturating_sub(1)] {
            let Some(&bseq) = seqs.get(candidate_bidx) else {
                continue;
            };
            let Some((bi, block)) = self.block_by_seq(bseq) else {
                continue;
            };
            if block.evicted || offset < block.base_offset || offset >= block.end_offset {
                continue;
            }
            let first = self.block_first[bi];
            let n = block.entries.len();
            // Binary search entries within the block (<= 128).
            let mut lo = 0usize;
            let mut hi = n;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let Some(u) = block.entries.get(mid) else {
                    break;
                };
                let end = block
                    .base_offset
                    .saturating_add(u64::from(u.offset_delta))
                    .saturating_add(u64::from(u.byte_len));
                if end <= offset {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            for slot in [lo, lo.saturating_sub(1)] {
                let Some(u) = block.entries.get(slot) else {
                    continue;
                };
                let start = block.base_offset + u64::from(u.offset_delta);
                let end = start + u64::from(u.byte_len);
                if offset >= start && offset < end {
                    let id = first + slot as u32;
                    if self.record(id).is_some() {
                        return Some(id);
                    }
                }
            }
        }
        None
    }

    pub fn find_by_line(&self, file_id: u32, line: u32) -> Option<u32> {
        let seqs = &self.files.get(file_id as usize)?.block_seqs;
        let bidx = seqs.partition_point(|&bseq| {
            self.block_by_seq(bseq)
                .map(|(_, b)| b.evicted || b.end_line <= line)
                .unwrap_or(true)
        });
        let &bseq = seqs.get(bidx)?;
        let (bi, block) = self.block_by_seq(bseq)?;
        if block.evicted || line < block.base_line || line >= block.end_line {
            return None;
        }
        let first = self.block_first[bi];
        let n = block.entries.len();
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(u) = block.entries.get(mid) else {
                break;
            };
            let start = block.base_line + u.line_delta;
            let end = start.saturating_add(u32::from(u.span_lines.max(1)));
            if end <= line {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let u = block.entries.get(lo)?;
        let start = block.base_line + u.line_delta;
        let end = start.saturating_add(u32::from(u.span_lines.max(1)));
        if line >= start && line < end {
            let id = first + lo as u32;
            self.record(id).map(|_| id)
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
            let Some(sketch) = self.facet_counts.get(&id) else {
                continue;
            };
            let vals = sketch.top(limit);
            if !vals.is_empty() {
                out.push((name, vals));
            }
        }
        out
    }

    pub fn sparse_index_bytes(&self) -> u64 {
        self.blocks.iter().map(|b| b.entries.byte_size()).sum()
    }

    pub fn payload_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes.retained_bytes()).sum()
    }

    // -----------------------------------------------------------------------
    // R10 query-planner O(1) block & slot accessors
    // -----------------------------------------------------------------------

    #[inline]
    pub(crate) fn is_time_ordered(&self) -> bool {
        self.ts_monotonic
    }

    #[inline]
    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    #[inline]
    pub(crate) fn block_seq_base_u32(&self) -> u32 {
        self.block_seq_base as u32
    }

    pub(crate) fn min_block_idx_for_seq(&self, min_seq_exclusive: u64) -> usize {
        if min_seq_exclusive == 0 {
            return 0;
        }
        // Binary search for the first block whose `last_seq = first + len > min_seq_exclusive`.
        let mut lo = 0usize;
        let mut hi = self.blocks.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let last_seq = u64::from(self.block_first[mid]) + u64::from(self.blocks[mid].len);
            if last_seq <= min_seq_exclusive {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    pub(crate) fn min_block_seq_for_seq(&self, min_seq_exclusive: u64) -> u32 {
        let bi = self.min_block_idx_for_seq(min_seq_exclusive);
        self.block_seq_base.saturating_add(bi as u64) as u32
    }

    #[inline]
    pub(crate) fn block_meta_at(&self, bi: usize) -> BlockMeta {
        let b = &self.blocks[bi];
        let min_retained = self.files[b.file_id as usize].min_retained_offset;
        BlockMeta {
            bi,
            first_id: self.block_first[bi],
            full_mask: b.full_mask(),
            evicted: b.evicted,
            base_offset: b.base_offset,
            min_retained_offset: min_retained,
        }
    }

    #[inline]
    pub(crate) fn block_meta_by_seq(&self, bseq: u32) -> Option<BlockMeta> {
        let bi = usize::try_from(u64::from(bseq).checked_sub(self.block_seq_base)?).ok()?;
        if bi < self.blocks.len() {
            Some(self.block_meta_at(bi))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn block_overlaps_time(&self, bi: usize, lo: Option<i64>, hi: Option<i64>) -> bool {
        self.blocks[bi].overlaps_time(lo, hi)
    }

    #[inline]
    pub(crate) fn block_contained_in_time(
        &self,
        bi: usize,
        lo: Option<i64>,
        hi: Option<i64>,
    ) -> bool {
        self.blocks[bi].contained_in_time(lo, hi)
    }

    #[inline]
    pub(crate) fn key_id_of(&self, key: &str) -> Option<u16> {
        self.key_ids.get(key).copied()
    }

    #[inline]
    pub(crate) fn intern_get(&self, s: &str) -> Option<u32> {
        self.intern.get(s)
    }

    /// Build a block bitmap covering all live blocks of files whose default origin
    /// matches `(key, expected)` (`source`, `host`, or `service`), returning whether
    /// any matching file has per-event overrides requiring residual verification.
    pub(crate) fn origin_blocks_bitmap(
        &self,
        key: &str,
        expected: &str,
        min_block_seq: u32,
    ) -> (BlockBitmap, bool) {
        let override_bit = match key {
            "source" => OVERRIDE_SOURCE,
            "host" => OVERRIDE_HOST,
            "service" => OVERRIDE_SERVICE,
            _ => return (BlockBitmap::new(), false),
        };
        let mut out = BlockBitmap::new();
        let mut any_override = false;
        for file in &self.files {
            let matches = match key {
                "source" => file.origin.name == expected,
                "host" => file.origin.host == expected,
                "service" => !file.origin.service.is_empty() && file.origin.service == expected,
                _ => false,
            };
            if !matches {
                continue;
            }
            if file.origin_overrides & override_bit != 0 {
                any_override = true;
            }
            for &bseq in &file.block_seqs {
                let bseq32 = bseq as u32;
                if bseq32 < min_block_seq {
                    continue;
                }
                if let Some((_, block)) = self.block_by_seq(bseq) {
                    if !block.evicted {
                        out.push_block(bseq32, block.full_mask());
                    }
                }
            }
        }
        (out, any_override)
    }

    pub(crate) fn any_file_has_origin_override(&self, key: &str) -> bool {
        let bit = match key {
            "source" => OVERRIDE_SOURCE,
            "host" => OVERRIDE_HOST,
            "service" => OVERRIDE_SERVICE,
            _ => return false,
        };
        self.files.iter().any(|f| f.origin_overrides & bit != 0)
    }

    pub(crate) fn correlation_bitmap(&self, id: &str, min_block_seq: u32) -> BlockBitmap {
        let mut bm = BlockBitmap::new();
        for eid in self.correlation(id) {
            if let Some((bi, slot)) = self.locate_raw(eid) {
                let bseq = self.block_seq_base.saturating_add(bi as u64) as u32;
                if bseq >= min_block_seq && !self.blocks[bi].evicted {
                    bm.insert(bseq, slot);
                }
            }
        }
        bm
    }

    #[inline]
    pub(crate) fn ts_at(&self, bi: usize, slot: usize) -> i64 {
        let block = &self.blocks[bi];
        block
            .base_ts_ns
            .saturating_add(block.entries.ts_delta_ns(slot).unwrap_or(0))
    }

    #[inline]
    pub(crate) fn offset_at(&self, bi: usize, slot: usize) -> u64 {
        let block = &self.blocks[bi];
        block
            .base_offset
            .saturating_add(u64::from(block.entries.offset_delta(slot).unwrap_or(0)))
    }

    #[inline]
    pub(crate) fn level_at(&self, bi: usize, slot: usize) -> Level {
        level_from_u8(self.blocks[bi].entries.level_at(slot).unwrap_or(0))
    }

    #[inline]
    pub(crate) fn template_at(&self, bi: usize, slot: usize) -> u32 {
        self.blocks[bi]
            .entries
            .get(slot)
            .map(|u| u.template_id)
            .unwrap_or(0)
    }

    pub(crate) fn facet_match_at(
        &self,
        bi: usize,
        slot: usize,
        key: &str,
        kid: Option<u16>,
        test: impl Fn(FacetRef<'_>) -> bool,
    ) -> bool {
        let block = &self.blocks[bi];
        let flags = block.entries.flags_at(slot).unwrap_or(0);
        if key == "source" && flags & FLAG_ELIDED_SOURCE != 0 {
            return test(FacetRef::Str(
                &self.files[block.file_id as usize].origin.name,
            ));
        }
        if key == "host" && flags & FLAG_ELIDED_HOST != 0 {
            return test(FacetRef::Str(
                &self.files[block.file_id as usize].origin.host,
            ));
        }
        if key == "service" && flags & FLAG_ELIDED_SERVICE != 0 {
            return test(FacetRef::Str(
                &self.files[block.file_id as usize].origin.service,
            ));
        }
        let Some(kid) = kid else {
            return false;
        };
        let ts = block
            .base_ts_ns
            .saturating_add(block.entries.ts_delta_ns(slot).unwrap_or(0));
        let mut matched = false;
        block.facets.visit_slot(slot, ts, |pair_kid, decoded| {
            if !matched && pair_kid == kid {
                let mut ts_buf = [0u8; 32];
                if test(self.resolve_decoded_ref(block, decoded, &mut ts_buf)) {
                    matched = true;
                }
            }
        });
        matched
    }

    pub(crate) fn raw_slice_at(&self, bi: usize, slot: usize) -> Option<Cow<'_, [u8]>> {
        let block = &self.blocks[bi];
        let u = block.entries.get(slot)?;
        let file = self.files.get(block.file_id as usize)?;
        let offset = block.base_offset.saturating_add(u64::from(u.offset_delta));
        if offset < file.min_retained_offset {
            return None;
        }
        let end = offset.saturating_add(u64::from(u.byte_len));
        let got = file.bytes.slice_range(offset, end);
        if got.is_empty() && u.byte_len > 0 {
            None
        } else {
            Some(got)
        }
    }

    /// Exact O(blocks) histogram over all live events using per-block time zone maps
    /// and `timed_band_counts`, scanning individual slots only on bucket-straddling blocks.
    pub(crate) fn histogram_all_blocks(&self, buckets: usize) -> BlockHistogram {
        let mut tmin = 0i64;
        let mut tmax = 0i64;
        let mut has_timed = false;
        for b in &self.blocks {
            if b.evicted || b.max_ts_ns <= 0 {
                continue;
            }
            let min_off = self.files[b.file_id as usize].min_retained_offset;
            if b.base_offset >= min_off {
                has_timed = true;
                if tmin == 0 || b.min_ts_ns < tmin {
                    tmin = b.min_ts_ns;
                }
                if b.max_ts_ns > tmax {
                    tmax = b.max_ts_ns;
                }
            } else {
                for slot in 0..b.entries.len() {
                    if b.base_offset + u64::from(b.entries.offset_delta(slot).unwrap_or(0))
                        < min_off
                    {
                        continue;
                    }
                    let ts = b
                        .base_ts_ns
                        .saturating_add(b.entries.ts_delta_ns(slot).unwrap_or(0));
                    if ts > 0 {
                        has_timed = true;
                        if tmin == 0 || ts < tmin {
                            tmin = ts;
                        }
                        if ts > tmax {
                            tmax = ts;
                        }
                    }
                }
            }
        }
        if !has_timed || tmax <= tmin {
            let warn = self.level_counts[Level::Warn as usize];
            let error =
                self.level_counts[Level::Error as usize] + self.level_counts[Level::Fatal as usize];
            let info = self.level_counts[Level::Unknown as usize]
                + self.level_counts[Level::Trace as usize]
                + self.level_counts[Level::Debug as usize]
                + self.level_counts[Level::Info as usize];
            return BlockHistogram {
                tmin_ns: (tmin > 0).then_some(tmin),
                tmax_ns: (tmax > 0).then_some(tmax),
                buckets: vec![BlockHistBucket {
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
        let mut rows: Vec<BlockHistBucket> = (0..buckets)
            .map(|i| {
                let a = tmin + span * i as i64 / buckets as i64;
                let b = if i + 1 == buckets {
                    tmax
                } else {
                    tmin + span * (i as i64 + 1) / buckets as i64
                };
                BlockHistBucket {
                    start_ns: a,
                    end_ns: b,
                    info: 0,
                    warn: 0,
                    error: 0,
                }
            })
            .collect();
        let bucket_idx = |ts: i64| -> usize {
            let idx = ((ts - tmin) as i128 * buckets as i128 / span as i128) as usize;
            idx.min(buckets - 1)
        };
        for b in &self.blocks {
            if b.evicted || b.max_ts_ns <= 0 {
                continue;
            }
            let min_off = self.files[b.file_id as usize].min_retained_offset;
            if b.base_offset >= min_off {
                let i_min = bucket_idx(b.min_ts_ns);
                let i_max = bucket_idx(b.max_ts_ns);
                if i_min == i_max {
                    rows[i_min].info += u64::from(b.timed_band_counts[0]);
                    rows[i_min].warn += u64::from(b.timed_band_counts[1]);
                    rows[i_min].error += u64::from(b.timed_band_counts[2]);
                    continue;
                }
            }
            for slot in 0..b.entries.len() {
                if b.base_offset + u64::from(b.entries.offset_delta(slot).unwrap_or(0)) < min_off {
                    continue;
                }
                let ts = b
                    .base_ts_ns
                    .saturating_add(b.entries.ts_delta_ns(slot).unwrap_or(0));
                if ts <= 0 {
                    continue;
                }
                let idx = bucket_idx(ts);
                match level_from_u8(b.entries.level_at(slot).unwrap_or(0)) {
                    Level::Warn => rows[idx].warn += 1,
                    Level::Error | Level::Fatal => rows[idx].error += 1,
                    _ => rows[idx].info += 1,
                }
            }
        }
        BlockHistogram {
            tmin_ns: Some(tmin),
            tmax_ns: Some(tmax),
            buckets: rows,
        }
    }

    pub(crate) fn order_key_of(&self, id: u32) -> (bool, i64, u32, u64) {
        if let Some((bi, slot)) = self.locate_raw(id) {
            let block = &self.blocks[bi];
            let ts = self.ts_at(bi, slot);
            let off = self.offset_at(bi, slot);
            (ts <= 0, ts, block.file_id, off)
        } else {
            (true, 0, u32::MAX, u64::MAX)
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BlockMeta {
    pub bi: usize,
    pub first_id: u32,
    pub full_mask: u128,
    pub evicted: bool,
    pub base_offset: u64,
    pub min_retained_offset: u64,
}

pub(crate) struct BlockHistBucket {
    pub start_ns: i64,
    pub end_ns: i64,
    pub info: u64,
    pub warn: u64,
    pub error: u64,
}

pub(crate) struct BlockHistogram {
    pub tmin_ns: Option<i64>,
    pub tmax_ns: Option<i64>,
    pub buckets: Vec<BlockHistBucket>,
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
