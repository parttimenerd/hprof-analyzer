#!/usr/bin/env python3
"""
Benchmark: OQL vs SQL on the same heap dump.

Usage:
    python3 tools/oql_vs_sql.py <heap.hprof> [--binary hprof-analyzer] [--warm N]

What it does:
  1. Builds the analysis cache  (hprof-analyzer heap load --with-graph)
  2. Exports to SQLite           (hprof-analyzer heap export-db)
  3. Runs 45 heap-analysis queries in BOTH OQL and SQL
     (22 standard + 5 complex agent + 8 view-backed + 10 extended)
  4. Compares row counts + timings, prints a Markdown report

Requirements:
  - hprof-analyzer on PATH (or pass --binary)
  - Python 3.8+   (sqlite3 built-in)
"""
from __future__ import annotations

import argparse
import json
import os
import shlex
import sqlite3
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import List, Optional, Tuple


def binary_argv(binary: str) -> list[str]:
    """Split a binary command string into argv.

    Supports plain paths ("target/debug/hprof-analyzer") and command forms
    ("cargo run --quiet --bin hprof-analyzer --").
    """
    return shlex.split(binary)

# ═══════════════════════════════════════════════════════════════════════
# QUERY DEFINITIONS — 45 representative heap-analysis queries
# ═══════════════════════════════════════════════════════════════════════
#
# Each entry: (name, description, oql, sql, notes)
#
# SQL queries run against the v4 export schema (category + field_name tables,
# no addr column, unified value/length columns).

