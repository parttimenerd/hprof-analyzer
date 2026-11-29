# SQLite Export — `heap export-db` *(experimental)*

> **Status: experimental.**  The schema is stabilising but may change between
> minor releases.  SQL queries written against it may need updates after
> upgrades.

`hprof-analyzer` can export a fully analysed heap dump to a SQLite database:

```console
$ hprof-analyzer heap export-db dump.hprof dump.sqlite
```

The resulting `.sqlite` file contains every object, class, and reference from
the heap analysis in a queryable relational form.  You can then run arbitrary
SQL against it — from the `sqlite3` CLI, Python `sqlite3`, DBeaver, DataGrip,
Jupyter, or any tool that speaks SQLite.

---

## Why bother?

OQL (`hprof-analyzer heap query`) is the natural language for heap analysis and
covers the vast majority of tasks.  But it has two structural limits:

1. **No indexes** — every OQL query is a full heap scan.  On a 300 MB dump with
   350 K objects, even a simple count takes ~600 ms because every object must be
   visited.
2. **Limited query expressiveness** — OQL has no window functions, no recursive
   CTEs, no arbitrary cross-query joins, and no way to express a full dominator
   path as a string.

The SQLite export addresses both:

- **Indexes ship with the database** — 14 covering indexes are created after
  bulk insert, so top-N, filtered, and join queries hit the index and return in
  1–30 ms instead of hundreds of milliseconds.
- **Full SQL** — recursive CTEs for class hierarchy or dominator-path walks,
  window functions for cumulative distributions, arbitrary string manipulation,
  multi-table joins, and subqueries all work.

### When to use OQL vs SQLite export

| Situation | Recommendation |
|-----------|----------------|
| Interactive exploration, quick counts, field-value filters (`WHERE x.size > 100`) | **OQL** — no setup needed, field values available |
| Top-N objects/classes, filtered lists | **OQL** (`heap query`) — simple and fast enough |
| Repeated queries against the same dump | **SQLite** — build once, query in <5 ms |
| Recursive CTE (dominator path, class hierarchy) | **SQLite only** |
| Window functions (Lorenz curve, running totals) | **SQLite only** |
| External tooling (Jupyter, DBeaver, DataGrip) | **SQLite** |
| Need Java field *values* (instance fields) | **OQL only** — not in export |
| OQL query takes >500 ms and you run it repeatedly | **SQLite** |

---

## Verdict

**SQL wins every query on every dump, by 12–55×.**

Benchmarked across 45 heap-analysis queries on five dumps (103 K to 10 M
objects, Apple M4 Pro):

| Dump | Objects | OQL total | SQL total | Speedup | Rows matching |
|------|---------|-----------|-----------|---------|---------------|
| `01_StaticCacheLeak` | 103 K | 16 432 ms | 296 ms | **55×** | 35/45 |
| `04_UnboundedCollectionLeak` | 295 K | 26 461 ms | 906 ms | **29×** | 36/45 |
| `18_OversizedHashMapWaste` | 362 K | 38 148 ms | 1 216 ms | **31×** | 36/45 |
| `java_pid4244` | 10 555 K | 619 834 ms | 37 130 ms | **17×** | 37/45 |
| `java_pid6975` | 6 642 K | 361 620 ms | 29 422 ms | **12×** | 39/45 |

The speedup narrows as dumps grow larger (B-tree pages stop fitting in the OS
page cache), but even at 10 M objects the factor is 17×.  The 6–10 non-matching
rows are **known capability gaps**, not bugs — primarily SQL-only queries (class
loader grouping, recursive subtree composition) that have no OQL equivalent.

**When NOT to export:** if you need live Java instance field values (`x.size`,
`x.name`), you must use OQL — field values are not stored in the analysis cache
and therefore not in the export.  For everything else — repeated queries,
external tools, recursive traversals, window functions — export first.

To generate the benchmark yourself:

