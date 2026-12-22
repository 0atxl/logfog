//! Index-backed query planner and fast block-bitmap evaluator (R10).
//!
//! Combines:
//! 1. Tight `[lo_ns, hi_ns]` time-range folding + per-block time zone maps (`min_ts`/`max_ts`).
//! 2. Cursor block lower bound via binary search on `block_first`.
//! 3. Smallest-first intersection of block-aligned `(block_seq, u128)` bitmaps for
//!    levels, templates, correlation keys, origin facets, and low-cardinality facet equalities.
//! 4. Direct bitmap subtraction for negated indexed predicates.
//! 5. Zero-decode ultra-fast bit draining on interior blocks when all predicates were
//!    resolved by bitmaps, and O(1) direct `(bi, slot)` evaluation for residual checks
//!    (numeric ranges, high-cardinality facets, zero-copy raw-byte substring/regex).

use crate::index::posting::{BlockBitmap, FacetPostingLookup};
use crate::index::{FacetRef, LogIndex};
use crate::parser;
use crate::query::{Cmp, Expr, FieldOp, Pred, Query};
use crate::types::{is_correlation_key, Level};

const ALL_LEVELS: [Level; 7] = [
    Level::Unknown,
    Level::Trace,
    Level::Debug,
    Level::Info,
    Level::Warn,
    Level::Error,
    Level::Fatal,
];

/// Evaluate `q` with optional external time bounds and cursor, returning matching live event IDs
/// in monotonic block/ID order (not guaranteed time-sorted if the index has out-of-order timestamps).
pub fn search_unsorted_since(
    index: &LogIndex,
    q: &Query,
    from_ns: Option<i64>,
    to_ns: Option<i64>,
    min_seq_exclusive: u64,
) -> Vec<u32> {
    if index.is_empty() {
        return Vec::new();
    }

    match &q.expr {
        None => search_conjunction(index, &[], from_ns, to_ns, min_seq_exclusive),
        Some(Expr::Pred(p)) => search_conjunction(index, &[p], from_ns, to_ns, min_seq_exclusive),
        Some(Expr::And(children)) if children.iter().all(|c| matches!(c, Expr::Pred(_))) => {
            let preds: Vec<&Pred> = children
                .iter()
                .map(|c| match c {
                    Expr::Pred(p) => p,
                    _ => unreachable!(),
                })
                .collect();
            search_conjunction(index, &preds, from_ns, to_ns, min_seq_exclusive)
        }
        Some(expr) => search_expr(index, expr, from_ns, to_ns, min_seq_exclusive),
    }
}