QUERIES: list[tuple[str, str, str, str, str]] = [

    # ── 1. Class histogram ───────────────────────────────────────────
    ("class_histogram",
     "Top 20 classes by instance count",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY cnt DESC LIMIT 20",
     "SELECT c.name AS class_name, COUNT(*) AS cnt "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "GROUP BY c.name ORDER BY cnt DESC LIMIT 20",
     "GROUP BY + ORDER BY on full heap scan"),

    # ── 2. Top classes by retained ───────────────────────────────────
    ("top_classes_retained",
     "Top 20 classes by total retained heap",
     "SELECT @displayName AS class_name, "
     "SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY total_retained DESC LIMIT 20",
     "SELECT name AS class_name, total_retained "
     "FROM class ORDER BY total_retained DESC LIMIT 20",
     "SQL uses pre-aggregated class table (no scan needed)"),

    # ── 3. Top objects by retained ───────────────────────────────────
    ("top_objects_retained",
     "Top 50 individual objects by retained size",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow, @retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "ORDER BY @retainedHeapSize DESC LIMIT 50",
     "SELECT o.id, c.name AS class_name, "
     "o.shallow_size AS shallow, o.retained_size AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "ORDER BY o.retained_size DESC LIMIT 50",
     "index-backed top-N in SQL vs full scan in OQL"),

    # ── 4. Heap summary ──────────────────────────────────────────────
    ("heap_summary",
     "Total objects, shallow bytes, retained bytes",
     "SELECT COUNT(*) AS objects, "
     "SUM(@usedHeapSize) AS total_shallow, "
     "SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object",
     "SELECT object_count AS objects, "
     "total_shallow, total_retained FROM dump",
     "SQL reads pre-computed singleton row"),

    # ── 5. String instance stats ─────────────────────────────────────
    ("string_stats",
     "java.lang.String count and total shallow",
     "SELECT COUNT(*) AS cnt, SUM(@usedHeapSize) AS shallow "
     "FROM java.lang.String",
     "SELECT COUNT(*) AS cnt, SUM(o.shallow_size) AS shallow "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE c.name = 'java.lang.String'",
     "class-filtered scan"),

    # ── 6. Duplicate strings ─────────────────────────────────────────
    ("duplicate_strings",
     "Top 30 duplicate string values by count",
     "SELECT toString(s) AS val, COUNT(*) AS copies "
     "FROM java.lang.String s "
     "GROUP BY toString(s) HAVING copies > 1 "
     "ORDER BY copies DESC LIMIT 30",
     "SELECT value AS val, COUNT(*) AS copies, "
     "SUM(shallow_size) AS total_shallow "
     "FROM object WHERE value IS NOT NULL AND value != '' "
     "GROUP BY value HAVING COUNT(*) > 1 "
     "ORDER BY copies DESC LIMIT 30",
     "String decode in OQL vs pre-decoded value column"),

    # ── 7. Biggest byte arrays ───────────────────────────────────────
    # Primitive array objects (byte[], int[], …) have class_id = NULL in the
    # export because the JVM does not emit CLASS_DUMP records for primitive
    # array types; they have no heap address to serve as a foreign key.
    # The SQL approximation uses kind = 2 (all primitive arrays).
    ("biggest_byte_arrays",
     "Top 20 byte[] by shallow size",
     'SELECT @objectId AS id, @usedHeapSize AS shallow, '
     '@retainedHeapSize AS retained '
     'FROM "byte[]" ORDER BY @usedHeapSize DESC LIMIT 20',
     "SELECT o.id, o.shallow_size AS shallow, o.retained_size AS retained "
     "FROM object o "
     "WHERE o.kind = 2 ORDER BY o.shallow_size DESC LIMIT 20",
     "SQL uses kind=2 (all prim arrays) — class_id is NULL for byte[] "
     "since primitive array types have no CLASS_DUMP heap address"),

    # ── 8. GC roots ──────────────────────────────────────────────────
    ("gc_roots",
     "GC root objects by retained size (top 20)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @root ORDER BY @retainedHeapSize DESC LIMIT 20",
     "SELECT o.id, c.name AS class_name, o.retained_size AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.is_gc_root = 1 "
     "ORDER BY o.retained_size DESC LIMIT 20",
     "partial index on is_gc_root in SQL"),

    # ── 9. Leak suspects ─────────────────────────────────────────────
    ("leak_suspects",
     "Objects with retained > 100x shallow (top 20)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow, @retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @retainedHeapSize > @usedHeapSize * 100 "
     "ORDER BY @retainedHeapSize DESC LIMIT 20",
     "SELECT o.id, c.name AS class_name, "
     "o.shallow_size AS shallow, o.retained_size AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.retained_size > o.shallow_size * 100 "
     "ORDER BY o.retained_size DESC LIMIT 20",
     "ratio filter + ordering"),

    # ── 10. Dominator depth distribution ─────────────────────────────
    ("depth_distribution",
     "Object count per dominator depth",
     "SELECT @dominatorDepth AS depth, COUNT(*) AS cnt "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @dominatorDepth ORDER BY depth",
     "SELECT dominator_depth AS depth, COUNT(*) AS cnt "
     "FROM object WHERE dominator_depth IS NOT NULL "
     "GROUP BY dominator_depth ORDER BY depth",
     "GROUP BY cross-phase attribute"),

    # ── 11. Deep objects ─────────────────────────────────────────────
    ("deep_objects",
     "Objects at dominator depth > 20 (top 20 by retained)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@dominatorDepth AS depth, @retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @dominatorDepth > 20 "
     "ORDER BY @retainedHeapSize DESC LIMIT 20",
     "SELECT o.id, c.name AS class_name, "
     "o.dominator_depth AS depth, o.retained_size AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.dominator_depth > 20 "
     "ORDER BY o.retained_size DESC LIMIT 20",
     "index-backed range scan in SQL"),

    # ── 12. HashMap statistics ───────────────────────────────────────
    ("hashmap_stats",
     "HashMap count, total shallow, total retained",
     "SELECT COUNT(*) AS cnt, SUM(@usedHeapSize) AS shallow, "
     "SUM(@retainedHeapSize) AS retained FROM java.util.HashMap",
     "SELECT COUNT(*) AS cnt, SUM(o.shallow_size) AS shallow, "
     "SUM(o.retained_size) AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE c.name = 'java.util.HashMap'",
     "class-specific aggregation"),

    # ── 13. Category breakdown ───────────────────────────────────────
    ("category_breakdown",
     "Heap usage per category (jdk / framework / other)",
     "SELECT @category AS cat, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS shallow, "
     "SUM(@retainedHeapSize) AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @category ORDER BY retained DESC",
     "SELECT cat.name AS cat, COUNT(*) AS cnt, "
     "SUM(o.shallow_size) AS shallow, "
     "SUM(o.retained_size) AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "JOIN category cat ON c.category_id = cat.id "
     "GROUP BY cat.name ORDER BY retained DESC",
     "@category is a cross-phase late attribute in OQL"),

    # ── 14. Empty arrays ─────────────────────────────────────────────
    ("empty_arrays",
     "Zero-length arrays grouped by class",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS total "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @length = 0 "
     "GROUP BY @displayName ORDER BY cnt DESC LIMIT 20",
     "SELECT c.name AS class_name, COUNT(*) AS cnt, "
     "SUM(o.shallow_size) AS total "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.length = 0 "
     "GROUP BY c.name ORDER BY cnt DESC LIMIT 20",
     "partial index on length in SQL"),

    # ── 15. Array type summary ───────────────────────────────────────
    ("array_type_summary",
     "Array types by count and total shallow",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS total_shallow "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @length IS NOT NULL "
     "GROUP BY @displayName ORDER BY total_shallow DESC LIMIT 20",
     "SELECT c.name AS class_name, COUNT(*) AS cnt, "
     "SUM(o.shallow_size) AS total_shallow "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.length IS NOT NULL "
     "GROUP BY c.name ORDER BY total_shallow DESC LIMIT 20",
     "length-based array detection"),

    # ── 16. Top dominators (highest dominated bytes) ─────────────────
    ("top_dominators",
     "Objects with highest dominated sub-tree (retained - shallow)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow, @retainedHeapSize AS retained, "
     "@retainedHeapSize - @usedHeapSize AS dominated "
     "FROM INSTANCEOF java.lang.Object "
     "ORDER BY dominated DESC LIMIT 20",
     "SELECT o.id, c.name AS class_name, "
     "o.shallow_size AS shallow, o.retained_size AS retained, "
     "o.retained_size - o.shallow_size AS dominated "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "ORDER BY dominated DESC LIMIT 20",
     "computed column in ORDER BY"),

    # ── 17. instanceof: AbstractMap subclasses ───────────────────────
    ("instanceof_abstractmap",
     "All AbstractMap subclass instances, grouped",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@retainedHeapSize) AS retained "
     "FROM INSTANCEOF java.util.AbstractMap "
     "GROUP BY @displayName ORDER BY retained DESC LIMIT 20",
     "WITH RECURSIVE subs(id) AS ("
     "  SELECT id FROM class WHERE name = 'java.util.AbstractMap'"
     "  UNION ALL"
     "  SELECT c.id FROM class c JOIN subs s ON c.superclass_id = s.id"
     ") "
     "SELECT c.name AS class_name, COUNT(*) AS cnt, "
     "SUM(o.retained_size) AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.class_id IN (SELECT id FROM subs) "
     "GROUP BY c.name ORDER BY retained DESC LIMIT 20",
     "OQL has native INSTANCEOF; SQL needs recursive CTE"),

    # ── 18. Retained size distribution buckets ───────────────────────
    ("size_buckets",
     "Retained-size histogram (<100B, <1KB, <1MB, >=1MB)",
     "SELECT CASE "
     "WHEN @retainedHeapSize < 100 THEN \"<100B\" "
     "WHEN @retainedHeapSize < 1024 THEN \"<1KB\" "
     "WHEN @retainedHeapSize < 1048576 THEN \"<1MB\" "
     "ELSE \">=1MB\" END AS bucket, COUNT(*) AS cnt "
     "FROM INSTANCEOF java.lang.Object GROUP BY CASE "
     "WHEN @retainedHeapSize < 100 THEN \"<100B\" "
     "WHEN @retainedHeapSize < 1024 THEN \"<1KB\" "
     "WHEN @retainedHeapSize < 1048576 THEN \"<1MB\" "
     "ELSE \">=1MB\" END",
     "SELECT CASE "
     "WHEN retained_size < 100 THEN '<100B' "
     "WHEN retained_size < 1024 THEN '<1KB' "
     "WHEN retained_size < 1048576 THEN '<1MB' "
     "ELSE '>=1MB' END AS bucket, COUNT(*) AS cnt "
     "FROM object GROUP BY bucket",
     "CASE expression in GROUP BY"),

    # ── 19. Direct GC-root children ──────────────────────────────────
    ("root_children",
     "Depth-1 objects (directly dominated by virtual root)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @dominatorDepth = 0 "
     "ORDER BY @retainedHeapSize DESC LIMIT 20",
     "SELECT o.id, c.name AS class_name, o.retained_size AS retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.dominator_depth = 0 "
     "ORDER BY o.retained_size DESC LIMIT 20",
     "depth = 0 means direct root child"),

    # ── 20. Dominator class distribution ─────────────────────────────
    ("dominator_class_dist",
     "Which classes appear most as dominators?",
     "SELECT @dominatorClass AS dom_class, COUNT(*) AS cnt, "
     "SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @dominatorClass IS NOT NULL "
     "GROUP BY @dominatorClass ORDER BY total_retained DESC LIMIT 20",
     "SELECT dc.name AS dom_class, COUNT(*) AS cnt, "
     "SUM(o.retained_size) AS total_retained "
     "FROM object o "
     "JOIN class dc ON o.dominator_class_id = dc.id "
     "WHERE o.dominator_class_id IS NOT NULL "
     "GROUP BY dc.name ORDER BY total_retained DESC LIMIT 20",
     "dominator_class_id FK avoids double-join"),

    # ── 21. String value search ──────────────────────────────────────
    ("string_search",
     "Strings containing 'Exception'",
     "SELECT @objectId AS id, toString(s) AS val, "
     "@usedHeapSize AS shallow "
     "FROM java.lang.String s "
     "WHERE toString(s) LIKE \".*Exception.*\" "
     "ORDER BY @usedHeapSize DESC LIMIT 30",
     "SELECT o.id, o.value AS val, o.shallow_size AS shallow "
     "FROM object o WHERE o.value LIKE '%Exception%' "
     "ORDER BY o.shallow_size DESC LIMIT 30",
     "OQL LIKE = Java regex; SQL LIKE = glob pattern"),

    # ── 22. Per-kind breakdown ───────────────────────────────────────
    ("kind_breakdown",
     "Object count and bytes per kind (instance/obj_array/prim_array/class_obj)",
     "SELECT CASE "
     "WHEN @displayName LIKE \"boolean\\\\[\\\\]\" OR @displayName LIKE \"byte\\\\[\\\\]\" "
     "OR @displayName LIKE \"char\\\\[\\\\]\" OR @displayName LIKE \"short\\\\[\\\\]\" "
     "OR @displayName LIKE \"int\\\\[\\\\]\" OR @displayName LIKE \"long\\\\[\\\\]\" "
     "OR @displayName LIKE \"float\\\\[\\\\]\" OR @displayName LIKE \"double\\\\[\\\\]\" "
     "THEN \"prim_array\" "
     "WHEN @displayName LIKE \".*\\\\[\\\\]\" THEN \"obj_array\" "
     "ELSE \"instance\" END AS kind, "
     "COUNT(*) AS cnt, SUM(@usedHeapSize) AS shallow "
     "FROM INSTANCEOF java.lang.Object GROUP BY CASE "
     "WHEN @displayName LIKE \"boolean\\\\[\\\\]\" OR @displayName LIKE \"byte\\\\[\\\\]\" "
     "OR @displayName LIKE \"char\\\\[\\\\]\" OR @displayName LIKE \"short\\\\[\\\\]\" "
     "OR @displayName LIKE \"int\\\\[\\\\]\" OR @displayName LIKE \"long\\\\[\\\\]\" "
     "OR @displayName LIKE \"float\\\\[\\\\]\" OR @displayName LIKE \"double\\\\[\\\\]\" "
     "THEN \"prim_array\" "
     "WHEN @displayName LIKE \".*\\\\[\\\\]\" THEN \"obj_array\" "
     "ELSE \"instance\" END",
     "SELECT CASE kind "
     "WHEN 0 THEN 'instance' WHEN 1 THEN 'obj_array' "
     "WHEN 2 THEN 'prim_array' WHEN 3 THEN 'class_obj' "
     "END AS kind_name, "
     "COUNT(*) AS cnt, SUM(shallow_size) AS shallow "
     "FROM object GROUP BY kind",
     "SQL has native kind column; OQL must derive from name"),

    # ═══════════════════════════════════════════════════════════════════
    # COMPLEX AGENT QUERIES (23–27)
    # Designed for AI-agent heap analysis: multi-CTE, window functions,
    # recursive walks, string building.  These are the queries an agent
    # would run to produce a structured diagnostic report.
    # ═══════════════════════════════════════════════════════════════════

    # ── 23. Dominator ownership pattern ───────────────────────────────
    # "Which class→class dominator pairs own the most retained heap?"
    # Tells an agent the structural cause: e.g. ConcurrentHashMap$Node
    # dominates byte[] retaining 2 GB.
    ("dominator_ownership",
     "Top 30 (dominator_class -> child_class) pairs by retained heap",
     "SELECT @dominatorClass AS parent, @displayName AS child, "
     "COUNT(*) AS cnt, SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @dominatorClass IS NOT NULL "
     "GROUP BY @dominatorClass, @displayName "
     "ORDER BY total_retained DESC LIMIT 30",

     "SELECT dc.name AS parent, cc.name AS child, "
     "COUNT(*) AS cnt, SUM(o.retained_size) AS total_retained "
     "FROM object o "
     "JOIN class cc ON o.class_id = cc.id "
     "JOIN class dc ON o.dominator_class_id = dc.id "
     "WHERE o.dominator_class_id IS NOT NULL "
     "GROUP BY dc.name, cc.name "
     "ORDER BY total_retained DESC LIMIT 30",
     "structural memory ownership; 2-column GROUP BY + 2 JOINs"),

    # ── 24. GC-root subtree composition ───────────────────────────────
    # For the top 10 roots by retained, expand the full dominator
    # subtree and report the top-5 class contributors inside each one.
    # Agent use: "root X holds 500 MB; 300 MB are byte[], 100 MB
    # are HashMap$Node" → pinpoints what each root keeps alive.
    ("root_subtree_composition",
     "Top-10 GC roots: class breakdown of their dominated subtrees",
     # OQL cannot partition a subtree walk per root; best effort is
     # the root-level retained list (agent post-processes grouping).
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @root ORDER BY @retainedHeapSize DESC LIMIT 10",

     "WITH top_roots AS ( "
     "  SELECT id FROM object "
     "  WHERE is_gc_root = 1 ORDER BY retained_size DESC LIMIT 10 "
     "), "
     "subtree(root_id, obj_id) AS ( "
     "  SELECT id, id FROM top_roots "
     "  UNION ALL "
     "  SELECT s.root_id, o.id "
     "  FROM subtree s JOIN object o ON o.dominator_id = s.obj_id "
     "), "
     "per_root AS ( "
     "  SELECT s.root_id, o.class_id, "
     "         COUNT(*) AS cnt, SUM(o.shallow_size) AS shallow "
     "  FROM subtree s JOIN object o ON s.obj_id = o.id "
     "  GROUP BY s.root_id, o.class_id "
     "), "
     "ranked AS ( "
     "  SELECT p.root_id, rc.name AS root_class, "
     "         c.name AS member_class, p.cnt, p.shallow, "
     "         ROW_NUMBER() OVER "
     "           (PARTITION BY p.root_id ORDER BY p.shallow DESC) AS rn "
     "  FROM per_root p "
     "  JOIN class c  ON p.class_id = c.id "
     "  JOIN object r ON p.root_id  = r.id "
     "  JOIN class rc ON r.class_id = rc.id "
     ") "
     "SELECT root_id, root_class, member_class, cnt, shallow "
     "FROM ranked WHERE rn <= 5 "
     "ORDER BY root_id, shallow DESC",
     "recursive CTE + window ROW_NUMBER + 4 JOINs; "
     "OQL has no per-root subtree partitioning"),

    # ── 25. Package-level memory attribution ──────────────────────────
    # Rolls retained heap up to Java package prefix (first 2 segments).
    # Agent use: "com.acme owns 1.2 GB, org.apache owns 400 MB" →
    # attributes memory to subsystems for a triage summary.
    ("package_attribution",
     "Retained heap grouped by Java package (first two segments)",
     # OQL has no easy INSTR/package-extraction; fall back to class-level.
     "SELECT @displayName AS class_name, "
     "COUNT(*) AS cnt, SUM(@retainedHeapSize) AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY retained DESC LIMIT 30",

     "WITH pkg AS ( "
     "  SELECT "
     "    CASE "
     "      WHEN INSTR(c.name, '.') = 0 THEN c.name "
     "      WHEN INSTR(SUBSTR(c.name, INSTR(c.name,'.')+1), '.') > 0 "
     "      THEN SUBSTR(c.name, 1, "
     "             INSTR(c.name,'.') "
     "           + INSTR(SUBSTR(c.name, INSTR(c.name,'.')+1), '.') - 1) "
     "      ELSE SUBSTR(c.name, 1, INSTR(c.name,'.') - 1) "
     "    END AS package, "
     "    o.shallow_size, o.retained_size "
     "  FROM object o JOIN class c ON o.class_id = c.id "
     ") "
     "SELECT package, COUNT(*) AS cnt, "
     "SUM(shallow_size) AS shallow, SUM(retained_size) AS retained "
     "FROM pkg GROUP BY package ORDER BY retained DESC LIMIT 30",
     "SQL string manipulation (nested INSTR/SUBSTR); "
     "OQL lacks package-extraction → falls back to class-level"),

    # ── 26. Retained-size concentration (Lorenz curve) ────────────────
    # "What % of total retained is held by the top 10 / 100 / 1k / 10k
    # objects?"  Agent use: if top-100 hold 90%, memory is concentrated
    # in a few dominators → easy to fix.  If only 30%, it is diffuse.
    ("retained_concentration",
     "Cumulative retained-size coverage at top 10/100/1K/10K objects",
     # OQL window functions exist but cross-FROM subquery is fragile.
     "SELECT COUNT(*) AS n, SUM(@retainedHeapSize) AS total "
     "FROM INSTANCEOF java.lang.Object",

     "WITH total AS (SELECT total_retained AS heap FROM dump), "
     "ranked AS ( "
     "  SELECT retained_size, "
     "    SUM(retained_size) OVER "
     "      (ORDER BY retained_size DESC "
     "       ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS cum, "
     "    ROW_NUMBER() OVER (ORDER BY retained_size DESC) AS rn "
     "  FROM object "
     ") "
     "SELECT "
     "  MAX(CASE WHEN rn <=    10 THEN cum END)*100.0/t.heap AS top10_pct, "
     "  MAX(CASE WHEN rn <=   100 THEN cum END)*100.0/t.heap AS top100_pct, "
     "  MAX(CASE WHEN rn <=  1000 THEN cum END)*100.0/t.heap AS top1k_pct, "
     "  MAX(CASE WHEN rn <= 10000 THEN cum END)*100.0/t.heap AS top10k_pct, "
     "  t.heap AS total_retained "
     "FROM ranked, total t",
     "window SUM + conditional MAX pivot; "
     "OQL fallback is a simple count+sum (agent computes concentration)"),

    # ── 27. Dominator blame-chain (path to root) ─────────────────────
    # For the top 20 objects by retained, build a human-readable string
    # showing the full dominator chain:
    #   "byte[] ← HashMap ← LeakyCache ← MyService (root)"
    # Agent use: this is THE key diagnostic: "here is why this large
    # object is retained, step by step up to the GC root."
    ("dominator_blame_chain",
     "Top 20 objects: full dominator path to root as readable string",
     # OQL has pathToRoot(s) but returns a set, not a string path.
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@retainedHeapSize AS retained, @dominatorDepth AS depth "
     "FROM INSTANCEOF java.lang.Object "
     "ORDER BY @retainedHeapSize DESC LIMIT 20",

     "WITH top20 AS ( "
     "  SELECT id FROM object ORDER BY retained_size DESC LIMIT 20 "
     "), "
     "chain(root_id, cur_id, depth, path) AS ( "
     "  SELECT t.id, t.id, 0, c.name "
     "  FROM top20 t "
     "  JOIN object o ON t.id = o.id "
     "  JOIN class  c ON o.class_id = c.id "
     "  UNION ALL "
     "  SELECT ch.root_id, o.dominator_id, ch.depth + 1, "
     "    ch.path || ' <- ' || dc.name "
     "  FROM chain ch "
     "  JOIN object o  ON ch.cur_id = o.id "
     "  JOIN class  dc ON o.dominator_class_id = dc.id "
     "  WHERE o.dominator_id IS NOT NULL AND ch.depth < 15 "
     "), "
     "best AS ( "
     "  SELECT root_id, path, depth, "
     "    ROW_NUMBER() OVER "
     "      (PARTITION BY root_id ORDER BY depth DESC) AS rn "
     "  FROM chain "
     ") "
     "SELECT b.root_id AS id, o.retained_size AS retained, "
     "       b.depth AS chain_len, b.path "
     "FROM best b "
     "JOIN object o ON b.root_id = o.id "
     "WHERE b.rn = 1 "
     "ORDER BY o.retained_size DESC",
     "recursive CTE string-building + window dedup; "
     "OQL has pathToRoot() but returns object set, not a string"),

    # ═══════════════════════════════════════════════════════════════════
    # VIEW-BACKED QUERIES (28–35)
    # These exercise the 8 new simple views that are commonly used in
    # heap analysis.  The SQL just selects from the view; the OQL is
    # the equivalent full scan.
    # ═══════════════════════════════════════════════════════════════════

    # ── 28. Class histogram (THE classic heap query) ──────────────────
    ("view_class_histogram",
     "jmap-style class histogram: top 20 by retained",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS total_shallow, "
     "SUM(@retainedHeapSize) AS total_retained, "
     "AVG(@usedHeapSize) AS avg_shallow, "
     "AVG(@retainedHeapSize) AS avg_retained "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY total_retained DESC LIMIT 20",
     "SELECT class_name, instance_count, total_shallow, total_retained, "
     "dominated_bytes, avg_shallow, avg_retained "
     "FROM v_class_histogram "
     "ORDER BY total_retained DESC LIMIT 20",
     "SQL reads pre-aggregated view; OQL must full-scan + GROUP BY"),

    # ── 29. All strings with values ───────────────────────────────────
    ("view_strings",
     "String objects with decoded value, top 30 by retained",
     "SELECT @objectId AS id, toString(s) AS val, "
     "LENGTH(toString(s)) AS char_count, "
     "@usedHeapSize AS shallow, "
     "@retainedHeapSize AS retained "
     "FROM java.lang.String s "
     "ORDER BY @retainedHeapSize DESC LIMIT 30",
     "SELECT id, value, char_count, shallow_size, retained_size "
     "FROM v_strings "
     "ORDER BY retained_size DESC LIMIT 30",
     "SQL reads pre-decoded value column; OQL must decode each String"),

    # ── 30. Collections overview ──────────────────────────────────────
    ("view_collections",
     "Top 30 collection objects by retained (Maps, Lists, Sets, etc.)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow, @retainedHeapSize AS retained "
     "FROM INSTANCEOF java.util.AbstractCollection "
     "ORDER BY @retainedHeapSize DESC LIMIT 30",
     "SELECT id, class_name, shallow_size, retained_size "
     "FROM v_collections "
     "ORDER BY retained_size DESC LIMIT 30",
     "SQL name-pattern view is broader than OQL INSTANCEOF; "
     "catches non-JCF collections too"),

    # ── 31. Largest objects (pre-ordered) ─────────────────────────────
    ("view_largest_objects",
     "Top 50 objects by retained heap (pre-ordered view)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow, @retainedHeapSize AS retained, "
     "@retainedHeapSize - @usedHeapSize AS dominated, "
     "@dominatorDepth AS depth "
     "FROM INSTANCEOF java.lang.Object "
     "ORDER BY @retainedHeapSize DESC LIMIT 50",
     "SELECT * FROM v_largest_objects LIMIT 50",
     "SQL view is pre-ordered — zero-cost top-N via index scan"),

    # ── 32. Empty arrays (allocation waste) ───────────────────────────
    ("view_empty_arrays",
     "Zero-length arrays grouped by class",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS total_wasted "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @length = 0 "
     "GROUP BY @displayName ORDER BY cnt DESC LIMIT 20",
     "SELECT * FROM v_empty_arrays ORDER BY total_wasted DESC LIMIT 20",
     "SQL uses partial index on length; OQL full-scans"),

    # ── 33. Classloader breakdown ─────────────────────────────────────
    ("view_class_loaders",
     "Heap usage per classloader",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY total_retained DESC LIMIT 50",
     "SELECT * FROM v_class_loaders ORDER BY total_retained DESC",
     "SQL view groups by loader_id across classes; "
     "OQL has no @loaderId attribute — this OQL is a rough proxy"),

    # ── 34. Unreachable objects ────────────────────────────────────────
    ("view_unreachable",
     "Objects with no dominator (unreachable / phantom)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow, @retainedHeapSize AS retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @dominatorDepth IS NULL AND NOT @root "
     "ORDER BY @retainedHeapSize DESC LIMIT 20",
     "SELECT * FROM v_unreachable ORDER BY retained_size DESC LIMIT 20",
     "SQL checks dominator_depth IS NULL AND is_gc_root = 0"),

    # ── 35. Retained by class (minimal fast triage) ───────────────────
    ("view_retained_by_class",
     "Per-class retained totals (minimal 3-column fast triage)",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY total_retained DESC LIMIT 20",
     "SELECT * FROM v_retained_by_class "
     "ORDER BY total_retained DESC LIMIT 20",
     "minimal view — just the 3 columns you always want first"),

    # ═══════════════════════════════════════════════════════════════════
    # EXTENDED QUERIES (36–45)
    # 10 additional pairs covering class fields, superclass hierarchy,
    # shallow ranking, GC root types, string length histograms, etc.
    # ═══════════════════════════════════════════════════════════════════

    # ── 36. Top classes by shallow size ──────────────────────────────
    ("top_classes_shallow",
     "Top 20 classes by total shallow size",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS total_shallow "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY total_shallow DESC LIMIT 20",
     "SELECT name AS class_name, instance_count AS cnt, "
     "total_shallow FROM class ORDER BY total_shallow DESC LIMIT 20",
     "SQL reads pre-aggregated class table (no scan)"),

    # ── 37. Average shallow size per class ────────────────────────────
    ("avg_shallow_per_class",
     "Average shallow size per class (top 20 by avg, min 100 instances)",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "AVG(@usedHeapSize) AS avg_shallow "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName HAVING COUNT(*) >= 100 "
     "ORDER BY avg_shallow DESC LIMIT 20",
     "SELECT c.name AS class_name, c.instance_count AS cnt, "
     "c.total_shallow * 1.0 / c.instance_count AS avg_shallow "
     "FROM class c WHERE c.instance_count >= 100 "
     "ORDER BY avg_shallow DESC LIMIT 20",
     "SQL divides pre-aggregated totals; OQL computes AVG on scan"),

    # ── 38. String length histogram ───────────────────────────────────
    ("string_length_hist",
     "String count by length bucket (0, 1-10, 11-100, 101-1000, >1000)",
     # OQL GROUP BY CASE with computed expressions (refwalk @length or toString) is
     # unsupported; approximate with @displayName GROUP BY counting strings with
     # s.value.@length <= N using separate WHERE filters per bucket.
     "SELECT @displayName AS class_name, COUNT(*) AS cnt "
     "FROM java.lang.String s "
     "WHERE s.value.@length <= 100 "
     "GROUP BY @displayName",
     "SELECT CASE "
     "WHEN char_count = 0 THEN 'empty' "
     "WHEN char_count <= 10 THEN 'tiny' "
     "WHEN char_count <= 100 THEN 'short' "
     "WHEN char_count <= 1000 THEN 'medium' "
     "ELSE 'long' END AS bucket, COUNT(*) AS cnt "
     "FROM v_strings GROUP BY bucket ORDER BY cnt DESC",
     "OQL GROUP BY CASE with computed @length is not supported; "
     "OQL query counts strings with length <=100 for a partial check only"),

    # ── 39. Exception object count ────────────────────────────────────
    ("exception_count",
     "Count of Throwable subclass instances by class",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS shallow "
     "FROM INSTANCEOF java.lang.Throwable "
     "GROUP BY @displayName ORDER BY cnt DESC LIMIT 20",
     "WITH RECURSIVE subs(id) AS ("
     "  SELECT id FROM class WHERE name = 'java.lang.Throwable'"
     "  UNION ALL"
     "  SELECT c.id FROM class c JOIN subs s ON c.superclass_id = s.id"
     ") "
     "SELECT c.name AS class_name, COUNT(*) AS cnt, "
     "SUM(o.shallow_size) AS shallow "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.class_id IN (SELECT id FROM subs) "
     "GROUP BY c.name ORDER BY cnt DESC LIMIT 20",
     "OQL has native INSTANCEOF; SQL needs recursive CTE"),

    # ── 40. Shallow top-N without retained ───────────────────────────
    ("top_shallow_objects",
     "Top 20 objects by shallow size only (no retained needed)",
     "SELECT @objectId AS id, @displayName AS class_name, "
     "@usedHeapSize AS shallow "
     "FROM INSTANCEOF java.lang.Object "
     "ORDER BY @usedHeapSize DESC LIMIT 20",
     "SELECT o.id, c.name AS class_name, o.shallow_size AS shallow "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "ORDER BY o.shallow_size DESC LIMIT 20",
     "index-backed top-N in SQL; OQL full scan"),

    # ── 41. Class fields summary ──────────────────────────────────────
    ("class_fields_summary",
     "Classes with most declared fields (top 20)",
     # OQL has no field metadata introspection
     "SELECT @displayName AS class_name, COUNT(*) AS objects "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY objects DESC LIMIT 20",
     "SELECT c.name AS class_name, COUNT(cf.ordinal) AS field_count, "
     "c.instance_count AS objects "
     "FROM class c LEFT JOIN class_field cf ON cf.class_id = c.id "
     "GROUP BY c.id ORDER BY field_count DESC LIMIT 20",
     "SQL has class_field table; OQL has no field metadata"),

    # ── 42. GC root type breakdown ────────────────────────────────────
    ("gc_root_types",
     "GC root counts and total retained by root kind (top 20)",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@retainedHeapSize) AS total_retained "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @root GROUP BY @displayName ORDER BY total_retained DESC LIMIT 20",
     "SELECT c.name AS class_name, COUNT(*) AS cnt, "
     "SUM(o.retained_size) AS total_retained "
     "FROM object o JOIN class c ON o.class_id = c.id "
     "WHERE o.is_gc_root = 1 "
     "GROUP BY c.name ORDER BY total_retained DESC LIMIT 20",
     "SQL groups GC roots by class; OQL @root is a boolean filter"),

    # ── 43. Superclass chain lookup ───────────────────────────────────
    ("superclass_chain",
     "All subclasses of java.util.AbstractMap (recursive)",
     "SELECT @displayName AS class_name, COUNT(*) AS instances "
     "FROM INSTANCEOF java.util.AbstractMap "
     "GROUP BY @displayName ORDER BY instances DESC LIMIT 30",
     "WITH RECURSIVE hier(id, name, depth) AS ("
     "  SELECT id, name, 0 FROM class WHERE name = 'java.util.AbstractMap'"
     "  UNION ALL"
     "  SELECT c.id, c.name, h.depth+1 "
     "  FROM class c JOIN hier h ON c.superclass_id = h.id"
     ") "
     "SELECT h.name AS class_name, COALESCE(c.instance_count, 0) AS instances "
     "FROM hier h LEFT JOIN class c ON h.id = c.id "
     "ORDER BY instances DESC LIMIT 30",
     "SQL recursive CTE walks class hierarchy; OQL has native INSTANCEOF"),

    # ── 44. Dominator depth percentiles ──────────────────────────────
    ("dominator_depth_percentiles",
     "Dominator depth P50/P90/P99 across all objects",
     "SELECT AVG(@dominatorDepth) AS avg_depth, "
     "MIN(@dominatorDepth) AS min_depth, "
     "MAX(@dominatorDepth) AS max_depth "
     "FROM INSTANCEOF java.lang.Object "
     "WHERE @dominatorDepth IS NOT NULL",
     "SELECT AVG(dominator_depth) AS avg_depth, "
     "MIN(dominator_depth) AS min_depth, "
     "MAX(dominator_depth) AS max_depth, "
     "PERCENTILE(dominator_depth, 50) AS p50, "
     "PERCENTILE(dominator_depth, 90) AS p90, "
     "PERCENTILE(dominator_depth, 99) AS p99 "
     "FROM object WHERE dominator_depth IS NOT NULL",
     "SQL has PERCENTILE function; OQL only has MIN/MAX/AVG"),

    # ── 45. Objects per classloader ───────────────────────────────────
    ("objects_per_loader",
     "Total objects and shallow bytes per classloader",
     "SELECT @displayName AS class_name, COUNT(*) AS cnt, "
     "SUM(@usedHeapSize) AS shallow "
     "FROM INSTANCEOF java.lang.Object "
     "GROUP BY @displayName ORDER BY cnt DESC LIMIT 20",
     "SELECT "
     "COALESCE(lc.name, 'bootstrap') AS loader_class, "
     "COUNT(DISTINCT c.id) AS classes, "
     "SUM(c.instance_count) AS objects, "
     "SUM(c.total_shallow) AS shallow "
     "FROM class c "
     "LEFT JOIN object lo ON c.loader_id = lo.id "
     "LEFT JOIN class lc ON lo.class_id = lc.id "
     "GROUP BY c.loader_id ORDER BY objects DESC LIMIT 20",
     "SQL groups by loader_id; OQL has no @loaderId"),
]


