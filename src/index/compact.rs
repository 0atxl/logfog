//! Compact block-level storage primitives for R15 static-file memory budgets.
//!
//! - `Packed16`: lossless 16-byte sparse index record used for sealed full blocks
//!   (`BLOCK_LINES == 128`) whenever deltas and lengths fit without precision loss.
//!   Unsealed blocks (< 128 events) and overflow blocks use 32-byte `Packed`.
//! - `PackedVal` (4 B open) and `PackedVal16` (2 B sealed): tagged facet values
//!   with 14-bit inline ints, per-block `int_base` deltas, lossless `EventTs*`
//!   references, and a flat `u64` wide-number pool.
//! - `LocalStrArena`: flat contiguous string buffer + end offsets per block with
//!   recent-window deduplication, replacing per-string `Vec<String>` allocations.
//! - `FacetStorage`: sealed blocks hoist block-constant facets once, use
//!   zero-byte `FixedStride` ranges when every row shares the same facet count,
//!   compact keys to `u8`, pick the smaller of 2 B vs 4 B values, and drop all
//!   `Vec` slack.
//! - `CorrelationMap`: 64-bit hashed lookup table storing single-hit correlation IDs
//!   inline and multi-hit chains in one flat intrusive node slab (zero per-key
//!   `String` or `Vec` allocations).

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

pub(crate) const FLAG_TIME_PARSED: u8 = 1 << 0;
pub(crate) const FLAG_ELIDED_SOURCE: u8 = 1 << 1;
pub(crate) const FLAG_ELIDED_HOST: u8 = 1 << 2;
pub(crate) const FLAG_ELIDED_SERVICE: u8 = 1 << 3;

const COMPACT_LEVEL_MASK: u8 = 0x07;
const COMPACT_FLAGS_SHIFT: u8 = 3;

/// Wide 32-byte sparse index record (used in open blocks and overflow sealed blocks).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Packed {
    pub ts_delta_ns: i64,
    pub offset_delta: u32,
    pub byte_len: u32,
    pub line_delta: u32,
    pub template_id: u32,
    pub span_lines: u16,
    pub level: u8,
    /// Bit 0: parsed timestamp; bits 1..=3: elided default origin facets (`source`, `host`, `service`).
    pub flags: u8,
}

const _: () = assert!(std::mem::size_of::<Packed>() == 32);

/// Compact 16-byte sparse index record for sealed full blocks (`BLOCK_LINES == 128`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Packed16 {
    pub ts_delta_scaled: i32,
    pub offset_delta: u32,
    pub byte_len: u16,
    pub template_id: u16,
    pub line_delta: u16,
    pub span_lines: u8,
    /// Bits 0..=2: level (0..=6); bits 3..=6: flags (`FLAG_*`).
    pub level_flags: u8,
}

const _: () = assert!(std::mem::size_of::<Packed16>() == 16);

#[derive(Clone, Copy, Debug)]
pub(crate) struct UnpackedEntry {
    pub ts_delta_ns: i64,
    pub offset_delta: u32,
    pub byte_len: u32,
    pub line_delta: u32,
    pub template_id: u32,
    pub span_lines: u16,
    pub level: u8,
    pub flags: u8,
}

pub(crate) enum BlockEntries {
    Open(Vec<Packed>),
    Wide(Box<[Packed]>),
    Compact {
        entries: Box<[Packed16]>,
        ts_scale: i64,
    },
    Evicted,
}

impl BlockEntries {
    pub fn new_open(cap: usize) -> Self {
        Self::Open(Vec::with_capacity(cap))
    }

    pub fn push(&mut self, entry: Packed) {
        match self {
            Self::Open(v) => v.push(entry),
            _ => unreachable!("cannot push into sealed or evicted BlockEntries"),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Open(v) => v.len(),
            Self::Wide(s) => s.len(),
            Self::Compact { entries, .. } => entries.len(),
            Self::Evicted => 0,
        }
    }

    pub fn byte_size(&self) -> u64 {
        match self {
            Self::Open(v) => v.len() as u64 * std::mem::size_of::<Packed>() as u64,
            Self::Wide(s) => s.len() as u64 * std::mem::size_of::<Packed>() as u64,
            Self::Compact { entries, .. } => {
                entries.len() as u64 * std::mem::size_of::<Packed16>() as u64
            }
            Self::Evicted => 0,
        }
    }

    pub fn get(&self, slot: usize) -> Option<UnpackedEntry> {
        match self {
            Self::Open(v) => v.get(slot).map(unpack_wide),
            Self::Wide(s) => s.get(slot).map(unpack_wide),
            Self::Compact { entries, ts_scale } => {
                entries.get(slot).map(|p| unpack_compact(p, *ts_scale))
            }
            Self::Evicted => None,
        }
    }

    pub fn ts_delta_ns(&self, slot: usize) -> Option<i64> {
        match self {
            Self::Open(v) => v.get(slot).map(|p| p.ts_delta_ns),
            Self::Wide(s) => s.get(slot).map(|p| p.ts_delta_ns),
            Self::Compact { entries, ts_scale } => entries
                .get(slot)
                .map(|p| i64::from(p.ts_delta_scaled).saturating_mul(*ts_scale)),
            Self::Evicted => None,
        }
    }

    pub fn offset_delta(&self, slot: usize) -> Option<u32> {
        match self {
            Self::Open(v) => v.get(slot).map(|p| p.offset_delta),
            Self::Wide(s) => s.get(slot).map(|p| p.offset_delta),
            Self::Compact { entries, .. } => entries.get(slot).map(|p| p.offset_delta),
            Self::Evicted => None,
        }
    }

    pub fn level_at(&self, slot: usize) -> Option<u8> {
        match self {
            Self::Open(v) => v.get(slot).map(|p| p.level),
            Self::Wide(s) => s.get(slot).map(|p| p.level),
            Self::Compact { entries, .. } => entries
                .get(slot)
                .map(|p| p.level_flags & COMPACT_LEVEL_MASK),
            Self::Evicted => None,
        }
    }

    pub fn flags_at(&self, slot: usize) -> Option<u8> {
        match self {
            Self::Open(v) => v.get(slot).map(|p| p.flags),
            Self::Wide(s) => s.get(slot).map(|p| p.flags),
            Self::Compact { entries, .. } => entries
                .get(slot)
                .map(|p| p.level_flags >> COMPACT_FLAGS_SHIFT),
            Self::Evicted => None,
        }
    }

    /// Seal an open full block into `Compact` (16 B/entry) when lossless bounds hold,
    /// otherwise `Wide` (32 B/entry boxed slice with zero Vec slack).
    pub fn seal(&mut self) {
        let Self::Open(vec) = std::mem::replace(self, Self::Evicted) else {
            return;
        };
        if let Some((compact, ts_scale)) = try_compact(&vec) {
            *self = Self::Compact {
                entries: compact.into_boxed_slice(),
                ts_scale,
            };
        } else {
            *self = Self::Wide(vec.into_boxed_slice());
        }
    }

    pub fn clear(&mut self) {
        *self = Self::Evicted;
    }
}

fn unpack_wide(p: &Packed) -> UnpackedEntry {
    UnpackedEntry {
        ts_delta_ns: p.ts_delta_ns,
        offset_delta: p.offset_delta,
        byte_len: p.byte_len,
        line_delta: p.line_delta,
        template_id: p.template_id,
        span_lines: p.span_lines,
        level: p.level,
        flags: p.flags,
    }
}

fn unpack_compact(p: &Packed16, ts_scale: i64) -> UnpackedEntry {
    UnpackedEntry {
        ts_delta_ns: i64::from(p.ts_delta_scaled).saturating_mul(ts_scale),
        offset_delta: p.offset_delta,
        byte_len: u32::from(p.byte_len),
        line_delta: u32::from(p.line_delta),
        template_id: u32::from(p.template_id),
        span_lines: u16::from(p.span_lines),
        level: p.level_flags & COMPACT_LEVEL_MASK,
        flags: p.level_flags >> COMPACT_FLAGS_SHIFT,
    }
}

