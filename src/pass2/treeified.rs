//! Treeified hash bins: direct evidence of real hash collisions.
//!
//! Since Java 8 (JEP 180) a `HashMap` bin is converted into a red-black tree of
//! `HashMap$TreeNode`s once it holds 8 (`TREEIFY_THRESHOLD`) or more entries
//! and the table has at least 64 slots (`MIN_TREEIFY_CAPACITY`);
//! `ConcurrentHashMap` does the same with a `TreeBin` head and
//! `ConcurrentHashMap$TreeNode`s. A sound `hashCode()` practically never puts
//! 8 keys into one bucket, so TreeNodes on the heap mean colliding keys —
//! whatever the table occupancy (`map_collision_ratio`) looks like.
//!
//! Fused into the always-on field-decode scan (no extra pass). State is
//! bounded: a per-key-class tally (capped), and one small record per table
//! that holds at least one tree bin (capped). Table slots are only resolved
//! for `HashMap$Node[]` / `ConcurrentHashMap$Node[]` arrays of length ≥ 64,
//! and only when the dump contains any tree-bin head object at all.

use std::collections::HashMap;

use crate::{
    id_map::IndexCache,
    pass1::Pass1,
    report::{TreeKeyClass, TreeifiedBins, TreeifiedMap, pretty_class_name},
};

use super::{field_offset, read_ref};

/// `HashMap.MIN_TREEIFY_CAPACITY`: smaller tables resize instead of treeifying.
const MIN_TREEIFY_CAPACITY: u64 = 64;
/// Max distinct key classes tallied (beyond this, new classes are dropped).
const KEY_CLASS_CAP: usize = 1024;
/// Max tables-with-tree-bins recorded for the finish()-time join.
const TABLE_CAP: usize = 10_000;
/// Rows kept in the report.
const TOP_KEY_CLASSES: usize = 5;
const TOP_MAPS: usize = 5;

const HM_NODE: &str = "java/util/HashMap$Node";
const HM_TREE_NODE: &str = "java/util/HashMap$TreeNode";
const CHM_NODE: &str = "java/util/concurrent/ConcurrentHashMap$Node";
const CHM_TREE_NODE: &str = "java/util/concurrent/ConcurrentHashMap$TreeNode";
const CHM_TREE_BIN: &str = "java/util/concurrent/ConcurrentHashMap$TreeBin";
const HM_TABLE: &str = "[Ljava/util/HashMap$Node;";
const CHM_TABLE: &str = "[Ljava/util/concurrent/ConcurrentHashMap$Node;";

/// One table that holds at least one tree bin: (array addr, tree bins,
/// non-null slots, table length).
type TableRec = (u64, u64, u64, u64);

#[derive(Default)]
pub(crate) struct TreeifiedAcc {
    resolved: bool,
    /// Class addresses: [HashMap$TreeNode, CHM$TreeNode].
    tree_node_class: [u64; 2],
    /// `key` field offset per TreeNode kind.
    key_off: [Option<usize>; 2],
    /// Class address of plain `HashMap$Node` (for the per-node cost delta).
    plain_node_class: u64,
    /// `class_addr_table` rows of the tree-bin head classes (TreeNode/TreeBin).
    head_rows: Vec<u32>,
    /// array class id → is a hash table array (`HashMap$Node[]`/`CHM$Node[]`).
    table_class_cache: HashMap<u64, bool>,

    tree_nodes: u64,
    tree_node_shallow: u64,
    plain_node_shallow: u64,
    /// key class row (`class_addr_table` index) → TreeNode count.
    key_classes: HashMap<u32, u64>,
    tables: Vec<TableRec>,
    tables_total: u64,
}

fn class_addr_by_name(p1: &Pass1, name: &str) -> u64 {
    p1.class_map
        .iter()
        .find(|(_, ci)| p1.strings.get(&ci.name_id).is_some_and(|s| s == name))
        .map(|(a, _)| *a)
        .unwrap_or(0)
}

/// Dense-index class row of an INSTANCE at `addr`, or None (null / unknown /
/// not an instance).
fn instance_class_row(ic: &mut IndexCache, p1: &Pass1, addr: u64) -> Option<(usize, u32)> {
    let i = ic.index_of(&p1.id_map, addr)?;
    if p1.kind.get(i).copied() != Some(0) {
        return None;
    }
    p1.class_ids.get(i).map(|&row| (i, row))
}

impl TreeifiedAcc {
    fn resolve(&mut self, p1: &Pass1, obj_ref_width: usize) {
        if self.resolved {
            return;
        }
        self.resolved = true;
        let hm_tree = class_addr_by_name(p1, HM_TREE_NODE);
        let chm_tree = class_addr_by_name(p1, CHM_TREE_NODE);
        let chm_bin = class_addr_by_name(p1, CHM_TREE_BIN);
        self.tree_node_class = [hm_tree, chm_tree];
        self.plain_node_class = class_addr_by_name(p1, HM_NODE);
        for (k, (cls, owner)) in [(hm_tree, HM_NODE), (chm_tree, CHM_NODE)]
            .into_iter()
            .enumerate()
        {
            if cls != 0 {
                self.key_off[k] =
                    field_offset(cls, "key", owner, &p1.class_map, &p1.strings, obj_ref_width)
                        .map(|(o, _)| o as usize);
            }
        }
        for head in [hm_tree, chm_bin] {
            if head == 0 {
                continue;
            }
            if let Some(row) = p1.class_addr_table.iter().position(|&a| a == head) {
                self.head_rows.push(row as u32);
            }
        }
    }

