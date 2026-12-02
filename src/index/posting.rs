//! Block-aligned sparse bitset postings and minute time buckets for R10.
//!
//! Each `BlockBitmap` stores sorted parallel arrays `(block_seqs: Vec<u32>, masks: Vec<u128>)`
//! aligned 1:1 with `BLOCK_LINES = 128`, avoiding `u128` tuple padding (20 B/block instead of
//! 32 B) and supporting O(1) append, cache-dense merge-join intersection, subtraction, and
//! clean rolling eviction.

use crate::types::Level;
use std::collections::HashMap;

/// Maximum number of distinct Drain template IDs tracked with dedicated bitmaps.
pub const MAX_INDEXED_TEMPLATES: usize = 16_384;
/// Maximum distinct values per facet key before switching that key to `HighCardinality`
/// (dropping its posting map to stay within the R15 memory budget).
pub const MAX_INDEXED_FACET_CARDINALITY: usize = 64;
/// Maximum total `(block_seq, mask)` entries across all values of a single facet key
/// (~1.3 MiB cap per key) before flipping that key to `HighCardinality`.
const MAX_FACET_POSTING_BLOCKS: usize = 65_536;

/// Sparse bitset over `(block_seq, slot_in_block)` pairs (`slot` in `0..128`).
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct BlockBitmap {
    pub block_seqs: Vec<u32>,
    pub masks: Vec<u128>,
}

