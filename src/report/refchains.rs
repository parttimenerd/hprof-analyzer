//! Reference-chain clustering (JXRay-style): for the classes holding the most
//! shallow memory, group their instances by the chain of classes that keeps
//! them alive, so "1.2M String" becomes "1.2M String via SessionCache →
//! HashMap → HashMap$Node[] → HashMap$Node → String".
//!
//! The chain is the object's DOMINATOR chain (`Graph::idom`), read as classes:
//! every object on it, if freed, frees the instance. That is cheap and
//! always available at report time; the forward reference graph (and with it
//! per-edge field names) has already been freed by then, so chains name classes,
//! not fields. Consecutive repeats of one class (linked lists, trees) collapse
//! into a single `Class×` step.

use std::collections::HashMap;

use crate::pass2::Graph;

use super::format::{gc_root_type_label, pretty_class_name};
use super::model::{ReferenceChainClass, ReferenceChainCluster};

/// Classes reported (by total shallow bytes, among those with enough instances).
const MAX_CLASSES: usize = 10;
/// Only classes this numerous are worth clustering.
const MIN_INSTANCES: u64 = 1_000;
/// Clusters shown per class.
const MAX_CLUSTERS: usize = 5;
/// Dominator hops walked per instance (chains deeper than this are truncated
/// at the root end).
const MAX_HOPS: usize = 12;
/// Instances examined per class / in total (deterministic: lowest object
/// indices first), bounding the work on huge heaps.
const MAX_PER_CLASS: u64 = 1_000_000;
const MAX_TOTAL: u64 = 4_000_000;

/// One step of a chain signature: class index, and whether it repeated.
type Step = (u32, bool);
/// Cluster key: root-first steps, whether the chain was cut, root GC type.
type ChainKey = (Vec<Step>, bool, Option<u8>);

#[derive(Default)]
struct Agg {
    count: u64,
    shallow: u64,
}

/// Build the reference-chain clusters. Needs `idom`, `class_idx`, `shallow`.
pub(crate) fn build_reference_chains(g: &Graph) -> Vec<ReferenceChainClass> {
    let n = g.n;
    if n == 0 || g.idom.len() < n || g.class_idx.len() < n || g.shallow.len() < n {
        return Vec::new();
    }
    let vroot = n as u32; // virtual root index used by the dominator tree
    let undef = u32::MAX;
    let reachable = |i: usize| g.idom[i] != undef;

    // 1) Per-class reachable instance count and shallow total; pick classes.
    let nclasses = g.class_names.len();
    let mut count = vec![0u64; nclasses];
    let mut shallow = vec![0u64; nclasses];
    for i in 0..n {
        if !reachable(i) {
            continue;
        }
        let c = g.class_idx[i] as usize;
        if c < nclasses {
            count[c] += 1;
            shallow[c] += g.shallow[i] as u64;
        }
    }
    let mut picked: Vec<usize> = (0..nclasses)
        .filter(|&c| count[c] >= MIN_INSTANCES)
        .collect();
    picked.sort_unstable_by(|&a, &b| shallow[b].cmp(&shallow[a]).then(a.cmp(&b)));
    picked.truncate(MAX_CLASSES);
    if picked.is_empty() {
        return Vec::new();
    }
    let mut slot = vec![usize::MAX; nclasses];
    for (k, &c) in picked.iter().enumerate() {
        slot[c] = k;
    }

    // GC root type per object (lowest tag wins, as elsewhere in the report).
    let mut root_type: HashMap<u32, u8> = HashMap::with_capacity(g.gc_root_indices.len());
    for (idx, &ty) in g.gc_root_indices.iter().zip(g.gc_root_types.iter()) {
        root_type
            .entry(*idx)
            .and_modify(|e| *e = (*e).min(ty))
            .or_insert(ty);
    }

    // 2) Walk each picked instance's dominator chain and bucket by signature.
    let mut clusters: Vec<HashMap<ChainKey, Agg>> =
        (0..picked.len()).map(|_| HashMap::new()).collect();
    let mut examined = vec![0u64; picked.len()];
    let mut total = 0u64;
    let mut sig: Vec<Step> = Vec::with_capacity(MAX_HOPS + 1);
    for i in 0..n {
        if total >= MAX_TOTAL {
            break;
        }
        let c = g.class_idx[i] as usize;
        if c >= nclasses || slot[c] == usize::MAX || !reachable(i) {
            continue;
        }
        let k = slot[c];
        if examined[k] >= MAX_PER_CLASS {
            continue;
        }
        examined[k] += 1;
        total += 1;

        // Chain from the instance up toward the root, collapsing repeats.
        sig.clear();
        sig.push((c as u32, false));
        let mut cur = i as u32;
        let mut top = cur; // highest real object reached
        let mut truncated = false;
        for hop in 0..=MAX_HOPS {
            let d = g.idom[cur as usize];
            if d == undef || d >= vroot {
                break; // cur is a top-level dominator (root child)
            }
            if hop == MAX_HOPS {
                truncated = true;
                break;
            }
            cur = d;
            top = cur;
            let dc = g.class_idx[cur as usize];
            match sig.last_mut() {
                Some(last) if last.0 == dc => last.1 = true,
                _ => sig.push((dc, false)),
            }
        }
        let root = if truncated {
            None
        } else {
            root_type.get(&top).copied()
        };
        sig.reverse(); // root-first
        let e = clusters[k]
            .entry((sig.clone(), truncated, root))
            .or_default();
        e.count += 1;
        e.shallow += g.shallow[i] as u64;
    }

    // 3) Materialise the top clusters per class.
    let name = |ci: u32| -> String {
        g.class_names
            .get(ci as usize)
            .map(|s| pretty_class_name(s))
            .unwrap_or_else(|| format!("<class#{ci}>"))
    };
    picked
        .iter()
        .enumerate()
        .map(|(k, &c)| {
            let mut rows: Vec<_> = clusters[k].drain().collect();
            rows.sort_unstable_by(|a, b| {
                b.1.count
                    .cmp(&a.1.count)
                    .then(b.1.shallow.cmp(&a.1.shallow))
                    .then(a.0.cmp(&b.0))
            });
            let ex = examined[k].max(1);
            ReferenceChainClass {
                pretty_class: name(c as u32),
                instances: count[c],
                shallow: shallow[c],
                examined: examined[k],
                distinct_chains: rows.len() as u64,
                clusters: rows
                    .into_iter()
                    .take(MAX_CLUSTERS)
                    .map(|((steps, truncated, root), agg)| ReferenceChainCluster {
                        chain: steps
                            .iter()
                            .map(|&(ci, rep)| {
                                if rep {
                                    format!("{}×", name(ci))
                                } else {
                                    name(ci)
                                }
                            })
                            .collect(),
                        truncated,
                        root_type: root.map(|t| gc_root_type_label(t).to_string()),
                        count: agg.count,
                        shallow: agg.shallow,
                        pct_of_examined: agg.count as f64 * 100.0 / ex as f64,
                    })
                    .collect(),
            }
        })
        .collect()
}