fn try_compact(entries: &[Packed]) -> Option<(Vec<Packed16>, i64)> {
    for p in entries {
        if p.byte_len > u32::from(u16::MAX)
            || p.template_id > u32::from(u16::MAX)
            || p.line_delta > u32::from(u16::MAX)
            || p.span_lines > u16::from(u8::MAX)
            || p.level > COMPACT_LEVEL_MASK
            || p.flags > 0x1F
        {
            return None;
        }
    }
    let ts_scale = [1i64, 1_000, 1_000_000, 1_000_000_000]
        .into_iter()
        .find(|&scale| {
            entries
                .iter()
                .all(|p| p.ts_delta_ns % scale == 0 && i32::try_from(p.ts_delta_ns / scale).is_ok())
        })?;
    let mut out = Vec::with_capacity(entries.len());
    for p in entries {
        out.push(Packed16 {
            ts_delta_scaled: (p.ts_delta_ns / ts_scale) as i32,
            offset_delta: p.offset_delta,
            byte_len: p.byte_len as u16,
            template_id: p.template_id as u16,
            line_delta: p.line_delta as u16,
            span_lines: p.span_lines as u8,
            level_flags: (p.level & COMPACT_LEVEL_MASK) | (p.flags << COMPACT_FLAGS_SHIFT),
        });
    }
    Some((out, ts_scale))
}

// ---------------------------------------------------------------------------
// 4-byte (`PackedVal`) and 2-byte (`PackedVal16`) tagged facet values
// ---------------------------------------------------------------------------

const TAG_SHIFT: u32 = 30;
const PAYLOAD_MASK: u32 = (1u32 << TAG_SHIFT) - 1; // 0x3FFF_FFFF
const TAG_GLOBAL_STR: u32 = 0;
const TAG_LOCAL_STR: u32 = 1;
const TAG_SMALL_INT: u32 = 2;
const TAG_MISC: u32 = 3;

const SMALL_INT_MIN: i64 = -(1i64 << 29); // -536_870_912
const SMALL_INT_MAX: i64 = (1i64 << 29) - 1; // 536_870_911

/// 4-byte tagged facet value (used in open blocks and V32 fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackedVal(u32);

const _: () = assert!(std::mem::size_of::<PackedVal>() == 4);

const TAG16_SHIFT: u16 = 14;
const PAYLOAD16_MASK: u16 = (1u16 << TAG16_SHIFT) - 1; // 0x3FFF (16,383)
const SMALL14_MIN: i64 = -(1i64 << 13); // -8,192
const SMALL14_MAX: i64 = (1i64 << 13) - 1; // 8,191
const MISC16_FALSE: u16 = 0;
const MISC16_TRUE: u16 = 1;
const MISC16_EVENT_TS_MS: u16 = 2;
const MISC16_EVENT_TS_SEC: u16 = 3;
const MISC16_EVENT_TS_NS: u16 = 4;
const MISC16_BASE_DELTA_START: u16 = 5;
const MISC16_BASE_DELTA_BIAS: i64 = 4_096;
const MISC16_BASE_DELTA_MIN: i64 = -4_096;
const MISC16_BASE_DELTA_MAX: i64 = 4_095;
const MISC16_WIDE_START: u16 = 8_197; // 5 + 8192

/// 2-byte tagged facet value used inside sealed blocks when smaller than 4-byte `PackedVal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackedVal16(u16);

const _: () = assert!(std::mem::size_of::<PackedVal16>() == 2);

#[derive(Clone, Copy, Debug)]
pub(crate) enum DecodedVal {
    GlobalStr(u32),
    LocalStr(u32),
    Int(i64),
    Float(f64),
    Bool(bool),
    /// Lossless UTC RFC3339 timestamp string reconstructed from `event_ts_ns` (modes 4..=7).
    EventTsStr(i64, u8),
}

impl PackedVal {
    pub fn global_str(sid: u32) -> Self {
        debug_assert!(sid <= PAYLOAD_MASK);
        Self((TAG_GLOBAL_STR << TAG_SHIFT) | (sid & PAYLOAD_MASK))
    }

    pub fn local_str(lid: u32) -> Self {
        debug_assert!(lid <= PAYLOAD_MASK);
        Self((TAG_LOCAL_STR << TAG_SHIFT) | (lid & PAYLOAD_MASK))
    }

    #[inline]
    pub fn local_str_id(self) -> Option<u32> {
        if (self.0 >> TAG_SHIFT) == TAG_LOCAL_STR {
            Some(self.0 & PAYLOAD_MASK)
        } else {
            None
        }
    }

    pub fn small_int(n: i64) -> Option<Self> {
        if (SMALL_INT_MIN..=SMALL_INT_MAX).contains(&n) {
            Some(Self(
                (TAG_SMALL_INT << TAG_SHIFT) | ((n as u32) & PAYLOAD_MASK),
            ))
        } else {
            None
        }
    }

    pub fn bool_val(b: bool) -> Self {
        Self((TAG_MISC << TAG_SHIFT) | u32::from(b))
    }

    pub fn wide_int(idx: u32) -> Self {
        let payload = 2 + idx.saturating_mul(2);
        debug_assert!(payload <= PAYLOAD_MASK);
        Self((TAG_MISC << TAG_SHIFT) | (payload & PAYLOAD_MASK))
    }

    pub fn wide_float(idx: u32) -> Self {
        let payload = 3 + idx.saturating_mul(2);
        debug_assert!(payload <= PAYLOAD_MASK);
        Self((TAG_MISC << TAG_SHIFT) | (payload & PAYLOAD_MASK))
    }

    pub fn decode(self, wide_nums: &[u64]) -> DecodedVal {
        let tag = self.0 >> TAG_SHIFT;
        let payload = self.0 & PAYLOAD_MASK;
        match tag {
            TAG_GLOBAL_STR => DecodedVal::GlobalStr(payload),
            TAG_LOCAL_STR => DecodedVal::LocalStr(payload),
            TAG_SMALL_INT => {
                let signed = ((self.0 << 2) as i32) >> 2;
                DecodedVal::Int(i64::from(signed))
            }
            _ => match payload {
                0 => DecodedVal::Bool(false),
                1 => DecodedVal::Bool(true),
                p => {
                    let idx = ((p - 2) / 2) as usize;
                    let bits = wide_nums.get(idx).copied().unwrap_or(0);
                    if (p - 2) & 1 == 0 {
                        DecodedVal::Int(bits as i64)
                    } else {
                        DecodedVal::Float(f64::from_bits(bits))
                    }
                }
            },
        }
    }
}

