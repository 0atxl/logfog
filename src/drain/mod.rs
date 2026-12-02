//! In-process fixed-depth Drain template miner.
//!
//! Tokens that look like UUIDs, IPs, numbers, hex, paths, or durations are
//! masked to `<*>` before clustering. A depth-4 prefix tree (the length root
//! plus three token levels, matching the usual Drain depth) finds candidate
//! clusters. A bounded same-length similarity fallback merges templates whose
//! variable token diverges before the leaf, which is how `alice` and `bob`
//! collapse when they were not masked up front.

use crate::types::Level;
use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

const DEPTH_TOKENS: usize = 3;
const SIM_THRESHOLD: f64 = 0.5;
const MAX_FALLBACK_SCAN: usize = 64;
const BUCKET_NS: i64 = 60_000_000_000;
const SNAPSHOT_VERSION: u32 = 1;
pub const MAX_SNAPSHOT_TEMPLATES: usize = 16_384;

/// Serializable Drain template table used to preserve stable template IDs across
/// separate processes and session restarts. Index `i` corresponds to template ID `i`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DrainSnapshot {
    pub version: u32,
    pub templates: Vec<Vec<String>>,
}

impl DrainSnapshot {
    pub fn load(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        let snap: Self = serde_json::from_slice(&bytes).ok()?;
        if snap.version != SNAPSHOT_VERSION || snap.templates.len() > MAX_SNAPSHOT_TEMPLATES {
            return None;
        }
        Some(snap)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if self.templates.is_empty() || self.templates.len() > MAX_SNAPSHOT_TEMPLATES {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec(self)?;
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        std::fs::write(&tmp, json)?;
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Cluster {
    pub id: u32,
    pub template: String,
    pub tokens: Vec<String>,
    pub count: u64,
    pub levels: [u64; 7],
    pub first_ns: i64,
    pub last_ns: i64,
    pub first_event: u32,
    pub last_event: u32,
    /// `(bucket_start_ns, total, errors)`
    pub buckets: Vec<(i64, u32, u32)>,
}

struct Node {
    children: HashMap<String, usize>,
    clusters: Vec<u32>,
}

pub struct Miner {
    nodes: Vec<Node>,
    by_len: HashMap<usize, usize>,
    by_len_clusters: HashMap<usize, Vec<u32>>,
    pub clusters: Vec<Cluster>,
}

impl Default for Miner {
    fn default() -> Self {
        Self::new()
    }
}

impl Miner {
    pub fn new() -> Self {
        Self {
            nodes: vec![Node {
                children: HashMap::new(),
                clusters: Vec::new(),
            }],
            by_len: HashMap::new(),
            by_len_clusters: HashMap::new(),
            clusters: Vec::new(),
        }
    }

    /// Capture the current template table (index == template ID) for cross-run stability.
    pub fn to_snapshot(&self) -> DrainSnapshot {
        DrainSnapshot {
            version: SNAPSHOT_VERSION,
            templates: self.clusters.iter().map(|c| c.tokens.clone()).collect(),
        }
    }

    /// Construct a `Miner` pre-seeded from a saved snapshot with zero counts so
    /// incoming events match their previously assigned template IDs.
    pub fn from_snapshot(snap: &DrainSnapshot) -> Self {
        let mut miner = Self::new();
        miner.seed_from_snapshot(snap);
        miner
    }

    /// Seed an empty `Miner` from a persisted snapshot. No-op if clusters already exist.
    pub fn seed_from_snapshot(&mut self, snap: &DrainSnapshot) {
        if !self.clusters.is_empty() || snap.version != SNAPSHOT_VERSION {
            return;
        }
        for tokens in snap.templates.iter().take(MAX_SNAPSHOT_TEMPLATES) {
            let id = self.clusters.len() as u32;
            let len = tokens.len();
            self.clusters.push(Cluster {
                id,
                template: tokens.join(" "),
                tokens: tokens.clone(),
                count: 0,
                levels: [0; 7],
                first_ns: 0,
                last_ns: 0,
                first_event: 0,
                last_event: 0,
                buckets: Vec::new(),
            });
            self.insert_tree_dedup(len, tokens, id);
            self.by_len_clusters.entry(len).or_default().push(id);
        }
    }

    pub fn observe(&mut self, message: &str, level: Level, ts_ns: i64) -> u32 {
        let tokens = tokenize(message);
        self.observe_tokens(&tokens, level, ts_ns)
    }

    /// Observe pre-masked/tokenized message tokens (allowing regex masking outside locks).
    pub fn observe_tokens(&mut self, tokens: &[String], level: Level, ts_ns: i64) -> u32 {
        let len = tokens.len();
        if let Some(id) = self.find_match(len, tokens) {
            self.merge(id, tokens, level, ts_ns);
            return id;
        }
        let id = self.clusters.len() as u32;
        self.clusters.push(Cluster {
            id,
            template: tokens.join(" "),
            tokens: tokens.to_vec(),
            count: 0,
            levels: [0; 7],
            first_ns: 0,
            last_ns: 0,
            first_event: 0,
            last_event: 0,
            buckets: Vec::new(),
        });
        self.insert_tree(len, tokens, id);
        self.by_len_clusters.entry(len).or_default().push(id);
        self.merge(id, tokens, level, ts_ns);
        id
    }

    pub fn note_event(&mut self, id: u32, event_id: u32) {
        let Some(c) = self.clusters.get_mut(id as usize) else {
            return;
        };
        if c.count == 1 {
            c.first_event = event_id;
        }
        c.last_event = event_id;
    }

    pub fn spike_text(&self, id: u32, min_ts: i64, max_ts: i64) -> Option<String> {
        let cluster = self.clusters.get(id as usize)?;
        detect_spike(cluster, max_ts.saturating_sub(min_ts))
    }

    fn find_match(&self, len: usize, tokens: &[String]) -> Option<u32> {
        let cands = self.candidates(len, tokens).unwrap_or_default();
        if let Some((id, _)) =
            best_of(self, cands, tokens, None).filter(|(_, score)| *score >= SIM_THRESHOLD)
        {
            return Some(id);
        }
        // Bounded same-length similarity fallback when an unmasked variable
        // diverges inside the first `DEPTH_TOKENS` positions.
        let same_len = self.by_len_clusters.get(&len)?;
        let start = same_len.len().saturating_sub(MAX_FALLBACK_SCAN);
        best_of(self, same_len[start..].iter().copied(), tokens, None)
            .filter(|(_, score)| *score >= SIM_THRESHOLD)
            .map(|(id, _)| id)
    }

    fn candidates(&self, len: usize, tokens: &[String]) -> Option<Vec<u32>> {
        let root = *self.by_len.get(&len)?;
        let limit = DEPTH_TOKENS.min(tokens.len());
        let mut frontier = vec![root];
        let mut next_frontier = Vec::new();
        for token in tokens.iter().take(limit) {
            next_frontier.clear();
            for &node in &frontier {
                let children = &self.nodes[node].children;
                if let Some(&exact) = children.get(token) {
                    next_frontier.push(exact);
                }
                if token != "<*>" {
                    if let Some(&wild) = children.get("<*>") {
                        next_frontier.push(wild);
                    }
                }
            }
            if next_frontier.is_empty() {
                return Some(Vec::new());
            }
            std::mem::swap(&mut frontier, &mut next_frontier);
        }
        let mut out = Vec::new();
        for node in frontier {
            out.extend_from_slice(&self.nodes[node].clusters);
        }
        Some(out)
    }

    fn insert_tree(&mut self, len: usize, tokens: &[String], id: u32) {
        if !self.by_len.contains_key(&len) {
            let idx = self.alloc_node();
            self.by_len.insert(len, idx);
        }
        let mut node = self.by_len[&len];
        let limit = DEPTH_TOKENS.min(tokens.len());
        for token in tokens.iter().take(limit) {
            if let Some(next) = self.nodes[node].children.get(token).copied() {
                node = next;
            } else {
                let next = self.alloc_node();
                self.nodes[node].children.insert(token.clone(), next);
                node = next;
            }
        }
        self.nodes[node].clusters.push(id);
    }

    fn alloc_node(&mut self) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(Node {
            children: HashMap::new(),
            clusters: Vec::new(),
        });
        idx
    }

    fn merge(&mut self, id: u32, tokens: &[String], level: Level, ts_ns: i64) {
        let mut prefix_wild_changed = false;
        let updated_tokens = {
            let c = &mut self.clusters[id as usize];
            if c.tokens.len() == tokens.len() {
                let mut changed = false;
                for (pos, (slot, incoming)) in c.tokens.iter_mut().zip(tokens).enumerate() {
                    if slot != incoming {
                        *slot = "<*>".to_string();
                        changed = true;
                        if pos < DEPTH_TOKENS {
                            prefix_wild_changed = true;
                        }
                    }
                }
                if changed {
                    c.template = c.tokens.join(" ");
                }
            }
            c.count += 1;
            c.levels[level as usize] += 1;
            if ts_ns > 0 {
                if c.first_ns == 0 || ts_ns < c.first_ns {
                    c.first_ns = ts_ns;
                }
                if ts_ns > c.last_ns {
                    c.last_ns = ts_ns;
                }
                let bucket = ts_ns - ts_ns.rem_euclid(BUCKET_NS);
                let err = u32::from(level.is_error());
                insert_bucket(&mut c.buckets, bucket, err);
            }
            if prefix_wild_changed {
                Some(c.tokens.clone())
            } else {
                None
            }
        };
        if let Some(new_tokens) = updated_tokens {
            self.insert_tree_dedup(new_tokens.len(), &new_tokens, id);
        }
    }

    fn insert_tree_dedup(&mut self, len: usize, tokens: &[String], id: u32) {
        if !self.by_len.contains_key(&len) {
            let idx = self.alloc_node();
            self.by_len.insert(len, idx);
        }
        let mut node = self.by_len[&len];
        let limit = DEPTH_TOKENS.min(tokens.len());
        for token in tokens.iter().take(limit) {
            if let Some(next) = self.nodes[node].children.get(token).copied() {
                node = next;
            } else {
                let next = self.alloc_node();
                self.nodes[node].children.insert(token.clone(), next);
                node = next;
            }
        }
        if !self.nodes[node].clusters.contains(&id) {
            self.nodes[node].clusters.push(id);
        }
    }
}

fn insert_bucket(buckets: &mut Vec<(i64, u32, u32)>, bucket: i64, err: u32) {
    if let Some(last) = buckets.last_mut() {
        if last.0 == bucket {
            last.1 = last.1.saturating_add(1);
            last.2 = last.2.saturating_add(err);
            return;
        }
        if bucket > last.0 {
            buckets.push((bucket, 1, err));
            return;
        }
    }
    match buckets.binary_search_by_key(&bucket, |b| b.0) {
        Ok(idx) => {
            buckets[idx].1 = buckets[idx].1.saturating_add(1);
            buckets[idx].2 = buckets[idx].2.saturating_add(err);
        }
        Err(idx) => {
            buckets.insert(idx, (bucket, 1, err));
        }
    }
}

fn best_of(
    miner: &Miner,
    ids: impl IntoIterator<Item = u32>,
    tokens: &[String],
    mut best: Option<(u32, f64)>,
) -> Option<(u32, f64)> {
    for id in ids {
        let Some(c) = miner.clusters.get(id as usize) else {
            continue;
        };
        let score = similarity(&c.tokens, tokens);
        if best.as_ref().is_none_or(|(_, s)| score > *s) {
            best = Some((id, score));
        }
    }
    best
}

fn similarity(a: &[String], b: &[String]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut matches = 0usize;
    let mut literal_matches = 0usize;
    let mut all_match_or_wild = true;
    for (x, y) in a.iter().zip(b) {
        if x == y {
            matches += 1;
            if x != "<*>" {
                literal_matches += 1;
            }
        } else if x.starts_with('/') && y.starts_with('/') {
            // Keep distinct literal route/path endpoints as separate templates.
            return 0.0;
        } else if x == "<*>" && !y.starts_with('/') {
            // Wildcard slot in an existing/seeded template matches any non-path token.
        } else {
            all_match_or_wild = false;
        }
    }
    if literal_matches == 0 {
        return 0.0;
    }
    if all_match_or_wild {
        // Guaranteed match for an instance of an already-generalized template,
        // preferring more specific templates (more literal tokens) over looser ones.
        return 1.0 + (literal_matches as f64) / (a.len() as f64 + 1.0);
    }
    matches as f64 / a.len() as f64
}

fn detect_spike(c: &Cluster, span_ns: i64) -> Option<String> {
    let errors = c.levels[Level::Error as usize] + c.levels[Level::Fatal as usize];
    if errors == 0 || c.buckets.is_empty() {
        return None;
    }
    if c.buckets.len() >= 2 {
        let last_e = c.buckets.last().map(|b| b.2).unwrap_or(0);
        let prev: Vec<u32> = c.buckets[..c.buckets.len() - 1]
            .iter()
            .map(|b| b.2)
            .collect();
        let avg = prev.iter().map(|n| f64::from(*n)).sum::<f64>() / prev.len() as f64;
        if last_e >= 5 && (avg < 0.5 || f64::from(last_e) > avg * 3.0) {
            return Some(format!(
                "error spike ({last_e} in the latest minute vs baseline {avg:.1})"
            ));
        }
    }
    // A template that shows up only at the end of a long span and is all errors.
    if span_ns > 10 * BUCKET_NS && c.buckets.len() == 1 && errors >= 3 && c.count == errors {
        let first = c.first_ns;
        if first > 0 && c.last_ns.saturating_sub(first) < BUCKET_NS {
            return Some(format!("new error template ({errors} events)"));
        }
    }
    None
}

pub fn mask_message(message: &str) -> String {
    let mut s = message.to_string();
    for re in maskers() {
        s = re.replace_all(&s, "<*>").into_owned();
    }
    s
}

pub fn tokenize(message: &str) -> Vec<String> {
    let masked = mask_message(message);
    let tokens: Vec<String> = masked.split_whitespace().map(|t| t.to_string()).collect();
    if tokens.is_empty() {
        vec!["(empty)".into()]
    } else {
        tokens
    }
}

fn maskers() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pats = [
            r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
            r"\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)\b",
            r"\b\d+(?:\.\d+)?(?:ns|us|µs|ms|s|m|h)\b",
            r"\b0x[0-9a-fA-F]+\b",
            r"\b[0-9a-fA-F]{16,}\b",
            r"\b\d+(?:\.\d+)?\b",
        ];
        pats.into_iter()
            .map(|p| Regex::new(p).expect("mask regex"))
            .collect()
    })
}