impl BlockBitmap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.block_seqs.is_empty()
    }

    pub fn block_count(&self) -> usize {
        self.block_seqs.len()
    }

    #[inline]
    pub fn insert(&mut self, block_seq: u32, slot: usize) {
        debug_assert!(slot < 128);
        let bit = 1u128 << slot;
        if let Some(&last) = self.block_seqs.last() {
            if last == block_seq {
                if let Some(m) = self.masks.last_mut() {
                    *m |= bit;
                }
                return;
            }
            if block_seq > last {
                self.block_seqs.push(block_seq);
                self.masks.push(bit);
                return;
            }
        }
        match self.block_seqs.binary_search(&block_seq) {
            Ok(idx) => self.masks[idx] |= bit,
            Err(idx) => {
                self.block_seqs.insert(idx, block_seq);
                self.masks.insert(idx, bit);
            }
        }
    }

    /// Push a whole block mask in ascending `block_seq` order (used when building synthetic
    /// bitmaps from file block lists or unions).
    #[inline]
    pub fn push_block(&mut self, block_seq: u32, mask: u128) {
        if mask == 0 {
            return;
        }
        if let Some(&last) = self.block_seqs.last() {
            if last == block_seq {
                if let Some(m) = self.masks.last_mut() {
                    *m |= mask;
                }
                return;
            }
            if block_seq > last {
                self.block_seqs.push(block_seq);
                self.masks.push(mask);
                return;
            }
        }
        match self.block_seqs.binary_search(&block_seq) {
            Ok(idx) => self.masks[idx] |= mask,
            Err(idx) => {
                self.block_seqs.insert(idx, block_seq);
                self.masks.insert(idx, mask);
            }
        }
    }

    pub fn mask_for_block(&self, block_seq: u32) -> u128 {
        match self.block_seqs.binary_search(&block_seq) {
            Ok(idx) => self.masks[idx],
            Err(_) => 0,
        }
    }

    pub fn prune_before(&mut self, min_block_seq: u32) {
        let cut = self.block_seqs.partition_point(|&s| s < min_block_seq);
        if cut > 0 {
            self.block_seqs.drain(..cut);
            self.masks.drain(..cut);
        }
    }

    pub fn remove_block(&mut self, block_seq: u32) {
        if let Ok(idx) = self.block_seqs.binary_search(&block_seq) {
            self.block_seqs.remove(idx);
            self.masks.remove(idx);
        }
    }

    pub fn intersect(&self, other: &Self, min_block_seq: u32) -> Self {
        let mut out = Self::new();
        let mut i = self.block_seqs.partition_point(|&s| s < min_block_seq);
        let mut j = other.block_seqs.partition_point(|&s| s < min_block_seq);
        let a = &self.block_seqs;
        let b = &other.block_seqs;
        while i < a.len() && j < b.len() {
            let sa = a[i];
            let sb = b[j];
            if sa == sb {
                let m = self.masks[i] & other.masks[j];
                if m != 0 {
                    out.block_seqs.push(sa);
                    out.masks.push(m);
                }
                i += 1;
                j += 1;
            } else if sa < sb {
                i += 1;
            } else {
                j += 1;
            }
        }
        out
    }

    pub fn union_all(parts: &[&Self], min_block_seq: u32) -> Self {
        match parts.len() {
            0 => Self::new(),
            1 => parts[0].slice_from(min_block_seq),
            _ => {
                let mut acc = parts[0].slice_from(min_block_seq);
                for &part in &parts[1..] {
                    acc = acc.union(part, min_block_seq);
                }
                acc
            }
        }
    }

    pub fn slice_from(&self, min_block_seq: u32) -> Self {
        let start = self.block_seqs.partition_point(|&s| s < min_block_seq);
        Self {
            block_seqs: self.block_seqs[start..].to_vec(),
            masks: self.masks[start..].to_vec(),
        }
    }

    pub fn union(&self, other: &Self, min_block_seq: u32) -> Self {
        let mut out = Self::new();
        let mut i = self.block_seqs.partition_point(|&s| s < min_block_seq);
        let mut j = other.block_seqs.partition_point(|&s| s < min_block_seq);
        let a = &self.block_seqs;
        let b = &other.block_seqs;
        while i < a.len() && j < b.len() {
            let sa = a[i];
            let sb = b[j];
            if sa == sb {
                out.block_seqs.push(sa);
                out.masks.push(self.masks[i] | other.masks[j]);
                i += 1;
                j += 1;
            } else if sa < sb {
                out.block_seqs.push(sa);
                out.masks.push(self.masks[i]);
                i += 1;
            } else {
                out.block_seqs.push(sb);
                out.masks.push(other.masks[j]);
                j += 1;
            }
        }
        while i < a.len() {
            out.block_seqs.push(a[i]);
            out.masks.push(self.masks[i]);
            i += 1;
        }
        while j < b.len() {
            out.block_seqs.push(b[j]);
            out.masks.push(other.masks[j]);
            j += 1;
        }
        out
    }

    pub fn subtract_in_place(&mut self, exclude: &Self) {
        if self.is_empty() || exclude.is_empty() {
            return;
        }
        let mut write = 0usize;
        let mut j = 0usize;
        let ex_seqs = &exclude.block_seqs;
        for read in 0..self.block_seqs.len() {
            let seq = self.block_seqs[read];
            while j < ex_seqs.len() && ex_seqs[j] < seq {
                j += 1;
            }
            let mut m = self.masks[read];
            if j < ex_seqs.len() && ex_seqs[j] == seq {
                m &= !exclude.masks[j];
            }
            if m != 0 {
                self.block_seqs[write] = seq;
                self.masks[write] = m;
                write += 1;
            }
        }
        self.block_seqs.truncate(write);
        self.masks.truncate(write);
    }
}

/// Compact hashable facet value key for low-cardinality equality postings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FacetKeyVal {
    GlobalStr(u32),
    Int(i64),
    Bool(bool),
}

pub enum FacetPostings {
    Indexed {
        values: HashMap<FacetKeyVal, BlockBitmap>,
        total_blocks: usize,
    },
    /// Key exceeded cardinality/memory cap or saw unindexed value types (`Float`/`LocalStr`).
    HighCardinality,
}

/// Result of looking up a facet equality predicate in `PostingIndex`.
pub enum FacetPostingLookup<'a> {
    /// Key is fully indexed; `bitmaps` contains all matching value bitmaps (empty => 0 matches).
    Exact(Vec<&'a BlockBitmap>),
    /// Key is not indexed (high cardinality or floats/local strings); caller must scan.
    Unindexed,
}