impl PackedVal16 {
    fn encode(
        val: DecodedVal,
        event_ts_ns: i64,
        int_base: i64,
        wide_nums: &mut Vec<u64>,
    ) -> Option<Self> {
        match val {
            DecodedVal::GlobalStr(sid) => {
                if sid <= u32::from(PAYLOAD16_MASK) {
                    Some(Self(
                        ((TAG_GLOBAL_STR as u16) << TAG16_SHIFT) | (sid as u16),
                    ))
                } else {
                    None
                }
            }
            DecodedVal::LocalStr(lid) => {
                if lid <= u32::from(PAYLOAD16_MASK) {
                    Some(Self(((TAG_LOCAL_STR as u16) << TAG16_SHIFT) | (lid as u16)))
                } else {
                    None
                }
            }
            DecodedVal::Bool(b) => {
                let p = if b { MISC16_TRUE } else { MISC16_FALSE };
                Some(Self(((TAG_MISC as u16) << TAG16_SHIFT) | p))
            }
            DecodedVal::Int(n) => {
                if event_ts_ns > 0 {
                    if event_ts_ns % 1_000_000 == 0 && n == event_ts_ns / 1_000_000 {
                        return Some(Self(
                            ((TAG_MISC as u16) << TAG16_SHIFT) | MISC16_EVENT_TS_MS,
                        ));
                    }
                    if event_ts_ns % 1_000_000_000 == 0 && n == event_ts_ns / 1_000_000_000 {
                        return Some(Self(
                            ((TAG_MISC as u16) << TAG16_SHIFT) | MISC16_EVENT_TS_SEC,
                        ));
                    }
                    if n == event_ts_ns {
                        return Some(Self(
                            ((TAG_MISC as u16) << TAG16_SHIFT) | MISC16_EVENT_TS_NS,
                        ));
                    }
                }
                if (SMALL14_MIN..=SMALL14_MAX).contains(&n) {
                    return Some(Self(
                        ((TAG_SMALL_INT as u16) << TAG16_SHIFT) | ((n as u16) & PAYLOAD16_MASK),
                    ));
                }
                if let Some(d) = n.checked_sub(int_base) {
                    if (MISC16_BASE_DELTA_MIN..=MISC16_BASE_DELTA_MAX).contains(&d) {
                        let p = MISC16_BASE_DELTA_START + (d + MISC16_BASE_DELTA_BIAS) as u16;
                        return Some(Self(((TAG_MISC as u16) << TAG16_SHIFT) | p));
                    }
                }
                let idx = wide_nums.len();
                let payload = MISC16_WIDE_START.checked_add((idx * 2) as u16)?;
                if payload > PAYLOAD16_MASK {
                    return None;
                }
                wide_nums.push(n as u64);
                Some(Self(((TAG_MISC as u16) << TAG16_SHIFT) | payload))
            }
            DecodedVal::Float(f) => {
                let idx = wide_nums.len();
                let payload = MISC16_WIDE_START
                    .checked_add((idx * 2) as u16)?
                    .checked_add(1)?;
                if payload > PAYLOAD16_MASK {
                    return None;
                }
                wide_nums.push(f.to_bits());
                Some(Self(((TAG_MISC as u16) << TAG16_SHIFT) | payload))
            }
            DecodedVal::EventTsStr(_, _) => None,
        }
    }

    fn decode(self, event_ts_ns: i64, int_base: i64, wide_nums: &[u64]) -> DecodedVal {
        let tag = u32::from(self.0 >> TAG16_SHIFT);
        let payload = self.0 & PAYLOAD16_MASK;
        match tag {
            TAG_GLOBAL_STR => DecodedVal::GlobalStr(u32::from(payload)),
            TAG_LOCAL_STR => DecodedVal::LocalStr(u32::from(payload)),
            TAG_SMALL_INT => {
                let signed = ((self.0 << 2) as i16) >> 2;
                DecodedVal::Int(i64::from(signed))
            }
            _ => match payload {
                MISC16_FALSE => DecodedVal::Bool(false),
                MISC16_TRUE => DecodedVal::Bool(true),
                MISC16_EVENT_TS_MS => DecodedVal::Int(event_ts_ns / 1_000_000),
                MISC16_EVENT_TS_SEC => DecodedVal::Int(event_ts_ns / 1_000_000_000),
                MISC16_EVENT_TS_NS => DecodedVal::Int(event_ts_ns),
                p if p < MISC16_WIDE_START => {
                    let delta = i64::from(p - MISC16_BASE_DELTA_START) - MISC16_BASE_DELTA_BIAS;
                    DecodedVal::Int(int_base.wrapping_add(delta))
                }
                p => {
                    let w = (p - MISC16_WIDE_START) as usize;
                    let bits = wide_nums.get(w / 2).copied().unwrap_or(0);
                    if w & 1 == 0 {
                        DecodedVal::Int(bits as i64)
                    } else {
                        DecodedVal::Float(f64::from_bits(bits))
                    }
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Flat per-block string arena with recent-window deduplication
// ---------------------------------------------------------------------------

const LOCAL_STR_DEDUP_WINDOW: usize = 16;

pub(crate) enum LocalStrArena {
    Empty,
    Open { buf: String, ends: Vec<u32> },
    Sealed16 { buf: Box<str>, ends: Box<[u16]> },
    Sealed32 { buf: Box<str>, ends: Box<[u32]> },
}

impl LocalStrArena {
    pub fn new() -> Self {
        Self::Empty
    }

    pub fn push(&mut self, s: &str) -> u32 {
        match self {
            Self::Empty => {
                let mut buf = String::with_capacity(s.len().max(64));
                buf.push_str(s);
                let end = buf.len() as u32;
                *self = Self::Open {
                    buf,
                    ends: vec![end],
                };
                0
            }
            Self::Open { buf, ends } => {
                // Deduplicate against the recent window (e.g. consecutive lines sharing a trace_id).
                let start_check = ends.len().saturating_sub(LOCAL_STR_DEDUP_WINDOW);
                for idx in (start_check..ends.len()).rev() {
                    if slice_from_ends_u32(buf, ends, idx) == s {
                        return idx as u32;
                    }
                }
                buf.push_str(s);
                let idx = ends.len() as u32;
                ends.push(buf.len() as u32);
                idx
            }
            Self::Sealed16 { .. } | Self::Sealed32 { .. } => {
                unreachable!("cannot push into sealed LocalStrArena")
            }
        }
    }

    pub fn get(&self, idx: u32) -> &str {
        let i = idx as usize;
        match self {
            Self::Empty => "",
            Self::Open { buf, ends } => slice_from_ends_u32(buf, ends, i),
            Self::Sealed16 { buf, ends } => slice_from_ends_u16(buf, ends, i),
            Self::Sealed32 { buf, ends } => slice_from_ends_u32(buf, ends, i),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Open { ends, .. } => ends.len(),
            Self::Sealed16 { ends, .. } => ends.len(),
            Self::Sealed32 { ends, .. } => ends.len(),
        }
    }

    pub fn seal(&mut self) {
        let prev = std::mem::replace(self, Self::Empty);
        match prev {
            Self::Empty => {}
            Self::Open { buf, ends } => {
                if ends.is_empty() {
                    *self = Self::Empty;
                } else if buf.len() <= usize::from(u16::MAX) {
                    let narrow: Vec<u16> = ends.iter().map(|&e| e as u16).collect();
                    *self = Self::Sealed16 {
                        buf: buf.into_boxed_str(),
                        ends: narrow.into_boxed_slice(),
                    };
                } else {
                    *self = Self::Sealed32 {
                        buf: buf.into_boxed_str(),
                        ends: ends.into_boxed_slice(),
                    };
                }
            }
            sealed @ (Self::Sealed16 { .. } | Self::Sealed32 { .. }) => *self = sealed,
        }
    }
}

fn slice_from_ends_u32<'a>(buf: &'a str, ends: &[u32], idx: usize) -> &'a str {
    let end = ends.get(idx).copied().unwrap_or(0) as usize;
    let start = if idx == 0 {
        0
    } else {
        ends.get(idx - 1).copied().unwrap_or(0) as usize
    };
    buf.get(start..end).unwrap_or("")
}

fn slice_from_ends_u16<'a>(buf: &'a str, ends: &[u16], idx: usize) -> &'a str {
    let end = usize::from(ends.get(idx).copied().unwrap_or(0));
    let start = if idx == 0 {
        0
    } else {
        usize::from(ends.get(idx - 1).copied().unwrap_or(0))
    };
    buf.get(start..end).unwrap_or("")
}

// ---------------------------------------------------------------------------
// Per-block compact facet arrays
// ---------------------------------------------------------------------------

pub(crate) enum CompactKeys {
    Empty,
    /// Identical repeating key schema for every event in a `FixedStride` block.
    RepeatedU8(Box<[u8]>),
    RepeatedU16(Box<[u16]>),
    U8(Box<[u8]>),
    U16(Box<[u16]>),
}

impl CompactKeys {
    #[inline]
    fn get(&self, i: usize) -> u16 {
        match self {
            Self::Empty => 0,
            Self::RepeatedU8(s) => u16::from(s[i % s.len()]),
            Self::RepeatedU16(s) => s[i % s.len()],
            Self::U8(s) => u16::from(s[i]),
            Self::U16(s) => s[i],
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::RepeatedU8(s) => s.len(),
            Self::RepeatedU16(s) => s.len(),
            Self::U8(s) => s.len(),
            Self::U16(s) => s.len(),
        }
    }
}

pub(crate) enum CompactVals {
    Empty,
    V16 {
        vals: Box<[PackedVal16]>,
        int_base: i64,
    },
    V32(Box<[PackedVal]>),
}

pub(crate) enum CompactRanges {
    Empty,
    FixedStride { stride: u16, count: u16 },
    U16(Box<[u16]>),
    U32(Box<[u32]>),
}

impl CompactRanges {
    #[inline]
    fn range(&self, slot: usize) -> Option<(usize, usize)> {
        match self {
            Self::Empty => Some((0, 0)),
            Self::FixedStride { stride, count } => {
                if slot < usize::from(*count) {
                    let s = usize::from(*stride);
                    Some((slot * s, (slot + 1) * s))
                } else {
                    None
                }
            }
            Self::U16(s) => {
                let a = usize::from(*s.get(slot)?);
                let b = usize::from(*s.get(slot + 1)?);
                Some((a, b))
            }
            Self::U32(s) => {
                let a = *s.get(slot)? as usize;
                let b = *s.get(slot + 1)? as usize;
                Some((a, b))
            }
        }
    }
}

pub(crate) enum FacetStorage {
    Open {
        keys: Vec<u16>,
        vals: Vec<PackedVal>,
        ranges: Vec<u32>,
        wide_nums: Vec<u64>,
        local_strs: LocalStrArena,
    },
    Sealed {
        /// Facet `(key_id, val)` pairs shared identically by every event in this block.
        common_keys: CompactKeys,
        common_vals: Box<[PackedVal]>,
        common_wide: Box<[u64]>,
        /// Optional facet key whose integer value equals every event's timestamp
        /// (`mode`: 1 = ms, 2 = sec, 3 = ns).
        common_ts: Option<(u16, u8)>,
        keys: CompactKeys,
        vals: CompactVals,
        ranges: CompactRanges,
        wide_nums: Box<[u64]>,
        local_strs: LocalStrArena,
    },
    Evicted,
}

impl FacetStorage {
    pub fn new_open() -> Self {
        Self::Open {
            keys: Vec::new(),
            vals: Vec::new(),
            ranges: vec![0],
            wide_nums: Vec::new(),
            local_strs: LocalStrArena::new(),
        }
    }