fn search_conjunction(
    index: &LogIndex,
    preds: &[&Pred],
    from_ns: Option<i64>,
    to_ns: Option<i64>,
    min_seq_exclusive: u64,
) -> Vec<u32> {
    // 1. Fold all time bounds into a single `[lo_ns, hi_ns]` interval.
    let mut lo_ns = from_ns;
    let mut hi_ns = to_ns;
    for pred in preds {
        match **pred {
            Pred::TimeGte(ns) => lo_ns = Some(lo_ns.map_or(ns, |cur| cur.max(ns))),
            Pred::TimeLte(ns) => hi_ns = Some(hi_ns.map_or(ns, |cur| cur.min(ns))),
            _ => {}
        }
    }
    if let (Some(lo), Some(hi)) = (lo_ns, hi_ns) {
        if lo > hi {
            return Vec::new();
        }
    }

    let min_bi = index.min_block_idx_for_seq(min_seq_exclusive);
    if min_bi >= index.block_count() {
        return Vec::new();
    }
    let min_bseq = index.min_block_seq_for_seq(min_seq_exclusive);

    // 2. Partition non-time predicates into:
    //    - positive indexed bitmaps (for smallest-first intersection)
    //    - negative indexed bitmaps (for direct subtraction)
    //    - residual per-slot predicates (facets first, then text, then regex)
    let mut pos_bitmaps: Vec<BlockBitmap> = Vec::new();
    let mut neg_bitmaps: Vec<BlockBitmap> = Vec::new();
    let mut residual_facets: Vec<ResidualPred<'_>> = Vec::new();
    let mut residual_text: Vec<ResidualPred<'_>> = Vec::new();
    let mut residual_regex: Vec<ResidualPred<'_>> = Vec::new();

    for &pred in preds {
        match pred {
            Pred::TimeGte(_) | Pred::TimeLte(_) => {}
            Pred::Level { cmp, level, neg } => {
                let matching: Vec<&BlockBitmap> = ALL_LEVELS
                    .iter()
                    .copied()
                    .filter(|&lv| level_cmp(lv, *cmp, *level))
                    .map(|lv| index.postings.level_bitmap(lv))
                    .filter(|bm| !bm.is_empty())
                    .collect();
                if !*neg {
                    if matching.is_empty() {
                        return Vec::new();
                    }
                    pos_bitmaps.push(BlockBitmap::union_all(&matching, min_bseq));
                } else if !matching.is_empty() {
                    neg_bitmaps.push(BlockBitmap::union_all(&matching, min_bseq));
                }
            }
            Pred::Template { id, neg } => {
                if index.postings.template_is_indexed(*id) {
                    let bm = index.postings.template_bitmap(*id);
                    if !*neg {
                        match bm {
                            Some(b) if !b.is_empty() => pos_bitmaps.push(b.slice_from(min_bseq)),
                            _ => return Vec::new(),
                        }
                    } else if let Some(b) = bm {
                        if !b.is_empty() {
                            neg_bitmaps.push(b.slice_from(min_bseq));
                        }
                    }
                } else {
                    residual_facets.push(ResidualPred::Template { id: *id, neg: *neg });
                }
            }
            Pred::Field { key, op, neg } => {
                let kid = index.key_id_of(key);
                let is_origin = matches!(key.as_str(), "source" | "host" | "service");
                if let FieldOp::Eq(expected) = op {
                    if is_correlation_key(key) {
                        let bm = index.correlation_bitmap(expected, min_bseq);
                        if !*neg {
                            if bm.is_empty() {
                                return Vec::new();
                            }
                            pos_bitmaps.push(bm);
                            // Verify exact key name (e.g. `trace_id:abc` vs `req_id:abc`).
                            residual_facets.push(ResidualPred::Field {
                                key: key.as_str(),
                                kid,
                                op,
                                neg: false,
                            });
                        } else {
                            residual_facets.push(ResidualPred::Field {
                                key: key.as_str(),
                                kid,
                                op,
                                neg: true,
                            });
                        }
                        continue;
                    }
                    if is_origin {
                        let (mut origin_bm, has_override) =
                            index.origin_blocks_bitmap(key, expected, min_bseq);
                        let posting_exact = if let Some(k) = kid {
                            match index.postings.facet_lookup(
                                k,
                                expected,
                                index.intern_get(expected),
                            ) {
                                FacetPostingLookup::Exact(bms) => {
                                    if !bms.is_empty() {
                                        let extra = BlockBitmap::union_all(&bms, min_bseq);
                                        origin_bm = origin_bm.union(&extra, min_bseq);
                                    }
                                    true
                                }
                                FacetPostingLookup::Unindexed => false,
                            }
                        } else {
                            true
                        };
                        if posting_exact {
                            if !*neg {
                                if origin_bm.is_empty() {
                                    return Vec::new();
                                }
                                pos_bitmaps.push(origin_bm);
                                if has_override {
                                    residual_facets.push(ResidualPred::Field {
                                        key: key.as_str(),
                                        kid,
                                        op,
                                        neg: false,
                                    });
                                }
                            } else if !has_override && !index.any_file_has_origin_override(key) {
                                if !origin_bm.is_empty() {
                                    neg_bitmaps.push(origin_bm);
                                }
                            } else {
                                residual_facets.push(ResidualPred::Field {
                                    key: key.as_str(),
                                    kid,
                                    op,
                                    neg: true,
                                });
                            }
                            continue;
                        }
                    } else if let Some(k) = kid {
                        if let FacetPostingLookup::Exact(bms) =
                            index
                                .postings
                                .facet_lookup(k, expected, index.intern_get(expected))
                        {
                            if !*neg {
                                if bms.is_empty() {
                                    return Vec::new();
                                }
                                pos_bitmaps.push(BlockBitmap::union_all(&bms, min_bseq));
                            } else if !bms.is_empty() {
                                neg_bitmaps.push(BlockBitmap::union_all(&bms, min_bseq));
                            }
                            continue;
                        }
                    } else {
                        // Key does not exist anywhere in the index.
                        if !*neg {
                            return Vec::new();
                        }
                        continue;
                    }
                } else if kid.is_none() && !is_origin {
                    if !*neg {
                        return Vec::new();
                    }
                    continue;
                }
                residual_facets.push(ResidualPred::Field {
                    key: key.as_str(),
                    kid,
                    op,
                    neg: *neg,
                });
            }
            Pred::Text { needle, neg } => {
                residual_text.push(ResidualPred::Text {
                    needle: needle.as_str(),
                    neg: *neg,
                });
            }
            Pred::Regex { re, neg } => {
                residual_regex.push(ResidualPred::Regex { re, neg: *neg });
            }
        }
    }

    let mut residuals = residual_facets;
    residuals.extend(residual_text);
    residuals.extend(residual_regex);

    // 3. Intersect positive bitmaps smallest-first and subtract negative bitmaps.
    let mut out = Vec::new();
    if !pos_bitmaps.is_empty() {
        pos_bitmaps.sort_by_key(BlockBitmap::block_count);
        let mut iter = pos_bitmaps.into_iter();
        let mut cand = iter.next().unwrap();
        for next in iter {
            cand = cand.intersect(&next, min_bseq);
            if cand.is_empty() {
                return Vec::new();
            }
        }
        for neg in &neg_bitmaps {
            cand.subtract_in_place(neg);
            if cand.is_empty() {
                return Vec::new();
            }
        }
        for (&bseq, &raw_mask) in cand.block_seqs.iter().zip(cand.masks.iter()) {
            let Some(meta) = index.block_meta_by_seq(bseq) else {
                continue;
            };
            if meta.evicted || !index.block_overlaps_time(meta.bi, lo_ns, hi_ns) {
                continue;
            }
            let mask = raw_mask & meta.full_mask;
            if mask != 0 {
                eval_block(
                    index,
                    meta.bi,
                    meta.first_id,
                    meta.base_offset,
                    meta.min_retained_offset,
                    mask,
                    lo_ns,
                    hi_ns,
                    min_seq_exclusive,
                    &residuals,
                    &mut out,
                );
            }
        }
    } else {
        // No positive indexed bitmap: scan only live blocks overlapping `[lo_ns, hi_ns]` and cursor.
        let base_seq = index.block_seq_base_u32();
        for bi in min_bi..index.block_count() {
            let meta = index.block_meta_at(bi);
            if meta.evicted || !index.block_overlaps_time(bi, lo_ns, hi_ns) {
                continue;
            }
            let bseq = base_seq.saturating_add(bi as u32);
            let mut mask = meta.full_mask;
            for neg in &neg_bitmaps {
                mask &= !neg.mask_for_block(bseq);
                if mask == 0 {
                    break;
                }
            }
            if mask != 0 {
                eval_block(
                    index,
                    bi,
                    meta.first_id,
                    meta.base_offset,
                    meta.min_retained_offset,
                    mask,
                    lo_ns,
                    hi_ns,
                    min_seq_exclusive,
                    &residuals,
                    &mut out,
                );
            }
        }
    }
    out
}