# ═══════════════════════════════════════════════════════════════════════
# BENCHMARK ENGINE
# ═══════════════════════════════════════════════════════════════════════

@dataclass
class QueryResult:
    name: str
    desc: str
    oql_rows: int = 0
    sql_rows: int = 0
    oql_time_ms: float = 0.0
    sql_time_ms: float = 0.0
    oql_error: str = ""
    sql_error: str = ""
    notes: str = ""

    @property
    def match(self) -> str:
        if self.oql_error or self.sql_error:
            return "ERR"
        if self.oql_rows == self.sql_rows:
            return "=="
        return f"{self.oql_rows} vs {self.sql_rows}"

    @property
    def speedup(self) -> str:
        if self.oql_error or self.sql_error:
            return "-"
        if self.sql_time_ms < 0.01:
            return "inf"
        ratio = self.oql_time_ms / max(self.sql_time_ms, 0.001)
        if ratio >= 1:
            return f"SQL {ratio:.1f}x"
        return f"OQL {1/ratio:.1f}x"


def run_oql(binary: str, hprof: str, oql: str, timeout: int = 300) -> Tuple[int, float, str]:
    """Run a single OQL query, return (row_count, time_ms, error)."""
    t0 = time.perf_counter()
    try:
        cmd = binary_argv(binary) + [
            "heap", "query", hprof,
            "--oql", oql,
            "--json",
        ]
        r = subprocess.run(
            cmd,
            capture_output=True, text=True, timeout=timeout,
        )
        elapsed = (time.perf_counter() - t0) * 1000
        if r.returncode != 0:
            # Try to extract a useful error message.
            # ariadne writes a multi-line decorated error box; extract the first
            # `×` or `Error` line (the actual message) instead of the box-drawing
            # footer line (`───╯`) that `[-1]` would give us.
            err_text = (r.stderr or r.stdout or "exit code " + str(r.returncode)).strip()
            lines = err_text.splitlines()
            # Look for the diagnostic message line (ariadne marks it with × or ×)
            msg_line = next(
                (l for l in lines if "×" in l or "Error" in l or "error" in l),
                lines[-1] if lines else err_text,
            )
            err = msg_line.strip()[:300]
            return 0, elapsed, err
        # Parse JSON: current CLI returns a single object; keep legacy array support.
        data = json.loads(r.stdout)
        if isinstance(data, dict):
            if data.get("error"):
                return 0, elapsed, str(data["error"])[:200]
            return int(data.get("row_count", len(data.get("rows", [])))), elapsed, ""
        if isinstance(data, list) and len(data) > 0:
            qr = data[0]
            if qr.get("error"):
                return 0, elapsed, qr["error"][:200]
            return qr.get("row_count", len(qr.get("rows", []))), elapsed, ""
        return 0, elapsed, "empty JSON response"
    except subprocess.TimeoutExpired:
        elapsed = (time.perf_counter() - t0) * 1000
        return 0, elapsed, f"TIMEOUT ({timeout}s)"
    except Exception as e:
        elapsed = (time.perf_counter() - t0) * 1000
        return 0, elapsed, str(e)[:200]