    pub fn push_local_str(&mut self, s: &str) -> u32 {
        match self {
            Self::Open { local_strs, .. } => local_strs.push(s),
            _ => unreachable!("cannot push local string into sealed/evicted block"),
        }
    }

    pub fn push_wide_int(&mut self, n: i64) -> PackedVal {
        match self {
            Self::Open { wide_nums, .. } => {
                let idx = wide_nums.len() as u32;
                wide_nums.push(n as u64);
                PackedVal::wide_int(idx)
            }
            _ => unreachable!("cannot push wide int into sealed/evicted block"),
        }
    }

    pub fn push_wide_float(&mut self, f: f64) -> PackedVal {
        match self {
            Self::Open { wide_nums, .. } => {
                let idx = wide_nums.len() as u32;
                wide_nums.push(f.to_bits());
                PackedVal::wide_float(idx)
            }
            _ => unreachable!("cannot push wide float into sealed/evicted block"),
        }
    }

    pub fn push_event_facets(&mut self, pairs: &[(u16, PackedVal)]) {
        match self {
            Self::Open {
                keys, vals, ranges, ..
            } => {
                for &(k, v) in pairs {
                    keys.push(k);
                    vals.push(v);
                }
                ranges.push(keys.len() as u32);
            }
            _ => unreachable!("cannot push facets into sealed/evicted block"),
        }
    }

