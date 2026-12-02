//! Space-Saving heavy-hitter sketch (`k = 256`) for facet top-N counts (R9).
//!
//! Replaces the old first-200 insertion cap:
//! - Exact counts whenever a key has `<= 256` distinct values.
//! - Guaranteed heavy-hitter retention when a key has high cardinality (any value
//!   with frequency `> N / 256` is guaranteed to remain tracked and rank at the top).
//! - Zero heap allocations on hits and steady-state evictions (reuses the evicted
//!   slot's `String` buffer and formats scalar `Int`/`Float`/`Bool` onto a stack buffer).

use crate::index::compact::hash_str64;
use crate::index::FacetRef;
use crate::types::FacetValue;
use std::fmt::Write as _;

pub const FACET_SKETCH_K: usize = 256;
const TABLE_SLOTS: usize = 512;
const TABLE_MASK: usize = TABLE_SLOTS - 1;
const EMPTY: u16 = u16::MAX;

#[derive(Clone, Debug)]
struct Entry {
    value: String,
    hash: u64,
    count: u64,
    error: u64,
}

/// Space-Saving heavy-hitter sketch with fixed capacity `k` (`<= 256`).
pub struct SpaceSaving {
    cap: usize,
    entries: Vec<Entry>,
    /// Open-addressed hash table mapping `hash & TABLE_MASK -> entry index` (`EMPTY` = vacant).
    slots: Box<[u16; TABLE_SLOTS]>,
    min_idx: usize,
}

impl Default for SpaceSaving {
    fn default() -> Self {
        Self::new()
    }
}

impl SpaceSaving {
    pub fn new() -> Self {
        Self::with_capacity(FACET_SKETCH_K)
    }

    pub fn with_capacity(cap: usize) -> Self {
        let cap = cap.clamp(1, FACET_SKETCH_K);
        Self {
            cap,
            entries: Vec::new(),
            slots: Box::new([EMPTY; TABLE_SLOTS]),
            min_idx: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn observe_str(&mut self, value: &str) {
        let hash = hash_str64(value);
        if let Some(idx) = self.find(value, hash) {
            self.entries[idx].count = self.entries[idx].count.saturating_add(1);
            if self.entries.len() == self.cap && idx == self.min_idx {
                self.recompute_min();
            }
            return;
        }
        if self.entries.len() < self.cap {
            let idx = self.entries.len();
            self.entries.push(Entry {
                value: value.to_string(),
                hash,
                count: 1,
                error: 0,
            });
            self.table_insert(idx as u16, hash);
            if self.entries.len() == self.cap {
                self.recompute_min();
            }
            return;
        }
        // Sketch is full: replace the minimum-count entry in place, reusing its String buffer.
        let evict = self.min_idx;
        let old_hash = self.entries[evict].hash;
        self.table_remove(evict as u16, old_hash);
        let prev = self.entries[evict].count;
        let entry = &mut self.entries[evict];
        entry.value.clear();
        entry.value.push_str(value);
        entry.hash = hash;
        entry.error = prev;
        entry.count = prev.saturating_add(1);
        self.table_insert(evict as u16, hash);
        self.recompute_min();
    }

    pub fn observe_facet_value(&mut self, v: &FacetValue) {
        match v {
            FacetValue::Str(s) => self.observe_str(s),
            FacetValue::Int(i) => {
                let mut buf = StackBuf::new();
                let _ = write!(buf, "{i}");
                self.observe_str(buf.as_str());
            }
            FacetValue::Float(f) => {
                let mut buf = StackBuf::new();
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    let _ = write!(buf, "{f:.0}");
                } else {
                    let _ = write!(buf, "{f}");
                }
                self.observe_str(buf.as_str());
            }
            FacetValue::Bool(b) => self.observe_str(if *b { "true" } else { "false" }),
        }
    }

    pub fn observe_facet_ref(&mut self, v: FacetRef<'_>) {
        match v {
            FacetRef::Str(s) => self.observe_str(s),
            FacetRef::Int(i) => {
                let mut buf = StackBuf::new();
                let _ = write!(buf, "{i}");
                self.observe_str(buf.as_str());
            }
            FacetRef::Float(f) => {
                let mut buf = StackBuf::new();
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    let _ = write!(buf, "{f:.0}");
                } else {
                    let _ = write!(buf, "{f}");
                }
                self.observe_str(buf.as_str());
            }
            FacetRef::Bool(b) => self.observe_str(if b { "true" } else { "false" }),
        }
    }

    /// Decrement a tracked value on rolling block eviction, removing it if count reaches 0.
    pub fn decrement_str(&mut self, value: &str) {
        let hash = hash_str64(value);
        let Some(idx) = self.find(value, hash) else {
            return;
        };
        let new_count = self.entries[idx].count.saturating_sub(1);
        self.entries[idx].count = new_count;
        if new_count == 0 {
            self.remove_entry(idx);
        } else if self.entries.len() == self.cap && new_count < self.entries[self.min_idx].count {
            self.min_idx = idx;
        }
    }