def run_sql(db_path: str, sql: str) -> Tuple[int, float, str]:
    """Run a single SQL query, return (row_count, time_ms, error)."""
    t0 = time.perf_counter()
    try:
        conn = sqlite3.connect(db_path)
        cur = conn.execute(sql)
        rows = cur.fetchall()
        elapsed = (time.perf_counter() - t0) * 1000
        conn.close()
        return len(rows), elapsed, ""
    except Exception as e:
        elapsed = (time.perf_counter() - t0) * 1000
        return 0, elapsed, str(e)[:200]


def build_cache(binary: str, hprof: str) -> Tuple[float, str]:
    """Load cache with graph mode.  Returns (time_ms, error)."""
    t0 = time.perf_counter()
    cmd = binary_argv(binary) + ["heap", "load", hprof, "--with-graph"]
    r = subprocess.run(
        cmd,
        capture_output=True, text=True,
    )
    elapsed = (time.perf_counter() - t0) * 1000
    if r.returncode != 0:
        return elapsed, (r.stderr or "").strip().split('\n')[-1][:300]
    return elapsed, ""


def export_db(binary: str, hprof: str, db_path: str) -> Tuple[float, str]:
    """Export to SQLite (with edges + strings).  Returns (time_ms, error)."""
    t0 = time.perf_counter()
    # Edge export is optional for most aggregate benchmark queries and can be
    # significantly slower on large dumps. Keep it off for stable runs.
    cmd = binary_argv(binary) + ["heap", "export-db", hprof, db_path, "--no-edges"]
    r = subprocess.run(
        cmd,
        capture_output=True, text=True,
    )
    elapsed = (time.perf_counter() - t0) * 1000
    if r.returncode != 0:
        return elapsed, (r.stderr or "").strip().split('\n')[-1][:300]
    return elapsed, ""