```console
$ python3 tools/oql_vs_sql.py heap.hprof
$ python3 tools/oql_vs_sql.py heap.hprof --plots docs/bench/ --markdown docs/bench/results.md
```

---

## Quick start

```console
# Export (builds analysis cache first if not already built)
$ hprof-analyzer heap export-db dump.hprof dump.sqlite

# Query with sqlite3
$ sqlite3 dump.sqlite "SELECT c.name, COUNT(*) n
    FROM object o JOIN class c ON o.class_id = c.id
    GROUP BY c.name ORDER BY n DESC LIMIT 20"

# Or use the pre-built class histogram view
$ sqlite3 dump.sqlite "SELECT * FROM v_class_histogram ORDER BY total_retained DESC LIMIT 20"
```

Skip edge export (smaller DB, still covers 95% of queries):
```console
$ hprof-analyzer heap export-db dump.hprof dump.sqlite --no-edges
```

Skip String decoding (faster export, `value` column is NULL):
```console
$ hprof-analyzer heap export-db dump.hprof dump.sqlite --no-strings
```

---

## Performance numbers

The table below was measured on an Apple M4 Pro (developer laptop, Mac).
All numbers are from a cold start (no warm SQLite page cache); the OQL column
includes one warm-up run per query.

### Build phase (export time and database size)

| Dump | Dump size | Objects | Cache build | DB export | DB size |
|------|-----------|---------|-------------|-----------|---------|
| `01_StaticCacheLeak` | 68.6 MB | 103 K | 22 ms | 654 ms | 17.1 MB |
| `04_UnboundedCollectionLeak` | 74.6 MB | 295 K | 1 202 ms | 1 244 ms | 46.6 MB |
| `18_OversizedHashMapWaste` | 256 MB | 362 K | 75 ms | 1 491 ms | 57.2 MB |
| `java_pid4244.hprof` | 111 MB (zip) | 10 555 K | 204 ms | 50 267 ms | 1 641.5 MB |
| `java_pid6975.hprof` | 536 MB | 6 642 K | 262 ms | 36 404 ms | 1 037.8 MB |

> **Rough sizing rule:** DB ≈ 160 bytes/object (no edges).  With edges, add
> ~20–40 bytes per reference (varies by object graph density).

The cache build ("heap load") is a one-time cost shared with all other
subcommands.  If you already ran `heap report` or `heap query`, it is instant
on the second run.

### Query speedup (OQL vs SQL, 45 queries, Apple M4 Pro)