    /// Seal an open block: hoist block-constant facets, pick 2-byte `PackedVal16`
    /// when strictly smaller than 4-byte `PackedVal`, use `FixedStride` when every
    /// event has the same facet count, and drop all `Vec` capacity slack.
    pub fn seal(&mut self, base_ts_ns: i64, entries: &BlockEntries) {
        let prev = std::mem::replace(self, Self::Evicted);
        let Self::Open {
            keys,
            vals,
            ranges,
            wide_nums,
            mut local_strs,
        } = prev
        else {
            *self = prev;
            return;
        };
        let num_events = ranges.len().saturating_sub(1);

        // 1. Identify facets present with the exact same (key, decoded value) on every event.
        let mut common_k: Vec<u16> = Vec::new();
        let mut common_v: Vec<PackedVal> = Vec::new();
        let mut common_w: Vec<u64> = Vec::new();
        if num_events >= 2 {
            let s0 = ranges[0] as usize;
            let e0 = ranges[1] as usize;
            for i in s0..e0 {
                let ck = keys[i];
                let cv = vals[i];
                let decoded = cv.decode(&wide_nums);
                // Avoid duplicating keys already selected as common.
                if common_k.contains(&ck) {
                    continue;
                }
                let in_all = (1..num_events).all(|slot| {
                    let a = ranges[slot] as usize;
                    let b = ranges[slot + 1] as usize;
                    (a..b).any(|j| keys[j] == ck && decoded_eq(vals[j].decode(&wide_nums), decoded))
                });
                if in_all {
                    let packed = match decoded {
                        DecodedVal::GlobalStr(sid) => PackedVal::global_str(sid),
                        DecodedVal::LocalStr(lid) => PackedVal::local_str(lid),
                        DecodedVal::Bool(b) => PackedVal::bool_val(b),
                        DecodedVal::Int(n) => PackedVal::small_int(n).unwrap_or_else(|| {
                            let idx = common_w.len() as u32;
                            common_w.push(n as u64);
                            PackedVal::wide_int(idx)
                        }),
                        DecodedVal::Float(f) => {
                            let idx = common_w.len() as u32;
                            common_w.push(f.to_bits());
                            PackedVal::wide_float(idx)
                        }
                        DecodedVal::EventTsStr(_, _) => continue,
                    };
                    common_k.push(ck);
                    common_v.push(packed);
                }
            }
        }

        // 1b. Detect a per-event timestamp facet matching every event's `ts_ns` (numeric epoch
        //     ms/sec/ns OR UTC RFC3339 string `Z` / `.mmmZ` / `.uuuuuuZ` / `.nnnnnnnnnZ`).
        let mut common_ts: Option<(u16, u8)> = None;
        if num_events >= 2 {
            let s0 = ranges[0] as usize;
            let e0 = ranges[1] as usize;
            let ts0 = base_ts_ns.saturating_add(entries.ts_delta_ns(0).unwrap_or(0));
            if ts0 > 0 {
                for i in s0..e0 {
                    let ck = keys[i];
                    if common_k.contains(&ck) {
                        continue;
                    }
                    let mode = match vals[i].decode(&wide_nums) {
                        DecodedVal::Int(n0) => event_ts_mode(ts0, n0),
                        DecodedVal::LocalStr(lid0) => event_ts_str_mode(ts0, local_strs.get(lid0)),
                        _ => 0,
                    };
                    if mode == 0 {
                        continue;
                    }
                    let all_match = (1..num_events).all(|slot| {
                        let ts = base_ts_ns.saturating_add(entries.ts_delta_ns(slot).unwrap_or(0));
                        if ts <= 0 {
                            return false;
                        }
                        let a = ranges[slot] as usize;
                        let b = ranges[slot + 1] as usize;
                        (a..b).any(|j| {
                            keys[j] == ck
                                && match vals[j].decode(&wide_nums) {
                                    DecodedVal::Int(n) => event_ts_matches(ts, n, mode),
                                    DecodedVal::LocalStr(lid) => {
                                        event_ts_str_matches(ts, local_strs.get(lid), mode)
                                    }
                                    _ => false,
                                }
                        })
                    });
                    if all_match {
                        common_ts = Some((ck, mode));
                        break;
                    }
                }
            }
        }

        // 2. Filter out hoisted common pairs and `common_ts` from per-event storage.
        let (rem_keys, mut rem_vals, rem_ranges, rem_wide) =
            if common_k.is_empty() && common_ts.is_none() {
                (keys, vals, ranges, wide_nums)
            } else {
                let hoisted_per_row = common_k.len() + usize::from(common_ts.is_some());
                let mut rk =
                    Vec::with_capacity(keys.len().saturating_sub(hoisted_per_row * num_events));
                let mut rv = Vec::with_capacity(rk.capacity());
                let mut rr = Vec::with_capacity(num_events + 1);
                let mut rw: Vec<u64> = Vec::new();
                rr.push(0u32);
                for slot in 0..num_events {
                    let a = ranges[slot] as usize;
                    let b = ranges[slot + 1] as usize;
                    let ts = base_ts_ns.saturating_add(entries.ts_delta_ns(slot).unwrap_or(0));
                    for i in a..b {
                        let k = keys[i];
                        let decoded = vals[i].decode(&wide_nums);
                        let is_common_ts = common_ts.is_some_and(|(tk, mode)| {
                            tk == k
                                && match decoded {
                                    DecodedVal::Int(n) => event_ts_matches(ts, n, mode),
                                    DecodedVal::LocalStr(lid) => {
                                        event_ts_str_matches(ts, local_strs.get(lid), mode)
                                    }
                                    _ => false,
                                }
                        });
                        if is_common_ts {
                            continue;
                        }
                        let is_common = common_k.iter().enumerate().any(|(ci, &ck)| {
                            ck == k && decoded_eq(common_v[ci].decode(&common_w), decoded)
                        });
                        if is_common {
                            continue;
                        }
                        let packed = match decoded {
                            DecodedVal::GlobalStr(sid) => PackedVal::global_str(sid),
                            DecodedVal::LocalStr(lid) => PackedVal::local_str(lid),
                            DecodedVal::Bool(b) => PackedVal::bool_val(b),
                            DecodedVal::Int(n) => PackedVal::small_int(n).unwrap_or_else(|| {
                                let idx = rw.len() as u32;
                                rw.push(n as u64);
                                PackedVal::wide_int(idx)
                            }),
                            DecodedVal::Float(f) => {
                                let idx = rw.len() as u32;
                                rw.push(f.to_bits());
                                PackedVal::wide_float(idx)
                            }
                            DecodedVal::EventTsStr(_, _) => continue,
                        };
                        rk.push(k);
                        rv.push(packed);
                    }
                    rr.push(rk.len() as u32);
                }
                (rk, rv, rr, rw)
            };

        // 2b. When `common_ts` hoisted RFC3339 strings out of `local_strs`, drop unreferenced
        //     timestamp bytes by rebuilding `local_strs` for only remaining `LocalStr` references.
        if common_ts.is_some_and(|(_, mode)| mode >= 4) {
            let mut new_arena = LocalStrArena::Empty;
            let mut remap = vec![u32::MAX; local_strs.len()];
            let mut remap_val = |pv: &mut PackedVal| {
                if let Some(old_lid) = pv.local_str_id() {
                    let idx = old_lid as usize;
                    let new_lid = if let Some(slot) = remap.get_mut(idx) {
                        if *slot == u32::MAX {
                            *slot = new_arena.push(local_strs.get(old_lid));
                        }
                        *slot
                    } else {
                        new_arena.push(local_strs.get(old_lid))
                    };
                    *pv = PackedVal::local_str(new_lid);
                }
            };
            for pv in &mut common_v {
                remap_val(pv);
            }
            for pv in &mut rem_vals {
                remap_val(pv);
            }
            local_strs = new_arena;
        }
        local_strs.seal();

        // 3. Try 2-byte `PackedVal16` encoding (with EventTs* and per-block int_base deltas).
        let (compact_vals, final_wide) = if rem_vals.is_empty() {
            (CompactVals::Empty, Vec::new())
        } else if let Some((v16, int_base, w16)) =
            try_encode_v16(&rem_vals, &rem_ranges, &rem_wide, base_ts_ns, entries)
        {
            let bytes_v16 = v16.len() * 2 + w16.len() * 8;
            let bytes_v32 = rem_vals.len() * 4 + rem_wide.len() * 8;
            if bytes_v16 < bytes_v32 {
                (
                    CompactVals::V16 {
                        vals: v16.into_boxed_slice(),
                        int_base,
                    },
                    w16,
                )
            } else {
                (CompactVals::V32(rem_vals.into_boxed_slice()), rem_wide)
            }
        } else {
            (CompactVals::V32(rem_vals.into_boxed_slice()), rem_wide)
        };

        // 4. Compact keys & ranges (zero-byte `FixedStride` + deduplicated schema when uniform).
        let compact_ranges = pack_ranges(rem_ranges, num_events);
        let compact_keys = pack_event_keys(rem_keys, &compact_ranges);
        let common_keys = pack_keys(common_k);

        *self = Self::Sealed {
            common_keys,
            common_vals: common_v.into_boxed_slice(),
            common_wide: common_w.into_boxed_slice(),
            common_ts,
            keys: compact_keys,
            vals: compact_vals,
            ranges: compact_ranges,
            wide_nums: final_wide.into_boxed_slice(),
            local_strs,
        };
    }

    pub fn clear(&mut self) {
        *self = Self::Evicted;
    }

    /// Visit every stored facet on `slot` (both block-common and per-event).
    #[inline]
    pub fn visit_slot(&self, slot: usize, event_ts_ns: i64, mut f: impl FnMut(u16, DecodedVal)) {
        match self {
            Self::Open {
                keys,
                vals,
                ranges,
                wide_nums,
                ..
            } => {
                let Some(&a) = ranges.get(slot) else {
                    return;
                };
                let Some(&b) = ranges.get(slot + 1) else {
                    return;
                };
                for i in (a as usize)..(b as usize) {
                    f(keys[i], vals[i].decode(wide_nums));
                }
            }
            Self::Sealed {
                common_keys,
                common_vals,
                common_wide,
                common_ts,
                keys,
                vals,
                ranges,
                wide_nums,
                ..
            } => {
                for i in 0..common_keys.len() {
                    f(common_keys.get(i), common_vals[i].decode(common_wide));
                }
                if let Some((tkid, mode)) = *common_ts {
                    f(tkid, event_ts_decoded(event_ts_ns, mode));
                }
                let Some((a, b)) = ranges.range(slot) else {
                    return;
                };
                match vals {
                    CompactVals::Empty => {}
                    CompactVals::V16 { vals, int_base } => {
                        for i in a..b {
                            f(
                                keys.get(i),
                                vals[i].decode(event_ts_ns, *int_base, wide_nums),
                            );
                        }
                    }
                    CompactVals::V32(vals) => {
                        for i in a..b {
                            f(keys.get(i), vals[i].decode(wide_nums));
                        }
                    }
                }
            }
            Self::Evicted => {}
        }
    }