enum CompiledExpr<'a> {
    Pred(CompiledPred<'a>),
    And(Vec<CompiledExpr<'a>>),
    Or(Vec<CompiledExpr<'a>>),
    Not(Box<CompiledExpr<'a>>),
}

enum CompiledPred<'a> {
    Level {
        cmp: Cmp,
        level: Level,
        neg: bool,
    },
    Template {
        id: u32,
        neg: bool,
    },
    Field {
        key: &'a str,
        kid: Option<u16>,
        op: &'a FieldOp,
        neg: bool,
    },
    Text {
        needle: &'a str,
        neg: bool,
    },
    Regex {
        re: &'a regex::Regex,
        neg: bool,
    },
    TimeGte(i64),
    TimeLte(i64),
}

enum CandSet {
    All,
    Exact(BlockBitmap),
    Superset(BlockBitmap),
}

fn search_expr(
    index: &LogIndex,
    root: &Expr,
    from_ns: Option<i64>,
    to_ns: Option<i64>,
    min_seq_exclusive: u64,
) -> Vec<u32> {
    // Hoist direct top-level time bounds into `[lo_ns, hi_ns]` for zone-map pruning.
    let mut lo_ns = from_ns;
    let mut hi_ns = to_ns;
    let top_exprs: Vec<&Expr> = match root {
        Expr::And(children) => {
            let mut rest = Vec::with_capacity(children.len());
            for child in children {
                match child {
                    Expr::Pred(Pred::TimeGte(ns)) => {
                        lo_ns = Some(lo_ns.map_or(*ns, |cur| cur.max(*ns)));
                    }
                    Expr::Pred(Pred::TimeLte(ns)) => {
                        hi_ns = Some(hi_ns.map_or(*ns, |cur| cur.min(*ns)));
                    }
                    other => rest.push(other),
                }
            }
            rest
        }
        other => vec![other],
    };
    if let (Some(lo), Some(hi)) = (lo_ns, hi_ns) {
        if lo > hi {
            return Vec::new();
        }
    }
    if top_exprs.is_empty() {
        return search_conjunction(index, &[], lo_ns, hi_ns, min_seq_exclusive);
    }

    let min_bi = index.min_block_idx_for_seq(min_seq_exclusive);
    if min_bi >= index.block_count() {
        return Vec::new();
    }
    let min_bseq = index.min_block_seq_for_seq(min_seq_exclusive);

    let compiled = if top_exprs.len() == 1 {
        compile_expr(index, top_exprs[0])
    } else {
        CompiledExpr::And(
            top_exprs
                .into_iter()
                .map(|e| compile_expr(index, e))
                .collect(),
        )
    };

    let cand = plan_cand_inner(index, &compiled, min_bseq, false);
    let mut out = Vec::new();
    match cand {
        CandSet::Exact(bm) => {
            for (&bseq, &raw_mask) in bm.block_seqs.iter().zip(bm.masks.iter()) {
                let Some(meta) = index.block_meta_by_seq(bseq) else {
                    continue;
                };
                if meta.evicted || !index.block_overlaps_time(meta.bi, lo_ns, hi_ns) {
                    continue;
                }
                let mask = raw_mask & meta.full_mask;
                if mask != 0 {
                    eval_block_expr(
                        index,
                        meta.bi,
                        meta.first_id,
                        meta.base_offset,
                        meta.min_retained_offset,
                        mask,
                        lo_ns,
                        hi_ns,
                        min_seq_exclusive,
                        None,
                        &mut out,
                    );
                }
            }
        }
        CandSet::Superset(bm) => {
            for (&bseq, &raw_mask) in bm.block_seqs.iter().zip(bm.masks.iter()) {
                let Some(meta) = index.block_meta_by_seq(bseq) else {
                    continue;
                };
                if meta.evicted || !index.block_overlaps_time(meta.bi, lo_ns, hi_ns) {
                    continue;
                }
                let mask = raw_mask & meta.full_mask;
                if mask != 0 {
                    eval_block_expr(
                        index,
                        meta.bi,
                        meta.first_id,
                        meta.base_offset,
                        meta.min_retained_offset,
                        mask,
                        lo_ns,
                        hi_ns,
                        min_seq_exclusive,
                        Some(&compiled),
                        &mut out,
                    );
                }
            }
        }
        CandSet::All => {
            for bi in min_bi..index.block_count() {
                let meta = index.block_meta_at(bi);
                if meta.evicted || !index.block_overlaps_time(bi, lo_ns, hi_ns) {
                    continue;
                }
                let mask = meta.full_mask;
                if mask != 0 {
                    eval_block_expr(
                        index,
                        bi,
                        meta.first_id,
                        meta.base_offset,
                        meta.min_retained_offset,
                        mask,
                        lo_ns,
                        hi_ns,
                        min_seq_exclusive,
                        Some(&compiled),
                        &mut out,
                    );
                }
            }
        }
    }
    out
}

fn compile_expr<'a>(index: &LogIndex, expr: &'a Expr) -> CompiledExpr<'a> {
    match expr {
        Expr::Pred(p) => CompiledExpr::Pred(match p {
            Pred::Level { cmp, level, neg } => CompiledPred::Level {
                cmp: *cmp,
                level: *level,
                neg: *neg,
            },
            Pred::Template { id, neg } => CompiledPred::Template { id: *id, neg: *neg },
            Pred::Field { key, op, neg } => CompiledPred::Field {
                key: key.as_str(),
                kid: index.key_id_of(key),
                op,
                neg: *neg,
            },
            Pred::Text { needle, neg } => CompiledPred::Text {
                needle: needle.as_str(),
                neg: *neg,
            },
            Pred::Regex { re, neg } => CompiledPred::Regex { re, neg: *neg },
            Pred::TimeGte(ns) => CompiledPred::TimeGte(*ns),
            Pred::TimeLte(ns) => CompiledPred::TimeLte(*ns),
        }),
        Expr::And(v) => CompiledExpr::And(v.iter().map(|e| compile_expr(index, e)).collect()),
        Expr::Or(v) => CompiledExpr::Or(v.iter().map(|e| compile_expr(index, e)).collect()),
        Expr::Not(inner) => CompiledExpr::Not(Box::new(compile_expr(index, inner))),
    }
}