See [Verdict](#verdict) for the summary table.  Detail per dump:

| Dump | Objects | OQL total | SQL total | Speedup | Matching rows |
|------|---------|-----------|-----------|---------|---------------|
| `01_StaticCacheLeak` | 103 K | 16 432 ms | 296 ms | **SQL 55×** | 35/45 |
| `04_UnboundedCollectionLeak` | 295 K | 26 461 ms | 906 ms | **SQL 29×** | 36/45 |
| `18_OversizedHashMapWaste` | 362 K | 38 148 ms | 1 216 ms | **SQL 31×** | 36/45 |
| `java_pid4244.hprof` | 10 555 K | 619 834 ms | 37 130 ms | **SQL 17×** | 37/45 |
| `java_pid6975.hprof` | 6 642 K | 361 620 ms | 29 422 ms | **SQL 12×** | 39/45 |

SQL wins every query on every dump.  Speedup ranges from **12× to 55×** and
narrows as dumps grow larger because SQL B-tree pages no longer fit in the OS
page cache.

The 6–10/45 non-matching rows are **not bugs** but known capability gaps:

| Gap | Queries affected | Root cause |
|-----|-----------------|------------|
| `biggest_byte_arrays` scope | 1 | OQL returns `byte[]` only; SQL `kind = 2` returns all primitive arrays |
| `kind_breakdown` class-object kind | 1 | OQL `INSTANCEOF Object` excludes class objects |
| `root_subtree_composition` | 1 | Complex recursive subquery not expressible in OQL |
| `view_class_loaders`, `objects_per_loader` | 2 | SQL groups by `loader_id`; OQL has no `@loaderId` |
| `view_unreachable` | 1 | Different reachability detection method |
| `string_length_hist`, `dominator_blame_chain`, `superclass_chain`, `package_attribution` | 4 | Minor semantic differences (grouping strategy, row limits) |

### Memory (RSS)

The benchmark script does not measure RSS directly.  Here is what to expect:

- **OQL queries** load the full analysis cache into memory — typically
  3–10× the dump file size, depending on how many pass-2 structures are
  resident.  Every query holds that footprint.
- **SQLite queries** do not load the full database; SQLite uses the OS page
  cache (default 2 MB working set) and reads only the pages touched by each
  query.  For typical aggregate queries against a 50 MB database, peak RSS
  stays well under 100 MB.
- **Export phase** spends most of its memory on the same analysis cache as
  OQL, plus temporary write buffers.  The `.sqlite` file itself is written
  to disk page-by-page.

> **Verdict:** For memory-constrained environments, OQL and SQLite export
> share the same upfront analysis cost (the cache).  After that, SQL queries
> are cheaper in RAM because they page-on-demand from the `.sqlite` file
> rather than keeping the full retained/dominator arrays warm.

---

### Why is OQL slower?

OQL and SQL have different design goals:

| Aspect | OQL | SQLite |
|--------|-----|--------|
| **Data access** | Full heap scan on every query | B-tree indexes; many queries are index-only |
| **Parallelism** | Single-pass, single-thread | Query planner uses covering indexes |
| **Query engine** | Custom minimal interpreter | SQLite's mature query planner |
| **Object values** | Access live instance fields | No field values (not in export) |
| **Startup cost** | ~150–600 ms (parse + warm JIT) | <1 ms (open DB file) |
| **Expressiveness** | INSTANCEOF, field navigation, toString() | Recursive CTEs, window functions, JOINs |

The dominant cost in OQL is the full heap scan: every object is visited
regardless of which filter or column is used.  On a 350 K-object heap, that is
~350 K loop iterations × class-name lookup × attribute resolution — no index
short-circuits any of it.  SQL can answer `ORDER BY retained_size DESC LIMIT 20`
by reading 20 entries from the `object_by_retained_desc` covering index, never
touching the rest of the table.

---

## Schema

The database has 7 tables and 21 views.

### Tables

#### `dump` (singleton)

One row with file and heap metadata.

| Column | Type | Description |
|--------|------|-------------|
| `id` | INTEGER | Always 1 |
| `source_name` | TEXT | Dump file basename |
| `file_size` | INTEGER | Raw dump size (bytes) |
| `format` | TEXT | HPROF header string |
| `id_size` | INTEGER | Object-ID byte width (4 or 8) |
| `ref_size` | INTEGER | Reference pointer size (4 if compressed oops, else `id_size`) |
| `object_count` | INTEGER | Total object count |
| `total_shallow` | INTEGER | Sum of all shallow sizes (bytes) |
| `total_retained` | INTEGER | Sum of all retained sizes (bytes) |
| `timestamp_ms` | INTEGER | HPROF header timestamp (ms since epoch) |

#### `category`

Small lookup table (3–10 rows) for class categories.

| Column | Type | Description |
|--------|------|-------------|
| `id` | INTEGER PRIMARY KEY | — |
| `name` | TEXT UNIQUE | `"jdk"` \| `"framework"` \| `"other"` \| user-defined |

#### `class`

One row per classloader-distinct class.

| Column | Type | Description |
|--------|------|-------------|
| `id` | INTEGER PRIMARY KEY | HPROF class object address |
| `name` | TEXT | Fully-qualified class name (dot-separated) |
| `instance_count` | INTEGER | Number of live instances |
| `total_shallow` | INTEGER | Sum of shallow sizes across all instances |
| `total_retained` | INTEGER | Sum of retained sizes across all instances |
| `loader_id` | INTEGER | Classloader object address (0 = bootstrap) |
| `category_id` | INTEGER FK | → `category.id` |
| `superclass_id` | INTEGER FK | → `class.id` (NULL = root class) |
| `instance_size` | INTEGER | Declared instance byte size from HPROF CLASS_DUMP (NULL if unknown) |

#### `class_field`

Per-class declared instance fields, reconstructed from HPROF.

| Column | Type | Description |
|--------|------|-------------|
| `class_id` | INTEGER FK | → `class.id` |
| `field_name` | TEXT | Java field name |
| `field_type` | TEXT | `"int"` \| `"long"` \| `"Object"` \| `"boolean"` \| … |
| `ordinal` | INTEGER | 0-based position in HPROF field order |

#### `field_name`

Dictionary table for reference edge field names (saves space on large graphs).

| Column | Type | Description |
|--------|------|-------------|
| `id` | INTEGER PRIMARY KEY | 0 = "no field name" |
| `name` | TEXT UNIQUE | Java field name string |

#### `object`

One row per heap object (the main table). Dense index = `@objectId` in OQL.

| Column | Type | Description |
|--------|------|-------------|
| `id` | INTEGER PRIMARY KEY | Dense object index (= OQL `@objectId`) |
| `class_id` | INTEGER FK | → `class.id` (NULL for primitive arrays) |
| `kind` | INTEGER | 0 = instance, 1 = object array, 2 = primitive array, 3 = class object |
| `shallow_size` | INTEGER | Bytes (= OQL `@usedHeapSize`) |
| `retained_size` | INTEGER | Bytes (= OQL `@retainedHeapSize`) |
| `dominator_id` | INTEGER FK | → `object.id` (immediate dominator; NULL = GC root / unreachable) |
| `dominator_class_id` | INTEGER FK | → `class.id` for dominator's class (denormalized) |
| `dominator_depth` | INTEGER | Hops to virtual GC root (NULL = unreachable) |
| `is_gc_root` | INTEGER | 1 if GC root, 0 otherwise (= OQL `@root`) |
| `length` | INTEGER | Element count (arrays) or char count (strings); NULL otherwise |
| `outbound_ref_count` | INTEGER | Outgoing reference count (NULL if no graph cache) |
| `inbound_ref_count` | INTEGER | Incoming reference count (NULL if no graph cache) |
| `value` | TEXT | Decoded String text, or NULL |

#### `reference`

Object graph edges (requires graph-mode cache; skipped with `--no-edges`).

| Column | Type | Description |
|--------|------|-------------|
| `source_id` | INTEGER FK | → `object.id` |
| `target_id` | INTEGER FK | → `object.id` |
| `field_name_id` | INTEGER FK | → `field_name.id` (0 = unknown/array element) |

---

### OQL attribute → SQL column mapping

| OQL attribute | SQL equivalent |
|---------------|----------------|
| `@objectId` | `object.id` |
| `@usedHeapSize` | `object.shallow_size` |
| `@retainedHeapSize` | `object.retained_size` |
| `@displayName` | `object.class_id` → `class.name` |
| `@length` | `object.length` |
| `@root` | `object.is_gc_root = 1` |
| `@dominatorDepth` | `object.dominator_depth` |
| `@dominatorClass` | `object.dominator_class_id` → `class.name` |
| `@category` | `class.category_id` → `category.name` |
| `@superclass` | `class.superclass_id` → `class.name` |
| `@inbounds` count | `object.inbound_ref_count` |
| `@outbounds` count | `object.outbound_ref_count` |
| `toString(s)` | `object.value` |
| `dominators(x)` | Recursive CTE on `object.dominator_id` |
| `x.field.tail` | JOIN chain on `reference` table |
| `FROM INSTANCEOF C` | `WITH RECURSIVE subs(id) AS (…) WHERE class_id IN (SELECT id FROM subs)` |
| `classof(x)` | `class.name` (via JOIN) |
| `@objectAddress` | *(not exported)* |
| `@fillRatio` | *(not exported)* |
| `@collectionSize` | *(not exported)* |
| `@GCRootInfo` | *(not exported)* |

---

### Views (21 pre-built)

The 21 views are grouped by purpose:

#### Universal base views
| View | Description |
|------|-------------|
| `v_object` | Fully denormalized object view — all 15 columns including class name, category, dominator class, superclass |
| `v_class_summary` | Class-level aggregations with category and superclass name |
| `v_class_hierarchy` | Recursive CTE for the full class inheritance tree |

#### Object subsets
| View | Description |
|------|-------------|
| `v_gc_roots` | GC root objects with class info |
| `v_dominator_tree` | Parent→child edges in the dominator tree |
| `v_leak_suspects` | Objects with `retained > 10× shallow` (potential leak candidates) |
| `v_arrays` | All array objects with element count |
| `v_largest_objects` | Top 1 000 objects by retained size (pre-sorted) |
| `v_unreachable` | Objects not in the dominator tree |
| `v_empty_arrays` | Zero-length arrays grouped by class |

#### Aggregated summaries
| View | Description |
|------|-------------|
| `v_class_histogram` | jmap-style histogram: instance count, shallow, retained, avg per class |
| `v_retained_by_class` | Same as `v_class_histogram` but fewer columns (faster) |
| `v_category_breakdown` | Heap usage per category (jdk / framework / other) |
| `v_depth_distribution` | Object count and bytes per dominator depth |
| `v_class_loaders` | Heap usage grouped by classloader |

#### String analysis
| View | Description |
|------|-------------|
| `v_strings` | All `java.lang.String` objects with decoded value |
| `v_duplicate_strings` | Duplicate string values with copy count and wasted bytes |

#### Field metadata
| View | Description |
|------|-------------|
| `v_class_fields` | Class field metadata with class name |

#### Collections
| View | Description |
|------|-------------|
| `v_collections` | Known collection types (Map, List, Set, Queue, Cache, etc.) |

#### Graph (requires `--edges`)
| View | Description |
|------|-------------|
| `v_references` | Enriched reference edges with source/target class names and field name |
| `v_incoming_refs` | Inbound references — "who points to me?" |

---

## Sample queries

### OQL → SQL translation examples

**Top 20 classes by retained size**

OQL:
```sql
SELECT @displayName AS class_name,
       SUM(@retainedHeapSize) AS total_retained
FROM INSTANCEOF java.lang.Object
GROUP BY @displayName ORDER BY total_retained DESC LIMIT 20
```

SQL (using pre-aggregated class table — no scan needed):
```sql
SELECT name AS class_name, total_retained
FROM class ORDER BY total_retained DESC LIMIT 20
```

---

**GC roots ordered by retained size**

OQL:
```sql
SELECT @objectId AS id, @displayName AS class_name,
       @retainedHeapSize AS retained
FROM INSTANCEOF java.lang.Object
WHERE @root ORDER BY @retainedHeapSize DESC LIMIT 20
```

SQL (partial index on `is_gc_root`):
```sql
SELECT o.id, c.name AS class_name, o.retained_size AS retained
FROM object o JOIN class c ON o.class_id = c.id
WHERE o.is_gc_root = 1
ORDER BY o.retained_size DESC LIMIT 20
```

---

**All AbstractMap subclasses (INSTANCEOF)**

OQL:
```sql
SELECT @displayName AS class_name, COUNT(*) AS cnt,
       SUM(@retainedHeapSize) AS retained
FROM INSTANCEOF java.util.AbstractMap
GROUP BY @displayName ORDER BY retained DESC LIMIT 20
```

SQL (recursive CTE for subclass discovery):
```sql
WITH RECURSIVE subs(id) AS (
  SELECT id FROM class WHERE name = 'java.util.AbstractMap'
  UNION ALL
  SELECT c.id FROM class c JOIN subs s ON c.superclass_id = s.id
)
SELECT c.name AS class_name, COUNT(*) AS cnt, SUM(o.retained_size) AS retained
FROM object o JOIN class c ON o.class_id = c.id
WHERE o.class_id IN (SELECT id FROM subs)
GROUP BY c.name ORDER BY retained DESC LIMIT 20
```

---

### SQL-only queries (no OQL equivalent)

**Full dominator path to root as a readable string**

```sql
WITH top20 AS (
  SELECT id FROM object ORDER BY retained_size DESC LIMIT 20
),
chain(root_id, cur_id, depth, path) AS (
  SELECT t.id, t.id, 0, c.name
  FROM top20 t JOIN object o ON t.id = o.id JOIN class c ON o.class_id = c.id
  UNION ALL
  SELECT ch.root_id, o.dominator_id, ch.depth + 1, ch.path || ' <- ' || dc.name
  FROM chain ch
  JOIN object o  ON ch.cur_id = o.id
  JOIN class  dc ON o.dominator_class_id = dc.id
  WHERE o.dominator_id IS NOT NULL AND ch.depth < 15
),
best AS (
  SELECT root_id, path, depth,
    ROW_NUMBER() OVER (PARTITION BY root_id ORDER BY depth DESC) AS rn
  FROM chain
)
SELECT b.root_id AS id, o.retained_size AS retained, b.depth AS chain_len, b.path
FROM best b JOIN object o ON b.root_id = o.id
WHERE b.rn = 1
ORDER BY o.retained_size DESC;
```

---

**Retained-size concentration (Lorenz curve)**
"What % of total retained is held by the top 10 / 100 / 1 000 / 10 000 objects?"

```sql
WITH total AS (SELECT total_retained AS heap FROM dump),
ranked AS (
  SELECT retained_size,
    SUM(retained_size) OVER
      (ORDER BY retained_size DESC
       ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS cum,
    ROW_NUMBER() OVER (ORDER BY retained_size DESC) AS rn
  FROM object
)
SELECT
  MAX(CASE WHEN rn <=    10 THEN cum END)*100.0/t.heap AS top10_pct,
  MAX(CASE WHEN rn <=   100 THEN cum END)*100.0/t.heap AS top100_pct,
  MAX(CASE WHEN rn <=  1000 THEN cum END)*100.0/t.heap AS top1k_pct,
  MAX(CASE WHEN rn <= 10000 THEN cum END)*100.0/t.heap AS top10k_pct,
  t.heap AS total_retained
FROM ranked, total t;
```

---

**GC-root subtree composition**
For each of the top 10 GC roots, show the top 5 classes by shallow bytes in
their dominator subtrees.

```sql
WITH top_roots AS (
  SELECT id FROM object WHERE is_gc_root = 1 ORDER BY retained_size DESC LIMIT 10
),
subtree(root_id, obj_id) AS (
  SELECT id, id FROM top_roots
  UNION ALL
  SELECT s.root_id, o.id
  FROM subtree s JOIN object o ON o.dominator_id = s.obj_id
),
per_root AS (
  SELECT s.root_id, o.class_id,
         COUNT(*) AS cnt, SUM(o.shallow_size) AS shallow
  FROM subtree s JOIN object o ON s.obj_id = o.id
  GROUP BY s.root_id, o.class_id
),
ranked AS (
  SELECT p.root_id, rc.name AS root_class,
         c.name AS member_class, p.cnt, p.shallow,
         ROW_NUMBER() OVER
           (PARTITION BY p.root_id ORDER BY p.shallow DESC) AS rn
  FROM per_root p
  JOIN class c  ON p.class_id = c.id
  JOIN object r ON p.root_id  = r.id
  JOIN class rc ON r.class_id = rc.id
)
SELECT root_id, root_class, member_class, cnt, shallow
FROM ranked WHERE rn <= 5
ORDER BY root_id, shallow DESC;
```

---

**Package-level memory attribution**
Roll up retained heap to Java package prefix (first two segments).

```sql
WITH pkg AS (
  SELECT
    CASE
      WHEN INSTR(c.name, '.') = 0 THEN c.name
      WHEN INSTR(SUBSTR(c.name, INSTR(c.name,'.')+1), '.') > 0
      THEN SUBSTR(c.name, 1,
             INSTR(c.name,'.')
           + INSTR(SUBSTR(c.name, INSTR(c.name,'.')+1), '.') - 1)
      ELSE SUBSTR(c.name, 1, INSTR(c.name,'.') - 1)
    END AS package,
    o.shallow_size, o.retained_size
  FROM object o JOIN class c ON o.class_id = c.id
)
SELECT package, COUNT(*) AS cnt,
       SUM(shallow_size) AS shallow, SUM(retained_size) AS retained
FROM pkg GROUP BY package ORDER BY retained DESC LIMIT 30;
```

---

## Drawbacks and limitations

The SQLite export is a **snapshot** — it captures the state of the analysis
cache at export time and does not update if the dump changes (it won't, it is
read-only).

### What is NOT in the export

| OQL attribute | Missing | Reason |
|---------------|---------|--------|
| Instance field *values* | `x.size`, `x.name`, etc. | Not stored in cache; requires re-scanning HPROF instance records |
| `@objectAddress` | heap address | Dropped to save 8 bytes/object; recover from HPROF if needed |
| `@fillRatio` | collection fill | Not in report cache; requires `--collections` analysis pass |
| `@collectionSize` | collection element count | Not in cache |
| `@GCRootInfo` | root type detail | Not in cache |
| `FROM __threads__` | thread metadata | Not modelled as a table |
| `FROM ENTRIES <coll>` | collection unwrapping | No equivalent |
| Array element values | `arr[0]`, `arr[0:10]` | Not stored |

### Schema stability

The schema is versioned alongside the cache format (`VERSION` in
`src/cache.rs`).  A schema version bump invalidates the cache and may require
re-exporting.  Treat the schema as *stabilising* but not yet guaranteed stable
across minor versions.

### `--no-edges` default

The reference table is excluded by default in the benchmark script (`--no-edges`)
because it adds significant export time and DB size on large dumps while most
aggregate queries do not need it.  Include it explicitly when you need
`v_references`, `v_incoming_refs`, or graph-traversal queries.

### SQLite `PERCENTILE` / `MEDIAN`

SQLite does not ship `PERCENTILE` or `MEDIAN` as built-ins.  The OQL engine
does implement them.  Use a manual approximation:

```sql
-- Median retained size
SELECT retained_size FROM object
ORDER BY retained_size
LIMIT 1 OFFSET (SELECT COUNT(*) FROM object) / 2;
```

---

## Integrating with external tools

### Python (pandas / sqlite3)

```python
import sqlite3, pandas as pd
conn = sqlite3.connect("dump.sqlite")
df = pd.read_sql("SELECT * FROM v_class_histogram ORDER BY total_retained DESC LIMIT 50", conn)
df.plot.bar(x="class_name", y="total_retained")
```

### sqlite3 CLI

```console
$ sqlite3 -column -header dump.sqlite \
    "SELECT class_name, instance_count, total_retained FROM v_class_histogram
     ORDER BY total_retained DESC LIMIT 20"
```

### DBeaver / DataGrip

Open the `.sqlite` file as a SQLite datasource.  The 21 views appear in the
schema browser under the database name.

---

## Performance tips

- For repeated queries against the same dump: build once with `heap export-db`,
  then query as many times as you like — the DB stays on disk.
- For large dumps (>500 MB), `--no-edges` cuts export time and DB size
  significantly.  Add edges only if you need graph traversal.
- Use `v_class_histogram` instead of writing `GROUP BY @displayName` in OQL —
  it reads from the pre-aggregated `class` table (no object scan needed).
- `SELECT * FROM v_largest_objects LIMIT 20` returns in <1 ms because the view
  is backed by the `object_by_retained_desc` covering index.