    /// Visit every stored facet across all slots in this block (used on block eviction).
    pub fn visit_all_pairs(
        &self,
        base_ts_ns: i64,
        entries: &BlockEntries,
        mut f: impl FnMut(u16, DecodedVal),
    ) {
        match self {
            Self::Open {
                keys,
                vals,
                wide_nums,
                ..
            } => {
                for i in 0..keys.len() {
                    f(keys[i], vals[i].decode(wide_nums));
                }
            }
            Self::Sealed {
                common_keys,
                common_vals,
                common_wide,
                common_ts,
                keys,
                vals,
                ranges,
                wide_nums,
                ..
            } => {
                for i in 0..common_keys.len() {
                    f(common_keys.get(i), common_vals[i].decode(common_wide));
                }
                let n = entries.len();
                for slot in 0..n {
                    let ts = base_ts_ns.saturating_add(entries.ts_delta_ns(slot).unwrap_or(0));
                    if let Some((tkid, mode)) = *common_ts {
                        f(tkid, event_ts_decoded(ts, mode));
                    }
                    let Some((a, b)) = ranges.range(slot) else {
                        continue;
                    };
                    match vals {
                        CompactVals::Empty => {}
                        CompactVals::V16 { vals, int_base } => {
                            for i in a..b {
                                f(keys.get(i), vals[i].decode(ts, *int_base, wide_nums));
                            }
                        }
                        CompactVals::V32(vals) => {
                            for i in a..b {
                                f(keys.get(i), vals[i].decode(wide_nums));
                            }
                        }
                    }
                }
            }
            Self::Evicted => {}
        }
    }

    #[inline]
    pub fn local_str(&self, lid: u32) -> &str {
        match self {
            Self::Open { local_strs, .. } | Self::Sealed { local_strs, .. } => local_strs.get(lid),
            Self::Evicted => "",
        }
    }
}

fn event_ts_mode(ts_ns: i64, val: i64) -> u8 {
    if ts_ns <= 0 {
        return 0;
    }
    if ts_ns % 1_000_000 == 0 && val == ts_ns / 1_000_000 {
        1
    } else if ts_ns % 1_000_000_000 == 0 && val == ts_ns / 1_000_000_000 {
        2
    } else if val == ts_ns {
        3
    } else {
        0
    }
}

fn event_ts_matches(ts_ns: i64, val: i64, mode: u8) -> bool {
    match mode {
        1 => ts_ns % 1_000_000 == 0 && val == ts_ns / 1_000_000,
        2 => ts_ns % 1_000_000_000 == 0 && val == ts_ns / 1_000_000_000,
        3 => val == ts_ns,
        _ => false,
    }
}

fn event_ts_str_mode(ts_ns: i64, s: &str) -> u8 {
    if ts_ns <= 0 || !s.ends_with('Z') {
        return 0;
    }
    let mode = match s.len() {
        20 if ts_ns % 1_000_000_000 == 0 => 4,
        24 if ts_ns % 1_000_000 == 0 => 5,
        27 if ts_ns % 1_000 == 0 => 6,
        30 => 7,
        _ => return 0,
    };
    let mut buf = [0u8; 32];
    if format_event_ts_utc(ts_ns, mode, &mut buf) == s {
        mode
    } else {
        0
    }
}

fn event_ts_str_matches(ts_ns: i64, s: &str, mode: u8) -> bool {
    if mode < 4 || ts_ns <= 0 {
        return false;
    }
    let expected_len = match mode {
        4 => 20,
        5 => 24,
        6 => 27,
        7 => 30,
        _ => return false,
    };
    if s.len() != expected_len {
        return false;
    }
    let mut buf = [0u8; 32];
    format_event_ts_utc(ts_ns, mode, &mut buf) == s
}

fn event_ts_decoded(ts_ns: i64, mode: u8) -> DecodedVal {
    match mode {
        1 => DecodedVal::Int(ts_ns / 1_000_000),
        2 => DecodedVal::Int(ts_ns / 1_000_000_000),
        3 => DecodedVal::Int(ts_ns),
        4..=7 => DecodedVal::EventTsStr(ts_ns, mode),
        _ => DecodedVal::Int(ts_ns),
    }
}

/// Zero-allocation UTC RFC3339 formatter for `common_ts` string modes (`4` = `Z`, `5` = `.mmmZ`,
/// `6` = `.uuuuuuZ`, `7` = `.nnnnnnnnnZ`). Uses Howard Hinnant's civil-from-days algorithm.
pub(crate) fn format_event_ts_utc(ts_ns: i64, mode: u8, buf: &mut [u8; 32]) -> &str {
    let secs = ts_ns.div_euclid(1_000_000_000);
    let sub = ts_ns.rem_euclid(1_000_000_000) as u32;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400) as u32;
    let hour = tod / 3_600;
    let min = (tod % 3_600) / 60;
    let sec = tod % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if month <= 2 { y + 1 } else { y };
    if !(0..=9999).contains(&year) {
        return "";
    }
    let y4 = year as u32;
    buf[0] = b'0' + (y4 / 1000) as u8;
    buf[1] = b'0' + ((y4 / 100) % 10) as u8;
    buf[2] = b'0' + ((y4 / 10) % 10) as u8;
    buf[3] = b'0' + (y4 % 10) as u8;
    buf[4] = b'-';
    buf[5] = b'0' + (month / 10) as u8;
    buf[6] = b'0' + (month % 10) as u8;
    buf[7] = b'-';
    buf[8] = b'0' + (day / 10) as u8;
    buf[9] = b'0' + (day % 10) as u8;
    buf[10] = b'T';
    buf[11] = b'0' + (hour / 10) as u8;
    buf[12] = b'0' + (hour % 10) as u8;
    buf[13] = b':';
    buf[14] = b'0' + (min / 10) as u8;
    buf[15] = b'0' + (min % 10) as u8;
    buf[16] = b':';
    buf[17] = b'0' + (sec / 10) as u8;
    buf[18] = b'0' + (sec % 10) as u8;
    let len = match mode {
        4 => {
            buf[19] = b'Z';
            20
        }
        5 => {
            let ms = sub / 1_000_000;
            buf[19] = b'.';
            buf[20] = b'0' + (ms / 100) as u8;
            buf[21] = b'0' + ((ms / 10) % 10) as u8;
            buf[22] = b'0' + (ms % 10) as u8;
            buf[23] = b'Z';
            24
        }
        6 => {
            let mut us = sub / 1_000;
            buf[19] = b'.';
            for i in (20..26).rev() {
                buf[i] = b'0' + (us % 10) as u8;
                us /= 10;
            }
            buf[26] = b'Z';
            27
        }
        7 => {
            let mut ns = sub;
            buf[19] = b'.';
            for i in (20..29).rev() {
                buf[i] = b'0' + (ns % 10) as u8;
                ns /= 10;
            }
            buf[29] = b'Z';
            30
        }
        _ => return "",
    };
    std::str::from_utf8(&buf[..len]).unwrap_or("")
}

fn decoded_eq(a: DecodedVal, b: DecodedVal) -> bool {
    match (a, b) {
        (DecodedVal::GlobalStr(x), DecodedVal::GlobalStr(y)) => x == y,
        (DecodedVal::LocalStr(x), DecodedVal::LocalStr(y)) => x == y,
        (DecodedVal::Int(x), DecodedVal::Int(y)) => x == y,
        (DecodedVal::Float(x), DecodedVal::Float(y)) => x.to_bits() == y.to_bits(),
        (DecodedVal::Bool(x), DecodedVal::Bool(y)) => x == y,
        _ => false,
    }
}

fn pack_keys(keys: Vec<u16>) -> CompactKeys {
    if keys.is_empty() {
        CompactKeys::Empty
    } else if keys.iter().all(|&k| k <= u16::from(u8::MAX)) {
        let narrow: Vec<u8> = keys.iter().map(|&k| k as u8).collect();
        CompactKeys::U8(narrow.into_boxed_slice())
    } else {
        CompactKeys::U16(keys.into_boxed_slice())
    }
}