/// Inverted block-aligned bitmap index for levels, templates, and low-cardinality facets.
pub struct PostingIndex {
    levels: [BlockBitmap; 7],
    templates: Vec<BlockBitmap>,
    facets: HashMap<u16, FacetPostings>,
    evictions_since_prune: usize,
}

impl Default for PostingIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl PostingIndex {
    pub fn new() -> Self {
        Self {
            levels: std::array::from_fn(|_| BlockBitmap::new()),
            templates: Vec::new(),
            facets: HashMap::new(),
            evictions_since_prune: 0,
        }
    }

    pub fn record_event(&mut self, block_seq: u32, slot: usize, level: Level, template_id: u32) {
        self.levels[level as usize].insert(block_seq, slot);
        let tid = template_id as usize;
        if tid < MAX_INDEXED_TEMPLATES {
            if self.templates.len() <= tid {
                self.templates.resize_with(tid + 1, BlockBitmap::new);
            }
            self.templates[tid].insert(block_seq, slot);
        }
    }

    pub fn record_facet(
        &mut self,
        kid: u16,
        val: Option<FacetKeyVal>,
        block_seq: u32,
        slot: usize,
    ) {
        let entry = self
            .facets
            .entry(kid)
            .or_insert_with(|| FacetPostings::Indexed {
                values: HashMap::new(),
                total_blocks: 0,
            });
        let FacetPostings::Indexed {
            values,
            total_blocks,
        } = entry
        else {
            return;
        };
        let Some(fkv) = val else {
            // Unindexable value type (`Float` or `LocalStr`) -> fall back to scan for this key.
            *entry = FacetPostings::HighCardinality;
            return;
        };
        if let Some(bm) = values.get_mut(&fkv) {
            let before = bm.block_count();
            bm.insert(block_seq, slot);
            if bm.block_count() > before {
                *total_blocks += 1;
                if *total_blocks > MAX_FACET_POSTING_BLOCKS {
                    *entry = FacetPostings::HighCardinality;
                }
            }
        } else if values.len() < MAX_INDEXED_FACET_CARDINALITY
            && *total_blocks < MAX_FACET_POSTING_BLOCKS
        {
            let mut bm = BlockBitmap::new();
            bm.insert(block_seq, slot);
            values.insert(fkv, bm);
            *total_blocks += 1;
        } else {
            *entry = FacetPostings::HighCardinality;
        }
    }

    pub fn level_bitmap(&self, level: Level) -> &BlockBitmap {
        &self.levels[level as usize]
    }

    pub fn template_bitmap(&self, template_id: u32) -> Option<&BlockBitmap> {
        let tid = template_id as usize;
        if tid >= MAX_INDEXED_TEMPLATES {
            return None;
        }
        self.templates.get(tid)
    }

    pub fn template_is_indexed(&self, template_id: u32) -> bool {
        (template_id as usize) < MAX_INDEXED_TEMPLATES
    }