fn level_bitmap(index: &LogIndex, cmp: Cmp, level: Level, min_bseq: u32) -> BlockBitmap {
    let matching: Vec<&BlockBitmap> = ALL_LEVELS
        .iter()
        .copied()
        .filter(|&lv| level_cmp(lv, cmp, level))
        .map(|lv| index.postings.level_bitmap(lv))
        .filter(|bm| !bm.is_empty())
        .collect();
    if matching.is_empty() {
        BlockBitmap::new()
    } else {
        BlockBitmap::union_all(&matching, min_bseq)
    }
}

fn positive_field_eq_cand(
    index: &LogIndex,
    key: &str,
    kid: Option<u16>,
    expected: &str,
    min_bseq: u32,
    for_subtract: bool,
) -> CandSet {
    let is_origin = matches!(key, "source" | "host" | "service");
    if is_correlation_key(key) {
        let bm = index.correlation_bitmap(expected, min_bseq);
        if bm.is_empty() {
            return CandSet::Exact(BlockBitmap::new());
        }
        return if for_subtract {
            CandSet::All
        } else {
            CandSet::Superset(bm)
        };
    }
    if is_origin {
        let (mut origin_bm, has_override) = index.origin_blocks_bitmap(key, expected, min_bseq);
        let posting_exact = if let Some(k) = kid {
            match index
                .postings
                .facet_lookup(k, expected, index.intern_get(expected))
            {
                FacetPostingLookup::Exact(bms) => {
                    if !bms.is_empty() {
                        let extra = BlockBitmap::union_all(&bms, min_bseq);
                        origin_bm = origin_bm.union(&extra, min_bseq);
                    }
                    true
                }
                FacetPostingLookup::Unindexed => false,
            }
        } else {
            true
        };
        if posting_exact {
            if origin_bm.is_empty() {
                return CandSet::Exact(BlockBitmap::new());
            }
            if !has_override && !(for_subtract && index.any_file_has_origin_override(key)) {
                return CandSet::Exact(origin_bm);
            }
            return if for_subtract {
                CandSet::All
            } else {
                CandSet::Superset(origin_bm)
            };
        }
        return CandSet::All;
    }
    if let Some(k) = kid {
        match index
            .postings
            .facet_lookup(k, expected, index.intern_get(expected))
        {
            FacetPostingLookup::Exact(bms) => {
                if bms.is_empty() {
                    CandSet::Exact(BlockBitmap::new())
                } else {
                    CandSet::Exact(BlockBitmap::union_all(&bms, min_bseq))
                }
            }
            FacetPostingLookup::Unindexed => CandSet::All,
        }
    } else {
        CandSet::Exact(BlockBitmap::new())
    }
}