fn pack_event_keys(keys: Vec<u16>, ranges: &CompactRanges) -> CompactKeys {
    if let CompactRanges::FixedStride { stride, count } = *ranges {
        let s = usize::from(stride);
        let n = usize::from(count);
        if s > 0 && n >= 2 && keys.len() == s * n {
            let schema = &keys[..s];
            if (1..n).all(|slot| &keys[slot * s..(slot + 1) * s] == schema) {
                return if schema.iter().all(|&k| k <= u16::from(u8::MAX)) {
                    let narrow: Vec<u8> = schema.iter().map(|&k| k as u8).collect();
                    CompactKeys::RepeatedU8(narrow.into_boxed_slice())
                } else {
                    CompactKeys::RepeatedU16(schema.to_vec().into_boxed_slice())
                };
            }
        }
    }
    pack_keys(keys)
}

fn pack_ranges(ranges: Vec<u32>, num_events: usize) -> CompactRanges {
    let total = ranges.last().copied().unwrap_or(0) as usize;
    if total == 0 {
        return CompactRanges::Empty;
    }
    if num_events > 0 && num_events <= usize::from(u16::MAX) {
        let stride = ranges[1].saturating_sub(ranges[0]);
        if stride <= u32::from(u16::MAX)
            && (0..num_events).all(|s| ranges[s + 1].saturating_sub(ranges[s]) == stride)
        {
            return CompactRanges::FixedStride {
                stride: stride as u16,
                count: num_events as u16,
            };
        }
    }
    if total <= usize::from(u16::MAX) {
        let narrow: Vec<u16> = ranges.iter().map(|&r| r as u16).collect();
        CompactRanges::U16(narrow.into_boxed_slice())
    } else {
        CompactRanges::U32(ranges.into_boxed_slice())
    }
}

fn try_encode_v16(
    vals: &[PackedVal],
    ranges: &[u32],
    wide_nums: &[u64],
    base_ts_ns: i64,
    entries: &BlockEntries,
) -> Option<(Vec<PackedVal16>, i64, Vec<u64>)> {
    let num_events = ranges.len().saturating_sub(1);
    // Pick `int_base` from the first non-i14, non-EventTs integer in this block.
    let mut int_base = 0i64;
    'find_base: for slot in 0..num_events {
        let a = ranges[slot] as usize;
        let b = ranges[slot + 1] as usize;
        let ts = base_ts_ns.saturating_add(entries.ts_delta_ns(slot).unwrap_or(0));
        for &pv in &vals[a..b] {
            if let DecodedVal::Int(n) = pv.decode(wide_nums) {
                let is_ts = ts > 0
                    && ((ts % 1_000_000 == 0 && n == ts / 1_000_000)
                        || (ts % 1_000_000_000 == 0 && n == ts / 1_000_000_000)
                        || n == ts);
                if !is_ts && !(SMALL14_MIN..=SMALL14_MAX).contains(&n) {
                    int_base = n;
                    break 'find_base;
                }
            }
        }
    }

    let mut out = Vec::with_capacity(vals.len());
    let mut new_wide = Vec::new();
    for slot in 0..num_events {
        let a = ranges[slot] as usize;
        let b = ranges[slot + 1] as usize;
        let ts = base_ts_ns.saturating_add(entries.ts_delta_ns(slot).unwrap_or(0));
        for &pv in &vals[a..b] {
            let decoded = pv.decode(wide_nums);
            let p16 = PackedVal16::encode(decoded, ts, int_base, &mut new_wide)?;
            out.push(p16);
        }
    }
    Some((out, int_base, new_wide))
}

// ---------------------------------------------------------------------------
// Compact 64-bit hashed correlation table (flat intrusive linked-list slab)
// ---------------------------------------------------------------------------

const CORR_MULTI_BIT: u32 = 0x8000_0000;
const CORR_IDX_MASK: u32 = 0x7FFF_FFFF;
const CORR_NONE: u32 = u32::MAX;