def db_stats(db_path: str) -> dict:
    """Read basic stats from the exported DB."""
    conn = sqlite3.connect(db_path)
    stats = {}
    try:
        row = conn.execute("SELECT object_count, total_shallow, total_retained FROM dump").fetchone()
        if row:
            stats["objects"] = row[0]
            stats["shallow"] = row[1]
            stats["retained"] = row[2]
        stats["classes"] = conn.execute("SELECT COUNT(*) FROM class").fetchone()[0]
        stats["db_size_mb"] = os.path.getsize(db_path) / (1024 * 1024)
    except Exception:
        pass
    conn.close()
    return stats


# ═══════════════════════════════════════════════════════════════════════
# OUTPUT FORMATTING
# ═══════════════════════════════════════════════════════════════════════

def print_header(title: str):
    print(f"\n{'=' * 72}")
    print(f"  {title}")
    print(f"{'=' * 72}\n")


def print_build_table(cache_ms: float, cache_err: str,
                      export_ms: float, export_err: str,
                      stats: dict, db_path: str):
    print_header("BUILD PHASE")
    print(f"| Phase           | Time        | Notes")
    print(f"|-----------------|-------------|------")
    print(f"| Cache build     | {cache_ms:>8.0f} ms | "
          f"{'ERROR: ' + cache_err if cache_err else 'with --with-graph'}")
    db_mb = stats.get("db_size_mb", 0)
    export_note = f"ERROR: {export_err}" if export_err else f"{db_mb:.1f} MB"
    print(f"| DB export       | {export_ms:>8.0f} ms | {export_note}")
    print()
    if stats:
        print(f"  Objects: {stats.get('objects', '?'):>12,}")
        print(f"  Classes: {stats.get('classes', '?'):>12,}")
        print(f"  Shallow: {stats.get('shallow', 0):>12,} bytes")
        print(f"  Retained:{stats.get('retained', 0):>12,} bytes")
        print(f"  DB file: {stats.get('db_size_mb', 0):>12.1f} MB")
        print(f"  DB path: {db_path}")
    print()