fn try_neg_exact(index: &LogIndex, expr: &CompiledExpr<'_>, min_bseq: u32) -> Option<BlockBitmap> {
    match expr {
        CompiledExpr::Not(inner) => match plan_cand_inner(index, inner, min_bseq, true) {
            CandSet::Exact(bm) => Some(bm),
            _ => None,
        },
        CompiledExpr::Pred(pred) => match pred {
            CompiledPred::Level {
                cmp,
                level,
                neg: true,
            } => Some(level_bitmap(index, *cmp, *level, min_bseq)),
            CompiledPred::Template { id, neg: true } if index.postings.template_is_indexed(*id) => {
                Some(
                    index
                        .postings
                        .template_bitmap(*id)
                        .map(|b| b.slice_from(min_bseq))
                        .unwrap_or_default(),
                )
            }
            CompiledPred::Field {
                key,
                kid,
                op: FieldOp::Eq(expected),
                neg: true,
            } => match positive_field_eq_cand(index, key, *kid, expected, min_bseq, true) {
                CandSet::Exact(bm) => Some(bm),
                _ => None,
            },
            CompiledPred::Field {
                key,
                kid: None,
                op: FieldOp::Num(..) | FieldOp::Range(..),
                neg: true,
            } if !matches!(*key, "source" | "host" | "service") => Some(BlockBitmap::new()),
            _ => None,
        },
        _ => None,
    }
}