pub(crate) fn hash_str64(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub(crate) struct CorrelationMap {
    /// High bit 0 => single inline event ID (`< 2^31`).
    /// High bit 1 => head node index `(v & 0x7FFF_FFFF)` into `nodes`.
    slots: HashMap<u64, u32>,
    /// Flat intrusive chain nodes: `(event_id, next_idx)` (`CORR_NONE` = tail).
    /// Prepended on insert so head holds the most recent event ID.
    nodes: Vec<(u32, u32)>,
    free_nodes: Vec<u32>,
}

impl CorrelationMap {
    pub fn new() -> Self {
        Self {
            slots: HashMap::new(),
            nodes: Vec::new(),
            free_nodes: Vec::new(),
        }
    }

    pub fn insert(&mut self, value: &str, event_id: u32) {
        let h = hash_str64(value);
        let existing = self.slots.get(&h).copied();
        match existing {
            None => {
                if event_id < CORR_MULTI_BIT {
                    self.slots.insert(h, event_id);
                } else {
                    let head = self.alloc_node(event_id, CORR_NONE);
                    self.slots.insert(h, CORR_MULTI_BIT | head);
                }
            }
            Some(raw) if raw & CORR_MULTI_BIT != 0 => {
                let head = raw & CORR_IDX_MASK;
                if self.nodes[head as usize].0 == event_id {
                    return;
                }
                let new_head = self.alloc_node(event_id, head);
                self.slots.insert(h, CORR_MULTI_BIT | new_head);
            }
            Some(raw) if raw != event_id => {
                let tail = self.alloc_node(raw, CORR_NONE);
                let head = self.alloc_node(event_id, tail);
                self.slots.insert(h, CORR_MULTI_BIT | head);
            }
            Some(_) => {}
        }
    }

    fn alloc_node(&mut self, event_id: u32, next: u32) -> u32 {
        if let Some(idx) = self.free_nodes.pop() {
            self.nodes[idx as usize] = (event_id, next);
            idx
        } else {
            let idx = self.nodes.len() as u32;
            self.nodes.push((event_id, next));
            idx
        }
    }

    pub fn candidates(&self, value: &str) -> Vec<u32> {
        let h = hash_str64(value);
        match self.slots.get(&h).copied() {
            None => Vec::new(),
            Some(raw) if raw & CORR_MULTI_BIT != 0 => {
                let mut out = Vec::new();
                let mut cur = raw & CORR_IDX_MASK;
                while cur != CORR_NONE {
                    let (eid, next) = self.nodes[cur as usize];
                    out.push(eid);
                    cur = next;
                }
                out.reverse();
                out
            }
            Some(single) => vec![single],
        }
    }

    pub fn prune_hash_range(&mut self, hash: u64, first_id: u32, last_id: u32) {
        let Some(&raw) = self.slots.get(&hash) else {
            return;
        };
        if raw & CORR_MULTI_BIT == 0 {
            if raw >= first_id && raw < last_id {
                self.slots.remove(&hash);
            }
            return;
        }
        let mut head = raw & CORR_IDX_MASK;
        let mut prev = CORR_NONE;
        let mut cur = head;
        while cur != CORR_NONE {
            let (eid, next) = self.nodes[cur as usize];
            if eid >= first_id && eid < last_id {
                if prev == CORR_NONE {
                    head = next;
                } else {
                    self.nodes[prev as usize].1 = next;
                }
                self.free_nodes.push(cur);
            } else {
                prev = cur;
            }
            cur = next;
        }
        if head == CORR_NONE {
            self.slots.remove(&hash);
        } else {
            let (sole_id, next) = self.nodes[head as usize];
            if next == CORR_NONE && sole_id < CORR_MULTI_BIT {
                self.free_nodes.push(head);
                self.slots.insert(hash, sole_id);
            } else {
                self.slots.insert(hash, CORR_MULTI_BIT | head);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed16_compacts_losslessly_across_scales_and_falls_back_on_overflow() {
        for scale in [1i64, 1_000, 1_000_000, 1_000_000_000] {
            let mut entries = BlockEntries::new_open(4);
            for i in 0..4i64 {
                entries.push(Packed {
                    ts_delta_ns: i * 1_000 * scale,
                    offset_delta: (i * 120) as u32,
                    byte_len: 120,
                    line_delta: i as u32,
                    template_id: i as u32,
                    span_lines: 1,
                    level: 3,
                    flags: FLAG_TIME_PARSED | FLAG_ELIDED_SOURCE | FLAG_ELIDED_HOST,
                });
            }
            entries.seal();
            assert_eq!(entries.byte_size(), 4 * 16, "scale {scale} should compact");
            for i in 0..4usize {
                let u = entries.get(i).unwrap();
                assert_eq!(u.ts_delta_ns, (i as i64) * 1_000 * scale);
                assert_eq!(u.offset_delta, (i * 120) as u32);
                assert_eq!(u.byte_len, 120);
                assert_eq!(u.level, 3);
                assert_eq!(
                    u.flags,
                    FLAG_TIME_PARSED | FLAG_ELIDED_SOURCE | FLAG_ELIDED_HOST
                );
            }
        }

        let mut wide = BlockEntries::new_open(1);
        wide.push(Packed {
            ts_delta_ns: 0,
            offset_delta: 0,
            byte_len: 100_000,
            line_delta: 0,
            template_id: 0,
            span_lines: 1,
            level: 5,
            flags: FLAG_TIME_PARSED,
        });
        wide.seal();
        assert_eq!(wide.byte_size(), 32);
        assert_eq!(wide.get(0).unwrap().byte_len, 100_000);
    }

    #[test]
    fn packed_val_round_trips_all_types_common_hoisting_and_v16_encoding() {
        let base_ts_ns = 1_794_743_100_000_000_000i64;
        let mut entries = BlockEntries::new_open(2);
        let mut storage = FacetStorage::new_open();
        for slot in 0..2i64 {
            entries.push(Packed {
                ts_delta_ns: slot * 1_000_000,
                offset_delta: (slot * 100) as u32,
                byte_len: 100,
                line_delta: slot as u32,
                template_id: 0,
                span_lines: 1,
                level: 3,
                flags: FLAG_TIME_PARSED,
            });
            let lid = storage.push_local_str("shared-trace");
            let w_ts = storage.push_wide_int((base_ts_ns / 1_000_000) + slot);
            let w_id = storage.push_wide_int(1_000_000 + slot);
            let w_neg = storage.push_wide_int(SMALL_INT_MIN - 1);
            let w_flt = storage.push_wide_float(12.3456);
            let pairs = [
                (0u16, PackedVal::global_str(42)), // common across both events
                (1u16, PackedVal::local_str(lid)), // deduplicated local str + common
                (2u16, PackedVal::small_int(200 + slot).unwrap()),
                (3u16, PackedVal::bool_val(slot == 1)),
                (4u16, w_ts),
                (5u16, w_id),
                (6u16, w_neg),
                (7u16, w_flt),
            ];
            storage.push_event_facets(&pairs);
        }
        entries.seal();
        storage.seal(base_ts_ns, &entries);

        for slot in 0..2usize {
            let ts = base_ts_ns + (slot as i64) * 1_000_000;
            let mut got = HashMap::new();
            storage.visit_slot(slot, ts, |k, v| {
                got.insert(k, v);
            });
            assert_eq!(got.len(), 8);
            match got[&0] {
                DecodedVal::GlobalStr(42) => {}
                other => panic!("k0: {other:?}"),
            }
            match got[&1] {
                DecodedVal::LocalStr(lid) => assert_eq!(storage.local_str(lid), "shared-trace"),
                other => panic!("k1: {other:?}"),
            }
            match got[&2] {
                DecodedVal::Int(v) => assert_eq!(v, 200 + slot as i64),
                other => panic!("k2: {other:?}"),
            }
            match got[&3] {
                DecodedVal::Bool(b) => assert_eq!(b, slot == 1),
                other => panic!("k3: {other:?}"),
            }
            match got[&4] {
                DecodedVal::Int(v) => assert_eq!(v, base_ts_ns / 1_000_000 + slot as i64),
                other => panic!("k4: {other:?}"),
            }
            match got[&5] {
                DecodedVal::Int(v) => assert_eq!(v, 1_000_000 + slot as i64),
                other => panic!("k5: {other:?}"),
            }
            match got[&6] {
                DecodedVal::Int(v) => assert_eq!(v, SMALL_INT_MIN - 1),
                other => panic!("k6: {other:?}"),
            }
            match got[&7] {
                DecodedVal::Float(f) => assert!((f - 12.3456).abs() < 1e-9),
                other => panic!("k7: {other:?}"),
            }
        }
    }

    #[test]
    fn correlation_map_handles_single_multi_and_eviction() {
        let mut cmap = CorrelationMap::new();
        cmap.insert("tr-1", 10);
        cmap.insert("tr-2", 20);
        cmap.insert("tr-2", 25);
        cmap.insert("tr-2", 30);
        assert_eq!(cmap.candidates("tr-1"), vec![10]);
        assert_eq!(cmap.candidates("tr-2"), vec![20, 25, 30]);

        cmap.prune_hash_range(hash_str64("tr-1"), 0, 15);
        assert!(cmap.candidates("tr-1").is_empty());

        cmap.prune_hash_range(hash_str64("tr-2"), 15, 26);
        assert_eq!(cmap.candidates("tr-2"), vec![30]);

        cmap.prune_hash_range(hash_str64("tr-2"), 26, 35);
        assert!(cmap.candidates("tr-2").is_empty());
    }

    #[test]
    fn common_ts_hoists_rfc3339_string_timestamps_and_reclaims_local_arena() {
        let mut buf = [0u8; 32];
        let leap = crate::timeutil::parse_time_str("2024-02-29T23:59:59.987654321Z").unwrap();
        assert_eq!(
            format_event_ts_utc(leap, 7, &mut buf),
            "2024-02-29T23:59:59.987654321Z"
        );
        let base_ts_ns = crate::timeutil::parse_time_str("2026-11-15T12:00:00Z").unwrap();
        let mut entries = BlockEntries::new_open(4);
        let mut storage = FacetStorage::new_open();
        for slot in 0..4i64 {
            entries.push(Packed {
                ts_delta_ns: slot * 1_000_000_000,
                offset_delta: (slot as u32) * 80,
                byte_len: 80,
                line_delta: slot as u32,
                template_id: 0,
                span_lines: 1,
                level: 2,
                flags: 0,
            });
            let ts_str = format!("2026-11-15T12:00:0{slot}Z");
            let lid_ts = storage.push_local_str(&ts_str);
            let lid_tr = storage.push_local_str(&format!("tr-{slot}"));
            storage.push_event_facets(&[
                (1, PackedVal::local_str(lid_ts)),
                (2, PackedVal::local_str(lid_tr)),
            ]);
        }
        storage.seal(base_ts_ns, &entries);
        match &storage {
            FacetStorage::Sealed {
                common_ts,
                local_strs,
                ..
            } => {
                assert_eq!(*common_ts, Some((1, 4)));
                // Timestamp strings were reclaimed; only the 4 trace ids remain in `local_strs`.
                assert_eq!(local_strs.len(), 4);
            }
            _ => panic!("expected Sealed"),
        }
        for slot in 0..4usize {
            let ts = base_ts_ns + (slot as i64) * 1_000_000_000;
            let mut got_ts = String::new();
            let mut got_tr = String::new();
            storage.visit_slot(slot, ts, |k, v| match (k, v) {
                (1, DecodedVal::EventTsStr(t, m)) => {
                    let mut b = [0u8; 32];
                    got_ts = format_event_ts_utc(t, m, &mut b).to_string();
                }
                (2, DecodedVal::LocalStr(lid)) => {
                    got_tr = storage.local_str(lid).to_string();
                }
                other => panic!("unexpected: {other:?}"),
            });
            assert_eq!(got_ts, format!("2026-11-15T12:00:0{slot}Z"));
            assert_eq!(got_tr, format!("tr-{slot}"));
        }
    }
}