def print_query_table(results: List[QueryResult]):
    print_header("QUERY RESULTS")

    # Header
    print(f"| {'#':>2} | {'Name':<26} | {'OQL rows':>8} | {'SQL rows':>8} "
          f"| {'Match':>6} | {'OQL ms':>9} | {'SQL ms':>9} | {'Winner':>12} |")
    print(f"|{'─'*4}|{'─'*28}|{'─'*10}|{'─'*10}"
          f"|{'─'*8}|{'─'*11}|{'─'*11}|{'─'*14}|")

    oql_total = 0.0
    sql_total = 0.0
    matches = 0
    errors = 0

    for i, r in enumerate(results, 1):
        oql_total += r.oql_time_ms
        sql_total += r.sql_time_ms
        if r.oql_error or r.sql_error:
            errors += 1
        elif r.oql_rows == r.sql_rows:
            matches += 1

        oql_r = f"{r.oql_rows:>8}" if not r.oql_error else "ERR"
        sql_r = f"{r.sql_rows:>8}" if not r.sql_error else "ERR"
        oql_t = f"{r.oql_time_ms:>8.1f}" if not r.oql_error else "—"
        sql_t = f"{r.sql_time_ms:>8.1f}" if not r.sql_error else "—"

        print(f"| {i:>2} | {r.name:<26} | {oql_r:>8} | {sql_r:>8} "
              f"| {r.match:>6} | {oql_t:>8} ms | {sql_t:>8} ms | {r.speedup:>12} |")

    # Footer
    n = len(results)
    print(f"|{'─'*4}|{'─'*28}|{'─'*10}|{'─'*10}"
          f"|{'─'*8}|{'─'*11}|{'─'*11}|{'─'*14}|")
    ratio = oql_total / max(sql_total, 0.001) if sql_total > 0 else 0
    print(f"|    | {'TOTAL':26} | {' ':>8} | {' ':>8} "
          f"| {matches}/{n:>4} | {oql_total:>8.0f} ms | {sql_total:>8.0f} ms "
          f"| {'SQL ' + f'{ratio:.0f}x' if ratio >= 1 else 'OQL ' + f'{1/ratio:.0f}x':>12} |")
    print()