fn plan_cand_inner(
    index: &LogIndex,
    expr: &CompiledExpr<'_>,
    min_bseq: u32,
    for_subtract: bool,
) -> CandSet {
    match expr {
        CompiledExpr::Pred(pred) => match pred {
            CompiledPred::Level {
                cmp,
                level,
                neg: false,
            } => CandSet::Exact(level_bitmap(index, *cmp, *level, min_bseq)),
            CompiledPred::Template { id, neg: false } => {
                if index.postings.template_is_indexed(*id) {
                    CandSet::Exact(
                        index
                            .postings
                            .template_bitmap(*id)
                            .map(|b| b.slice_from(min_bseq))
                            .unwrap_or_default(),
                    )
                } else {
                    CandSet::All
                }
            }
            CompiledPred::Field {
                key,
                kid,
                op: FieldOp::Eq(expected),
                neg: false,
            } => positive_field_eq_cand(index, key, *kid, expected, min_bseq, for_subtract),
            CompiledPred::Field {
                key,
                kid: None,
                op: FieldOp::Num(..) | FieldOp::Range(..),
                neg: false,
            } if !matches!(*key, "source" | "host" | "service") => {
                CandSet::Exact(BlockBitmap::new())
            }
            _ => CandSet::All,
        },
        CompiledExpr::Or(children) => {
            let mut acc: Option<BlockBitmap> = None;
            let mut all_exact = true;
            for child in children {
                match plan_cand_inner(index, child, min_bseq, for_subtract) {
                    CandSet::All => return CandSet::All,
                    CandSet::Exact(bm) => {
                        if !bm.is_empty() {
                            acc = Some(match acc {
                                None => bm,
                                Some(prev) => prev.union(&bm, min_bseq),
                            });
                        }
                    }
                    CandSet::Superset(bm) => {
                        all_exact = false;
                        if !bm.is_empty() {
                            acc = Some(match acc {
                                None => bm,
                                Some(prev) => prev.union(&bm, min_bseq),
                            });
                        }
                    }
                }
            }
            let bm = acc.unwrap_or_default();
            if all_exact {
                CandSet::Exact(bm)
            } else if for_subtract {
                CandSet::All
            } else {
                CandSet::Superset(bm)
            }
        }
        CompiledExpr::And(children) => {
            let mut pos_bms: Vec<BlockBitmap> = Vec::new();
            let mut neg_bms: Vec<BlockBitmap> = Vec::new();
            let mut all_exact = true;
            for child in children {
                if let Some(ex) = try_neg_exact(index, child, min_bseq) {
                    if !ex.is_empty() {
                        neg_bms.push(ex);
                    }
                    continue;
                }
                match plan_cand_inner(index, child, min_bseq, for_subtract) {
                    CandSet::Exact(bm) => {
                        if bm.is_empty() {
                            return CandSet::Exact(BlockBitmap::new());
                        }
                        pos_bms.push(bm);
                    }
                    CandSet::Superset(bm) => {
                        all_exact = false;
                        if bm.is_empty() {
                            return CandSet::Exact(BlockBitmap::new());
                        }
                        pos_bms.push(bm);
                    }
                    CandSet::All => {
                        all_exact = false;
                    }
                }
            }
            if pos_bms.is_empty() {
                return CandSet::All;
            }
            pos_bms.sort_by_key(BlockBitmap::block_count);
            let mut iter = pos_bms.into_iter();
            let mut cand = iter.next().unwrap();
            for next in iter {
                cand = cand.intersect(&next, min_bseq);
                if cand.is_empty() {
                    return CandSet::Exact(BlockBitmap::new());
                }
            }
            for neg in &neg_bms {
                cand.subtract_in_place(neg);
                if cand.is_empty() {
                    return CandSet::Exact(BlockBitmap::new());
                }
            }
            if all_exact {
                CandSet::Exact(cand)
            } else if for_subtract {
                CandSet::All
            } else {
                CandSet::Superset(cand)
            }
        }
        CompiledExpr::Not(_) => CandSet::All,
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_block_expr(
    index: &LogIndex,
    bi: usize,
    first_id: u32,
    base_offset: u64,
    min_retained_offset: u64,
    mut mask: u128,
    lo_ns: Option<i64>,
    hi_ns: Option<i64>,
    min_seq_exclusive: u64,
    expr: Option<&CompiledExpr<'_>>,
    out: &mut Vec<u32>,
) {
    if u64::from(first_id) < min_seq_exclusive {
        let skip = (min_seq_exclusive - u64::from(first_id)) as u32;
        if skip >= 128 {
            return;
        }
        mask &= !((1u128 << skip) - 1);
        if mask == 0 {
            return;
        }
    }

    let interior_time = index.block_contained_in_time(bi, lo_ns, hi_ns);
    let skip_off_check = base_offset >= min_retained_offset;

    if expr.is_none() && interior_time && skip_off_check {
        while mask != 0 {
            let slot = mask.trailing_zeros();
            out.push(first_id + slot);
            mask &= mask - 1;
        }
        return;
    }

    while mask != 0 {
        let slot = mask.trailing_zeros() as usize;
        mask &= mask - 1;

        if !skip_off_check && index.offset_at(bi, slot) < min_retained_offset {
            continue;
        }
        if !interior_time {
            let ts = index.ts_at(bi, slot);
            if let Some(lo) = lo_ns {
                if ts <= 0 || ts < lo {
                    continue;
                }
            }
            if let Some(hi) = hi_ns {
                if ts <= 0 || ts > hi {
                    continue;
                }
            }
        }
        if let Some(e) = expr {
            let mut cached_text = None;
            if !eval_expr(index, bi, slot, e, &mut cached_text) {
                continue;
            }
        }
        out.push(first_id + slot as u32);
    }
}

fn eval_expr(
    index: &LogIndex,
    bi: usize,
    slot: usize,
    expr: &CompiledExpr<'_>,
    cached_text: &mut Option<String>,
) -> bool {
    match expr {
        CompiledExpr::And(children) => children
            .iter()
            .all(|c| eval_expr(index, bi, slot, c, cached_text)),
        CompiledExpr::Or(children) => children
            .iter()
            .any(|c| eval_expr(index, bi, slot, c, cached_text)),
        CompiledExpr::Not(inner) => !eval_expr(index, bi, slot, inner, cached_text),
        CompiledExpr::Pred(pred) => match pred {
            CompiledPred::Level { cmp, level, neg } => {
                let m = level_cmp(index.level_at(bi, slot), *cmp, *level);
                if *neg {
                    !m
                } else {
                    m
                }
            }
            CompiledPred::Template { id, neg } => {
                let m = index.template_at(bi, slot) == *id;
                if *neg {
                    !m
                } else {
                    m
                }
            }
            CompiledPred::Field { key, kid, op, neg } => {
                let m = index.facet_match_at(bi, slot, key, *kid, |v| field_ok_ref(v, op));
                if *neg {
                    !m
                } else {
                    m
                }
            }
            CompiledPred::Text { needle, neg } => {
                let text = cached_text.get_or_insert_with(|| event_text_at(index, bi, slot));
                let m = contains_ignore_ascii(text, needle);
                if *neg {
                    !m
                } else {
                    m
                }
            }
            CompiledPred::Regex { re, neg } => {
                let text = cached_text.get_or_insert_with(|| event_text_at(index, bi, slot));
                let m = re.is_match(text);
                if *neg {
                    !m
                } else {
                    m
                }
            }
            CompiledPred::TimeGte(ns) => {
                let ts = index.ts_at(bi, slot);
                ts > 0 && ts >= *ns
            }
            CompiledPred::TimeLte(ns) => {
                let ts = index.ts_at(bi, slot);
                ts > 0 && ts <= *ns
            }
        },
    }
}

/// Evaluate `q` and return live event IDs sorted by `(ts_ns, file_id, offset)` (timeless last).
/// Uses a zero-cost fast path when the index is globally time-ordered.
pub fn search_since(
    index: &LogIndex,
    q: &Query,
    from_ns: Option<i64>,
    to_ns: Option<i64>,
    min_seq_exclusive: u64,
) -> Vec<u32> {
    let mut out = search_unsorted_since(index, q, from_ns, to_ns, min_seq_exclusive);
    if !index.is_time_ordered() && out.len() > 1 {
        let mut keyed: Vec<((bool, i64, u32, u64), u32)> = out
            .into_iter()
            .map(|id| (index.order_key_of(id), id))
            .collect();
        keyed.sort_unstable_by_key(|&(k, _)| k);
        out = keyed.into_iter().map(|(_, id)| id).collect();
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn eval_block(
    index: &LogIndex,
    bi: usize,
    first_id: u32,
    base_offset: u64,
    min_retained_offset: u64,
    mut mask: u128,
    lo_ns: Option<i64>,
    hi_ns: Option<i64>,
    min_seq_exclusive: u64,
    residuals: &[ResidualPred<'_>],
    out: &mut Vec<u32>,
) {
    // Mask off slots below `min_seq_exclusive` in one shift!
    if u64::from(first_id) < min_seq_exclusive {
        let skip = (min_seq_exclusive - u64::from(first_id)) as u32;
        if skip >= 128 {
            return;
        }
        mask &= !((1u128 << skip) - 1);
        if mask == 0 {
            return;
        }
    }

    let interior_time = index.block_contained_in_time(bi, lo_ns, hi_ns);
    let skip_off_check = base_offset >= min_retained_offset;

    // Ultra-fast path: no residuals, entire block is strictly inside time & offset bounds.
    if residuals.is_empty() && interior_time && skip_off_check {
        while mask != 0 {
            let slot = mask.trailing_zeros();
            out.push(first_id + slot);
            mask &= mask - 1;
        }
        return;
    }

    while mask != 0 {
        let slot = mask.trailing_zeros() as usize;
        mask &= mask - 1;

        if !skip_off_check && index.offset_at(bi, slot) < min_retained_offset {
            continue;
        }
        if !interior_time {
            let ts = index.ts_at(bi, slot);
            if let Some(lo) = lo_ns {
                if ts <= 0 || ts < lo {
                    continue;
                }
            }
            if let Some(hi) = hi_ns {
                if ts <= 0 || ts > hi {
                    continue;
                }
            }
        }
        if residuals_ok(index, bi, slot, residuals) {
            out.push(first_id + slot as u32);
        }
    }
}

enum ResidualPred<'a> {
    Template {
        id: u32,
        neg: bool,
    },
    Field {
        key: &'a str,
        kid: Option<u16>,
        op: &'a FieldOp,
        neg: bool,
    },
    Text {
        needle: &'a str,
        neg: bool,
    },
    Regex {
        re: &'a regex::Regex,
        neg: bool,
    },
}

fn residuals_ok(index: &LogIndex, bi: usize, slot: usize, residuals: &[ResidualPred<'_>]) -> bool {
    let mut cached_text: Option<String> = None;
    for pred in residuals {
        let ok = match pred {
            ResidualPred::Template { id, neg } => {
                let m = index.template_at(bi, slot) == *id;
                if *neg {
                    !m
                } else {
                    m
                }
            }
            ResidualPred::Field { key, kid, op, neg } => {
                let m = index.facet_match_at(bi, slot, key, *kid, |v| field_ok_ref(v, op));
                if *neg {
                    !m
                } else {
                    m
                }
            }
            ResidualPred::Text { needle, neg } => {
                let text = cached_text.get_or_insert_with(|| event_text_at(index, bi, slot));
                let m = contains_ignore_ascii(text, needle);
                if *neg {
                    !m
                } else {
                    m
                }
            }
            ResidualPred::Regex { re, neg } => {
                let text = cached_text.get_or_insert_with(|| event_text_at(index, bi, slot));
                let m = re.is_match(text);
                if *neg {
                    !m
                } else {
                    m
                }
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

fn event_text_at(index: &LogIndex, bi: usize, slot: usize) -> String {
    let Some(raw) = index.raw_slice_at(bi, slot) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&raw);
    if raw.contains(&0x1b) {
        parser::strip_ansi(&text)
    } else {
        text.into_owned()
    }
}

pub(crate) fn field_ok_ref(v: FacetRef<'_>, op: &FieldOp) -> bool {
    match op {
        FieldOp::Eq(expected) => v.eq_token(expected),
        FieldOp::Num(nop, rhs) => v.as_f64().is_some_and(|n| nop.test(n, *rhs)),
        FieldOp::Range(lo, hi) => v.as_f64().is_some_and(|n| n >= *lo && n <= *hi),
    }
}

pub(crate) fn level_cmp(actual: Level, cmp: Cmp, expected: Level) -> bool {
    match cmp {
        Cmp::Eq => actual == expected,
        Cmp::Gt => actual != Level::Unknown && actual.rank() > expected.rank(),
        Cmp::Gte => actual != Level::Unknown && actual.rank() >= expected.rank(),
        Cmp::Lt => actual != Level::Unknown && actual.rank() < expected.rank(),
        Cmp::Lte => actual != Level::Unknown && actual.rank() <= expected.rank(),
    }
}

fn contains_ignore_ascii(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    let last = h.len() - n.len();
    for i in 0..=last {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
    }
    false
}