    /// Return up to `limit` values sorted by Space-Saving upper-bound `count DESC, value ASC`.
    pub fn top(&self, limit: usize) -> Vec<(String, u64)> {
        let mut vals: Vec<(String, u64)> = self
            .entries
            .iter()
            .filter(|e| e.count > 0)
            .map(|e| (e.value.clone(), e.count))
            .collect();
        vals.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        vals.truncate(limit);
        vals
    }

    #[cfg(test)]
    fn error_of(&self, value: &str) -> Option<u64> {
        let idx = self.find(value, hash_str64(value))?;
        Some(self.entries[idx].error)
    }

    fn find(&self, value: &str, hash: u64) -> Option<usize> {
        let mut pos = (hash as usize) & TABLE_MASK;
        loop {
            let slot = self.slots[pos];
            if slot == EMPTY {
                return None;
            }
            let idx = usize::from(slot);
            let e = &self.entries[idx];
            if e.hash == hash && e.value == value {
                return Some(idx);
            }
            pos = (pos + 1) & TABLE_MASK;
        }
    }

    fn table_insert(&mut self, entry_idx: u16, hash: u64) {
        let mut pos = (hash as usize) & TABLE_MASK;
        while self.slots[pos] != EMPTY {
            pos = (pos + 1) & TABLE_MASK;
        }
        self.slots[pos] = entry_idx;
    }

    fn table_remove(&mut self, entry_idx: u16, hash: u64) {
        let mut pos = (hash as usize) & TABLE_MASK;
        while self.slots[pos] != EMPTY {
            if self.slots[pos] == entry_idx {
                break;
            }
            pos = (pos + 1) & TABLE_MASK;
        }
        if self.slots[pos] == EMPTY {
            return;
        }
        let mut empty = pos;
        let mut cur = (pos + 1) & TABLE_MASK;
        while self.slots[cur] != EMPTY {
            let eidx = usize::from(self.slots[cur]);
            let home = (self.entries[eidx].hash as usize) & TABLE_MASK;
            let dist_cur = cur.wrapping_sub(home) & TABLE_MASK;
            let dist_empty = empty.wrapping_sub(home) & TABLE_MASK;
            if dist_empty < dist_cur {
                self.slots[empty] = self.slots[cur];
                empty = cur;
            }
            cur = (cur + 1) & TABLE_MASK;
        }
        self.slots[empty] = EMPTY;
    }

    fn table_replace_idx(&mut self, old_idx: u16, new_idx: u16, hash: u64) {
        let mut pos = (hash as usize) & TABLE_MASK;
        while self.slots[pos] != EMPTY {
            if self.slots[pos] == old_idx {
                self.slots[pos] = new_idx;
                return;
            }
            pos = (pos + 1) & TABLE_MASK;
        }
    }

    fn remove_entry(&mut self, idx: usize) {
        let removed_hash = self.entries[idx].hash;
        self.table_remove(idx as u16, removed_hash);
        let last = self.entries.len() - 1;
        if idx != last {
            let moved_hash = self.entries[last].hash;
            self.entries.swap(idx, last);
            self.table_replace_idx(last as u16, idx as u16, moved_hash);
        }
        self.entries.pop();
        if !self.entries.is_empty() {
            self.recompute_min();
        } else {
            self.min_idx = 0;
        }
    }

    fn recompute_min(&mut self) {
        let mut best_idx = 0usize;
        let mut best_count = u64::MAX;
        for (i, e) in self.entries.iter().enumerate() {
            if e.count < best_count {
                best_count = e.count;
                best_idx = i;
            }
        }
        self.min_idx = best_idx;
    }
}

struct StackBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackBuf {
    fn new() -> Self {
        Self {
            buf: [0u8; 64],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        let n = bytes.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_counts_when_distinct_at_or_below_k() {
        let mut sketch = SpaceSaving::new();
        for i in 0..256u32 {
            for _ in 0..((i % 5) + 1) {
                sketch.observe_str(&format!("v-{i}"));
            }
        }
        let top = sketch.top(300);
        assert_eq!(top.len(), 256);
        assert_eq!(sketch.error_of("v-4"), Some(0));
        assert_eq!(top[0].1, 5);
    }

    #[test]
    fn late_heavy_hitter_ranks_first_after_thousand_early_uniques() {
        let mut sketch = SpaceSaving::new();
        for i in 0..1_000u32 {
            sketch.observe_str(&format!("early-unique-{i}"));
        }
        for _ in 0..10_000 {
            sketch.observe_str("dominant-late");
        }
        let top = sketch.top(10);
        assert_eq!(top[0].0, "dominant-late");
        assert!(top[0].1 >= 10_000 && top[0].1 <= 10_010, "{top:?}");
        assert!(top[1].1 < 20, "{top:?}");
    }

    #[test]
    fn decrement_prunes_evicted_entries_cleanly() {
        let mut sketch = SpaceSaving::with_capacity(8);
        for _ in 0..3 {
            sketch.observe_str("alpha");
        }
        sketch.observe_str("beta");
        sketch.decrement_str("beta");
        assert_eq!(sketch.top(10), vec![("alpha".to_string(), 3)]);
        for _ in 0..3 {
            sketch.decrement_str("alpha");
        }
        assert!(sketch.is_empty());
        assert!(sketch.top(10).is_empty());
    }
}