    pub fn facet_lookup(
        &self,
        kid: u16,
        expected: &str,
        intern_sid: Option<u32>,
    ) -> FacetPostingLookup<'_> {
        let Some(postings) = self.facets.get(&kid) else {
            return FacetPostingLookup::Exact(Vec::new());
        };
        let FacetPostings::Indexed { values: map, .. } = postings else {
            return FacetPostingLookup::Unindexed;
        };
        let mut hits = Vec::new();
        if let Some(sid) = intern_sid {
            if let Some(bm) = map.get(&FacetKeyVal::GlobalStr(sid)) {
                hits.push(bm);
            }
        }
        if let Ok(i) = expected.parse::<i64>() {
            if let Some(bm) = map.get(&FacetKeyVal::Int(i)) {
                hits.push(bm);
            }
        }
        if expected.eq_ignore_ascii_case("true") {
            if let Some(bm) = map.get(&FacetKeyVal::Bool(true)) {
                hits.push(bm);
            }
        } else if expected.eq_ignore_ascii_case("false") {
            if let Some(bm) = map.get(&FacetKeyVal::Bool(false)) {
                hits.push(bm);
            }
        }
        FacetPostingLookup::Exact(hits)
    }

    /// Remove an evicted block from level bitmaps and periodically prune leading blocks
    /// across all template/facet bitmaps so rolling streams keep posting memory bounded.
    pub fn evict_block(&mut self, block_seq: u32, min_live_block_seq: u32) {
        for bm in &mut self.levels {
            bm.remove_block(block_seq);
        }
        self.evictions_since_prune += 1;
        if self.evictions_since_prune >= 32 {
            self.prune_all_before(min_live_block_seq);
            self.evictions_since_prune = 0;
        }
    }

    pub fn prune_all_before(&mut self, min_live_block_seq: u32) {
        for bm in &mut self.levels {
            bm.prune_before(min_live_block_seq);
        }
        for bm in &mut self.templates {
            bm.prune_before(min_live_block_seq);
        }
        for postings in self.facets.values_mut() {
            if let FacetPostings::Indexed {
                values,
                total_blocks,
            } = postings
            {
                let mut sum = 0usize;
                values.retain(|_, bm| {
                    bm.prune_before(min_live_block_seq);
                    let n = bm.block_count();
                    sum += n;
                    n > 0
                });
                *total_blocks = sum;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_bitmap_set_ops_and_eviction() {
        let mut a = BlockBitmap::new();
        a.insert(0, 1);
        a.insert(0, 64);
        a.insert(2, 5);
        a.insert(5, 127);

        let mut b = BlockBitmap::new();
        b.insert(0, 64);
        b.insert(1, 0);
        b.insert(2, 5);
        b.insert(2, 6);

        let inter = a.intersect(&b, 0);
        assert_eq!(inter.block_seqs, vec![0, 2]);
        assert_eq!(inter.masks, vec![1u128 << 64, 1u128 << 5]);

        let inter_from_1 = a.intersect(&b, 1);
        assert_eq!(inter_from_1.block_seqs, vec![2]);

        let uni = a.union(&b, 0);
        assert_eq!(uni.block_seqs, vec![0, 1, 2, 5]);
        assert_eq!(uni.mask_for_block(0), (1u128 << 1) | (1u128 << 64));

        let mut sub = a.clone();
        sub.subtract_in_place(&b);
        assert_eq!(sub.block_seqs, vec![0, 5]);
        assert_eq!(sub.masks, vec![1u128 << 1, 1u128 << 127]);

        sub.prune_before(5);
        assert_eq!(sub.block_seqs, vec![5]);
    }

    #[test]
    fn facet_postings_cap_and_drop_high_cardinality_keys() {
        let mut idx = PostingIndex::new();
        for i in 0..300i64 {
            idx.record_facet(
                1,
                Some(FacetKeyVal::Int(i)),
                (i / 128) as u32,
                (i % 128) as usize,
            );
        }
        assert!(matches!(
            idx.facet_lookup(1, "42", None),
            FacetPostingLookup::Unindexed
        ));

        // Low-cardinality key stays exact.
        idx.record_facet(2, Some(FacetKeyVal::Int(500)), 0, 3);
        idx.record_facet(2, Some(FacetKeyVal::Int(200)), 0, 4);
        match idx.facet_lookup(2, "500", None) {
            FacetPostingLookup::Exact(bms) => {
                assert_eq!(bms.len(), 1);
                assert_eq!(bms[0].mask_for_block(0), 1u128 << 3);
            }
            FacetPostingLookup::Unindexed => panic!("expected indexed"),
        }
        match idx.facet_lookup(2, "404", None) {
            FacetPostingLookup::Exact(bms) => assert!(bms.is_empty()),
            FacetPostingLookup::Unindexed => panic!("expected indexed"),
        }
    }
}