def print_error_details(results: List[QueryResult]):
    errs = [(r.name, r.oql_error, r.sql_error) for r in results
            if r.oql_error or r.sql_error]
    if not errs:
        return
    print_header("ERRORS")
    for name, oql_e, sql_e in errs:
        if oql_e:
            print(f"  [{name}] OQL: {oql_e}")
        if sql_e:
            print(f"  [{name}] SQL: {sql_e}")
    print()


def print_gaps():
    print_header("OQL vs SQL COVERAGE GAPS")
    print("""\
Features OQL has that SQL v4 CANNOT express:
  1. Java instance field values    (WHERE x.size > 100)
  2. @objectAddress                (dropped for space)
  3. @fillRatio                    (not cached)
  4. @collectionSize               (NULL in export — not in cache)
  5. Array element access           (base[i], base[0:10])
  6. jsonify(obj, depth)            (multi-level JSON expansion)
  7. FROM ENTRIES <collection>      (collection unwrapping)
  8. FROM __threads__               (thread metadata)
  9. @GCRootInfo                    (root type detail)
  10. OQL LIKE = Java regex          (SQL LIKE = glob; different semantics)
  11. PERCENTILE / MEDIAN            (not SQLite built-ins)
  12. Boxed-type unboxing            (intValue(), longValue(), etc.)

Features SQL v4 has that OQL CANNOT express:
  1. v_class_hierarchy              (recursive CTE superclass tree)
  2. v_duplicate_strings            (pre-aggregated waste analysis)
    3. v_class_fields                 (field metadata table — no OQL equiv)
    4. v_references / v_incoming_refs (field-name dictionary join)
    5. v_category_breakdown           (pre-aggregated by category)
    6. v_depth_distribution           (dominator-depth histogram)
    7. v_leak_suspects                (retention ratio filter)
    8. class.instance_size            (declared byte size per class)
    9. class.loader_id                (classloader identity)
    10. WINDOW functions on heap data  (ROW_NUMBER, RANK, LAG, LEAD)
    11. Arbitrary recursive CTEs       (dominator-path, BFS, class tree)
""")