/// Sparkline of per-bucket totals, resampled to `n` points.
pub fn sparkline(buckets: &[(i64, u32, u32)], n: usize) -> Vec<u32> {
    if n == 0 {
        return Vec::new();
    }
    if buckets.is_empty() {
        return vec![0; n];
    }
    let mut out = vec![0u32; n];
    let first = buckets[0].0;
    let last = buckets[buckets.len() - 1].0.max(first + 1);
    let span = (last - first).max(1);
    for (ts, total, _) in buckets {
        let pos = ((*ts - first) as f64 / span as f64 * (n as f64 - 1.0)).round() as usize;
        let pos = pos.min(n - 1);
        out[pos] = out[pos].saturating_add(*total);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_path_segments_stay_literal() {
        assert_eq!(mask_message("GET /api/v1/checkout"), "GET /api/v1/checkout");
        assert_eq!(mask_message("GET /api/v1/users"), "GET /api/v1/users");
        let numbered = mask_message("GET /api/v1/users/42");
        assert!(numbered.starts_with("GET /api/v1/users/"));
        assert!(numbered.contains("<*>"));
        assert!(!numbered.contains("42"));
    }

    #[test]
    fn masks_variables() {
        let m = mask_message("User 10 logged in from 10.1.2.3 after 12ms");
        assert_eq!(m, "User <*> logged in from <*> after <*>");
        let u = mask_message("id 550e8400-e29b-41d4-a716-446655440000");
        assert!(u.contains("<*>"));
        assert!(!u.contains("550e8400"));
    }

    #[test]
    fn clusters_parameterized_lines() {
        let mut miner = Miner::new();
        let lines = [
            "User 10 logged in from 10.1.2.3",
            "User 11 logged in from 10.1.2.4",
            "User 12 logged in from 192.168.0.1",
            "Failed password for alice from 10.0.0.8",
            "Failed password for bob from 10.0.0.9",
        ];
        for (i, line) in lines.iter().enumerate() {
            let id = miner.observe(line, Level::Info, 1_700_000_000_000_000_000 + i as i64);
            miner.note_event(id, i as u32);
        }
        let templates: Vec<&str> = miner.clusters.iter().map(|c| c.template.as_str()).collect();
        assert!(
            templates.contains(&"User <*> logged in from <*>"),
            "{templates:?}"
        );
        assert!(
            templates.contains(&"Failed password for <*> from <*>"),
            "{templates:?}"
        );
        let user = miner
            .clusters
            .iter()
            .find(|c| c.template == "User <*> logged in from <*>")
            .unwrap();
        assert_eq!(user.count, 3);
    }

    #[test]
    fn clusters_early_position_variables() {
        let mut miner = Miner::new();
        let a = miner.observe(
            "User alice logged in from 10.0.0.1",
            Level::Info,
            1_700_000_000_000_000_000,
        );
        let b = miner.observe(
            "User bob logged in from 10.0.0.2",
            Level::Info,
            1_700_000_060_000_000_000,
        );
        let c = miner.observe(
            "User charlie logged in from 10.0.0.3",
            Level::Info,
            1_700_000_000_000_000_000,
        );
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_eq!(miner.clusters.len(), 1);
        assert_eq!(miner.clusters[0].template, "User <*> logged in from <*>");
        assert_eq!(miner.clusters[0].count, 3);
        // Out-of-order timestamps still keep buckets sorted and merged.
        assert_eq!(miner.clusters[0].buckets.len(), 2);
        assert!(miner.clusters[0].buckets[0].0 < miner.clusters[0].buckets[1].0);
        assert_eq!(miner.clusters[0].buckets[0].1, 2);
        assert_eq!(miner.clusters[0].buckets[1].1, 1);
    }

    #[test]
    fn distinct_word_paths_stay_separate_clusters() {
        let mut miner = Miner::new();
        let a = miner.observe("GET /api/v1/checkout 200", Level::Info, 1);
        let b = miner.observe("GET /api/v1/users 200", Level::Info, 2);
        let c = miner.observe("GET /api/v1/users 500", Level::Error, 3);
        assert_ne!(a, b);
        assert_eq!(b, c);
        assert_eq!(miner.clusters.len(), 2);
    }

    #[test]
    fn snapshot_preserves_template_ids_across_reordered_runs() {
        let mut first = Miner::new();
        let id_login = first.observe("User alice logged in from 10.0.0.1", Level::Info, 1);
        let id_login_2 = first.observe("User bob logged in from 10.0.0.2", Level::Info, 2);
        assert_eq!(id_login, id_login_2);
        let id_err = first.observe(
            "Failed query on /api/v1/checkout after 45ms",
            Level::Error,
            3,
        );
        let id_users = first.observe("Failed query on /api/v1/users after 12ms", Level::Error, 4);
        assert_ne!(id_err, id_users);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drain.json");
        first.to_snapshot().save(&path).unwrap();

        let loaded = DrainSnapshot::load(&path).unwrap();
        let mut second = Miner::from_snapshot(&loaded);
        // Feed templates in reverse order on a fresh Miner: every ID must match run 1.
        assert_eq!(
            second.observe("Failed query on /api/v1/users after 99ms", Level::Error, 10),
            id_users
        );
        assert_eq!(
            second.observe(
                "Failed query on /api/v1/checkout after 88ms",
                Level::Error,
                11
            ),
            id_err
        );
        assert_eq!(
            second.observe("User charlie logged in from 10.0.0.9", Level::Info, 12),
            id_login
        );
        assert_eq!(
            second.clusters[id_err as usize].template,
            "Failed query on /api/v1/checkout after <*>"
        );
        assert_eq!(
            second.clusters[id_users as usize].template,
            "Failed query on /api/v1/users after <*>"
        );
    }
}