    /// Per INSTANCE record: tally TreeNodes and their key classes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_instance(
        &mut self,
        addr: u64,
        class_id: u64,
        blob: &[u8],
        p1: &Pass1,
        shallow: &[u32],
        ic: &mut IndexCache,
        obj_ref_width: usize,
    ) {
        self.resolve(p1, obj_ref_width);
        if class_id == 0 {
            return;
        }
        if class_id == self.plain_node_class {
            if self.plain_node_shallow == 0 {
                if let Some(i) = ic.index_of(&p1.id_map, addr) {
                    self.plain_node_shallow = u64::from(shallow[i]);
                }
            }
            return;
        }
        let Some(k) = self.tree_node_class.iter().position(|&c| c == class_id) else {
            return;
        };
        self.tree_nodes += 1;
        if let Some(i) = ic.index_of(&p1.id_map, addr) {
            self.tree_node_shallow += u64::from(shallow[i]);
        }
        let Some(off) = self.key_off[k] else { return };
        if off + obj_ref_width > blob.len() {
            return;
        }
        let key = read_ref(&blob[off..], obj_ref_width);
        let Some((_, row)) = instance_class_row(ic, p1, key) else {
            return;
        };
        if let Some(c) = self.key_classes.get_mut(&row) {
            *c += 1;
        } else if self.key_classes.len() < KEY_CLASS_CAP {
            self.key_classes.insert(row, 1);
        }
    }

    /// Per OBJECT ARRAY record: for a hash table that could hold tree bins,
    /// count the slots whose head is a TreeNode / TreeBin.
    pub(crate) fn on_obj_array(
        &mut self,
        addr: u64,
        array_class_id: u64,
        count: u64,
        refs: &[u8],
        p1: &Pass1,
        ic: &mut IndexCache,
        obj_ref_width: usize,
    ) {
        self.resolve(p1, obj_ref_width);
        if self.head_rows.is_empty() || count < MIN_TREEIFY_CAPACITY {
            return;
        }
        let is_table = *self
            .table_class_cache
            .entry(array_class_id)
            .or_insert_with(|| {
                p1.class_map
                    .get(&array_class_id)
                    .and_then(|ci| p1.strings.get(&ci.name_id))
                    .is_some_and(|n| n == HM_TABLE || n == CHM_TABLE)
            });
        if !is_table {
            return;
        }
        let (mut non_null, mut tree_bins) = (0u64, 0u64);
        for c in refs.chunks_exact(obj_ref_width).take(count as usize) {
            let r = read_ref(c, obj_ref_width);
            if r == 0 {
                continue;
            }
            non_null += 1;
            if let Some((_, row)) = instance_class_row(ic, p1, r) {
                if self.head_rows.contains(&row) {
                    tree_bins += 1;
                }
            }
        }
        if tree_bins > 0 {
            self.tables_total += 1;
            if self.tables.len() < TABLE_CAP {
                self.tables.push((addr, tree_bins, non_null, count));
            }
        }
    }

    /// Join the tables to their owning maps and assemble the report view.
    /// `map_of_table(table addr)` → (map dense idx, map class, entries,
    /// map addr); `owner_of(map addr)` → first `Class#field` holding the map.
    pub(crate) fn finish(
        self,
        p1: &Pass1,
        map_of_table: impl Fn(u64) -> Option<(u32, String, u64, u64)>,
        owner_of: impl Fn(u64) -> Option<String>,
    ) -> TreeifiedBins {
        let mut key_classes: Vec<TreeKeyClass> = self
            .key_classes
            .iter()
            .map(|(&row, &count)| TreeKeyClass {
                class: p1
                    .class_addr_table
                    .get(row as usize)
                    .and_then(|a| p1.class_map.get(a))
                    .and_then(|ci| p1.strings.get(&ci.name_id))
                    .map(|n| pretty_class_name(n))
                    .unwrap_or_default(),
                count,
            })
            .collect();
        key_classes.sort_by(|a, b| b.count.cmp(&a.count).then(a.class.cmp(&b.class)));
        key_classes.truncate(TOP_KEY_CLASSES);

        let mut maps: Vec<TreeifiedMap> = self
            .tables
            .iter()
            .map(|&(arr, tree_bins, non_null, len)| {
                let (idx, class, entries, map_addr) =
                    map_of_table(arr).unwrap_or((u32::MAX, String::new(), 0, 0));
                TreeifiedMap {
                    map_class: class,
                    object_index: if idx == u32::MAX {
                        None
                    } else {
                        Some(u64::from(idx))
                    },
                    entries,
                    buckets_used: non_null,
                    table_length: len,
                    tree_bins,
                    holder: if map_addr != 0 {
                        owner_of(map_addr)
                    } else {
                        None
                    },
                    holder_static: false,
                    holder_static_field: String::new(),
                }
            })
            .collect();
        maps.sort_by(|a, b| {
            b.entries
                .cmp(&a.entries)
                .then(b.tree_bins.cmp(&a.tree_bins))
                .then(a.object_index.cmp(&b.object_index))
        });
        maps.truncate(TOP_MAPS);
        TreeifiedBins {
            tree_nodes: self.tree_nodes,
            tree_node_shallow: self.tree_node_shallow,
            plain_node_shallow: self.plain_node_shallow,
            key_classes,
            maps_with_tree_bins: self.tables_total,
            maps,
        }
    }
}