# ═══════════════════════════════════════════════════════════════════════
# MAIN
# ═══════════════════════════════════════════════════════════════════════

def main():
    ap = argparse.ArgumentParser(
        description="Benchmark OQL vs SQL queries on a heap dump")
    ap.add_argument("hprof", help="Path to .hprof heap dump file")
    ap.add_argument("--binary", default="hprof-analyzer",
                    help="Path to hprof-analyzer binary (default: on PATH)")
    ap.add_argument("--db", default=None,
                    help="Path for SQLite DB (default: <hprof>.sqlite in temp dir)")
    ap.add_argument("--warm", type=int, default=1,
                    help="Warm-up runs per query (not timed; default: 1)")
    ap.add_argument("--timeout", type=int, default=300,
                    help="Per-query OQL timeout in seconds (default: 300)")
    ap.add_argument("--skip-build", action="store_true",
                    help="Skip cache/DB build (assume already done)")
    ap.add_argument("--only", nargs="*", default=None,
                    help="Run only named queries (space-separated)")
    args = ap.parse_args()

    hprof = os.path.abspath(args.hprof)
    if not os.path.isfile(hprof):
        print(f"ERROR: {hprof} not found", file=sys.stderr)
        sys.exit(1)

    binary = args.binary
    db_path = args.db or os.path.join(
        tempfile.gettempdir(),
        Path(hprof).stem + "_bench.sqlite"
    )

    hprof_mb = os.path.getsize(hprof) / (1024 * 1024)
    print(f"\n  Heap dump:  {hprof} ({hprof_mb:.1f} MB)")
    print(f"  Binary:     {binary}")
    print(f"  SQLite DB:  {db_path}")
    print(f"  Warm-up:    {args.warm} run(s) per query")

    # ── Build phase ──────────────────────────────────────────────────
    cache_ms, cache_err = 0.0, ""
    export_ms, export_err = 0.0, ""

    if not args.skip_build:
        print("\n  [1/3] Building cache (heap load --with-graph)...")
        cache_ms, cache_err = build_cache(binary, hprof)
        if cache_err:
            print(f"  WARN: cache build error: {cache_err}", file=sys.stderr)

        print(f"  [2/3] Exporting to SQLite ({db_path})...")
        export_ms, export_err = export_db(binary, hprof, db_path)
        if export_err:
            print(f"  ERROR: export failed: {export_err}", file=sys.stderr)
            sys.exit(1)
    else:
        print("\n  Skipping build (--skip-build)")
        if not os.path.isfile(db_path):
            print(f"  ERROR: DB not found: {db_path}", file=sys.stderr)
            sys.exit(1)

    stats = db_stats(db_path)
    print_build_table(cache_ms, cache_err, export_ms, export_err, stats, db_path)

    # ── Query phase ──────────────────────────────────────────────────
    queries = QUERIES
    if args.only:
        only_set = set(args.only)
        queries = [q for q in queries if q[0] in only_set]
        if not queries:
            print(f"  No matching queries. Available: "
                  f"{', '.join(q[0] for q in QUERIES)}", file=sys.stderr)
            sys.exit(1)

    print(f"  [3/3] Running {len(queries)} queries...\n")
    results: List[QueryResult] = []

    for qi, (name, desc, oql, sql, notes) in enumerate(queries, 1):
        qr = QueryResult(name=name, desc=desc, notes=notes)
        label = f"  [{qi:>2}/{len(queries)}] {name}"
        print(f"{label:<42}", end="", flush=True)

        # Warm-up (not timed)
        for _ in range(args.warm):
            run_sql(db_path, sql)
            # OQL warm-up is expensive (subprocess), skip for warm > 1
            if args.warm <= 1:
                run_oql(binary, hprof, oql, timeout=args.timeout)

        # Timed runs
        qr.sql_rows, qr.sql_time_ms, qr.sql_error = run_sql(db_path, sql)
        qr.oql_rows, qr.oql_time_ms, qr.oql_error = run_oql(
            binary, hprof, oql, timeout=args.timeout)

        status = "OK" if qr.match == "==" else qr.match
        print(f"  OQL:{qr.oql_time_ms:>7.0f}ms  SQL:{qr.sql_time_ms:>7.0f}ms  "
              f"rows:{status}")

        results.append(qr)

    # ── Report ───────────────────────────────────────────────────────
    print_query_table(results)
    print_error_details(results)
    print_gaps()


if __name__ == "__main__":
    main()
