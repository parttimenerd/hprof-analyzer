//! SQLite export: write the heap analysis as a queryable `.sqlite` database.
//!
//! Schema (v4):
//!
//! ```text
//! category    — small lookup table for class categories ("jdk", "framework", …)
//! dump        — singleton row with file/heap metadata (incl. ref_size for sizing math)
//! class       — one row per class histogram entry (+ category_id FK, superclass, instance_size)
//! class_field — per-class declared instance fields (name, type, ordinal; PK = class_id + ordinal)
//! object      — one row per heap object (13 cols: length, dominator_depth, ref counts, value)
//! field_name  — lookup table for reference field names (dictionary-encoded)
//! reference   — object graph edges (WITHOUT ROWID, clustered by source, FK to field_name)
//! ```
//!
//! Mapping from OQL `@` attributes to DB columns / JOINs:
//!
//! | OQL attribute       | DB access                                             |
//! |---------------------|-------------------------------------------------------|
//! | `@objectId`         | `object.id`                                           |
//! | `@objectAddress`    | *(not exported — use dense index if needed)*           |
//! | `@usedHeapSize`     | `object.shallow_size`                                 |
//! | `@retainedHeapSize` | `object.retained_size`                                |
//! | `@displayName`      | `object.class_id` → `class.name`                      |
//! | `@length`           | `object.length`  *(derived from shallow_size)*         |
//! | `@collectionSize`   | `object.length`  *(NULL — not in cache)*               |
//! | `@category`         | `class.category_id` → `category.name`                 |
//! | `@superclass`       | `class.superclass_id` → `class.name`                  |
//! | `@dominatorClass`   | `object.dominator_class_id` → `class.name`            |
//! | `@dominatorDepth`   | `object.dominator_depth`                              |
//! | `@inbounds` count   | `object.inbound_ref_count`  *(graph-mode only)*        |
//! | `@outbounds` count  | `object.outbound_ref_count` *(graph-mode only)*        |
//! | `@root`             | `object.is_gc_root`                                   |
//! | `toString(s)`       | `object.value`  *(string text; future: JSON preview)*  |
//! | `dominators(x)`     | recursive CTE on `object.dominator_id`                |
//! | `x.field.tail`      | JOIN chain on `reference` table                       |
//!
//! **Views** (21 pre-built) provide denormalised access to common query patterns
//! without requiring manual JOINs. See [`VIEW_DDL`] for the full list.
//!
//! **Array length derivation:** `length` for arrays is reverse-engineered from the
//! cached `shallow_size` using the MAT formula `shallow = align8(header + n * elem_size)`.
//! Header = `ptr_size + ref_size + 4`.  For element sizes >= 4 the result is exact;
//! for `byte[]`/`boolean[]` alignment padding may cause an overcount of <= 7 elements.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use rusqlite::{Connection, params};

use crate::cache::CachedSession;

/// Options controlling what gets exported.
pub struct ExportDbOptions {
    /// Include the `reference` (edge) table. Requires graph-mode cache.
    pub include_edges: bool,
    /// Decode `java.lang.String` values via OQL re-scan of the dump.
    pub include_strings: bool,
}

// ── Helpers: map rusqlite::Error → io::Error ─────────────────────────────────

fn sql_err(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}

// ── Schema DDL ───────────────────────────────────────────────────────────────
//
// Design:
//
// • `category` is a tiny lookup table (3–10 rows) that normalises the
//   repeated category string out of `class`.  Integer FK → ~6 bytes/class
//   saved vs. inlining "framework" on every row.
//
// • SQLite `INTEGER PRIMARY KEY` = rowid alias = implicit clustering key.
//   `object` is physically ordered by dense heap index → sequential I/O for
//   full scans and dominator-tree walks.
//
// • `reference` uses `WITHOUT ROWID` with composite PK `(source_id, target_id,
//   field_name_id)` → edges from the same source are contiguous B-tree pages.
//
// • Every FK column gets an index so the query planner can use it for JOINs
//   *and* SQLite uses it for FK enforcement.
//
// • Covering indexes include trailing columns for common projections so the
//   query is answered from the index alone (index-only scan).
//
// • Indexes are created AFTER bulk insert (TABLE_DDL vs INDEX_DDL) so the
//   B-trees are built in a single sequential pass — 10–50× faster than
//   maintaining them row-by-row.
//
// • `object.addr` is intentionally NOT stored: saves 8 bytes/row (significant
//   for multi-million-object heaps).  If needed, addresses can be recovered
//   from the dump via the dense-index ↔ address mapping in pass1.

/// Tables only — created before bulk insert.
const TABLE_DDL: &str = r#"
-- ═══════════════════════════════════════════════════════════════════════════
-- CATEGORY (small lookup table — normalises class.category to an integer FK)
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE category (
    id   INTEGER PRIMARY KEY,   -- 0 = "other" (default)
    name TEXT NOT NULL UNIQUE   -- "jdk" | "framework" | "other" | user-defined
);

-- ═══════════════════════════════════════════════════════════════════════════
-- DUMP METADATA (singleton)
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE dump (
    id              INTEGER PRIMARY KEY,  -- always 1
    source_name     TEXT    NOT NULL,      -- dump file basename
    file_size       INTEGER NOT NULL,      -- raw dump size in bytes
    format          TEXT,                  -- HPROF header string
    id_size         INTEGER NOT NULL,      -- object-id byte width (4 or 8)
    ref_size        INTEGER NOT NULL,      -- reference pointer size (4 if compressed oops, else id_size)
    object_count    INTEGER NOT NULL,
    total_shallow   INTEGER NOT NULL,      -- sum of all shallow sizes (bytes)
    total_retained  INTEGER NOT NULL,      -- sum of all retained sizes (bytes)
    timestamp_ms    INTEGER                -- HPROF header timestamp (ms since epoch)
);

-- ═══════════════════════════════════════════════════════════════════════════
-- CLASS  (one row per classloader-distinct class)
-- Clustering key: id = HPROF class object address (loader-distinct).
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE class (
    id              INTEGER PRIMARY KEY,                          -- HPROF class object address (loader-distinct)
    name            TEXT    NOT NULL,                              -- fully-qualified class name (dot-separated)
    instance_count  INTEGER NOT NULL DEFAULT 0,
    total_shallow   INTEGER NOT NULL DEFAULT 0,                   -- sum shallow across all instances
    total_retained  INTEGER NOT NULL DEFAULT 0,                   -- sum retained across all instances
    loader_id       INTEGER DEFAULT 0,                            -- classloader object address (0 = bootstrap)
    category_id     INTEGER NOT NULL DEFAULT 0 REFERENCES category(id),
    superclass_id   INTEGER REFERENCES class(id) DEFERRABLE INITIALLY DEFERRED,  -- immediate superclass histogram row (NULL = root)
    instance_size   INTEGER                                       -- CLASS_DUMP instance byte size (NULL if unknown)
);

-- ═══════════════════════════════════════════════════════════════════════════
-- CLASS_FIELD  (per-class declared instance fields)
-- Reconstructed from pass1 ClassInfo.fields + interned strings.
-- Natural key: (class_id, ordinal) is stable by HPROF field declaration order.
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE class_field (
    class_id        INTEGER NOT NULL REFERENCES class(id),
    field_name      TEXT    NOT NULL,
    field_type      TEXT    NOT NULL,                              -- "int","long","Object","boolean",...
    ordinal         INTEGER NOT NULL,                              -- 0-based position in HPROF field order
    PRIMARY KEY (class_id, ordinal)
) WITHOUT ROWID;

-- ═══════════════════════════════════════════════════════════════════════════
-- FIELD_NAME  (dictionary for reference.field_name)
-- id 0 is reserved for "no field name" (empty string).
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE field_name (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE
);

-- ═══════════════════════════════════════════════════════════════════════════
-- OBJECT  (one row per heap object, dense index 0..n-1)
-- 13 columns — intentionally lean:
--   • No addr (saves 8 B/row; recover from dump if needed).
--   • Unified `length` for arrays + strings.
--   • Unified `value` for string text or future JSON preview.
--
-- kind: 0 = instance, 1 = object array, 2 = primitive array, 3 = class object
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE object (
    id                   INTEGER PRIMARY KEY,                    -- dense object index (= @objectId)
    class_id             INTEGER REFERENCES class(id),           -- → class.id  (NULL only if the dump has no class object for it)
    kind                 INTEGER NOT NULL,                       -- 0=instance 1=obj_array 2=prim_array 3=class_obj
    shallow_size         INTEGER NOT NULL,                       -- bytes  (= @usedHeapSize)
    retained_size        INTEGER NOT NULL,                       -- bytes  (= @retainedHeapSize)
    dominator_id         INTEGER REFERENCES object(id) DEFERRABLE INITIALLY DEFERRED,          -- immediate dominator (NULL = root/unreachable)
    dominator_class_id   INTEGER REFERENCES class(id),           -- class of immediate dominator
    dominator_depth      INTEGER,                                -- hops to virtual GC root (NULL = unreachable)
    is_gc_root           INTEGER NOT NULL DEFAULT 0,             -- 1 if GC root
    length               INTEGER,                                -- element count (arrays) / char count (strings) / NULL
    outbound_ref_count   INTEGER,                                -- outgoing reference count (NULL if no graph cache)
    inbound_ref_count    INTEGER,                                -- incoming reference count (NULL if no graph cache)
    value                TEXT                                     -- decoded String text, or JSON preview (future); NULL otherwise
);

-- ═══════════════════════════════════════════════════════════════════════════
-- REFERENCE  (object graph edges)
-- WITHOUT ROWID: composite PK is the clustering key.
-- ═══════════════════════════════════════════════════════════════════════════
CREATE TABLE reference (
    source_id       INTEGER NOT NULL REFERENCES object(id),
    target_id       INTEGER NOT NULL REFERENCES object(id),
    field_name_id   INTEGER NOT NULL DEFAULT 0 REFERENCES field_name(id),
    PRIMARY KEY (source_id, target_id, field_name_id)
) WITHOUT ROWID;
"#;

/// Indexes — created AFTER all data is loaded for 10-50× faster bulk insert.
const INDEX_DDL: &str = r#"
-- ─── class indexes ──────────────────────────────────────────────────────

-- Lookup class by name  (WHERE name = 'java.util.HashMap', LIKE prefix scans).
CREATE INDEX class_by_name
    ON class(name);

-- Top classes by retained heap  (ORDER BY total_retained DESC LIMIT 20).
-- Covering: name + instance_count → index-only top-N.
CREATE INDEX class_by_retained_desc
    ON class(total_retained DESC, name, instance_count);

-- FK index: superclass_id → class(id).
-- Accelerates: recursive CTE class-hierarchy walks, JOIN for @superclass.
CREATE INDEX class_fk_superclass
    ON class(superclass_id);

-- FK index: category_id → category(id).
-- Covering: includes total_retained + name for category-breakdown queries.
CREATE INDEX class_by_category
    ON class(category_id, total_retained DESC, name);

-- ─── object FK indexes ──────────────────────────────────────────────────

-- FK: class_id.  Covers: JOIN class, WHERE class_id = ?, GROUP BY class_id.
CREATE INDEX object_fk_class
    ON object(class_id, retained_size DESC);

-- FK: dominator_id.  Covers: recursive CTE dominator-tree descent.
CREATE INDEX object_fk_dominator
    ON object(dominator_id, retained_size DESC, class_id);

-- FK: dominator_class_id.  Covers: WHERE dominator_class_id = ?.
CREATE INDEX object_fk_dominator_class
    ON object(dominator_class_id, retained_size DESC);

-- ─── object query indexes ───────────────────────────────────────────────

-- Top-N by retained heap.  Covering: class_id for the common name JOIN.
CREATE INDEX object_by_retained_desc
    ON object(retained_size DESC, class_id);

-- Top-N by shallow heap.
CREATE INDEX object_by_shallow_desc
    ON object(shallow_size DESC, class_id);

-- GC roots only  (partial index — typically <1% of objects).
CREATE INDEX object_gc_roots
    ON object(retained_size DESC, class_id)
    WHERE is_gc_root = 1;

-- Filter by kind  (0=instance 1=obj_array 2=prim_array 3=class_obj).
CREATE INDEX object_by_kind
    ON object(kind, retained_size DESC, class_id);

-- Dominator depth distribution.
CREATE INDEX object_by_depth
    ON object(dominator_depth, retained_size DESC);

-- Value search  (partial — only objects with decoded text/json).
CREATE INDEX object_by_value
    ON object(value)
    WHERE value IS NOT NULL;

-- Arrays by length (partial — only objects with length).
CREATE INDEX object_by_length
    ON object(length DESC)
    WHERE length IS NOT NULL;

-- ─── reference indexes ──────────────────────────────────────────────────

-- Inbound-edge index: target_id → find all referrers of a target object.
CREATE INDEX reference_fk_target
    ON reference(target_id, source_id, field_name_id);
"#;

/// Pre-built views — created after indexes.
///
/// 13 views covering all common query patterns.  Users can query these
/// directly with ORDER BY / WHERE / LIMIT without writing manual JOINs.
const VIEW_DDL: &str = r#"
-- ═══════════════════════════════════════════════════════════════════════════
-- v_object: fully denormalized object view (the universal query base)
-- Resolves all FK joins in one shot: class name, category, superclass,
-- dominator class name.  15 columns.
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_object AS
SELECT
    o.id,
    o.kind,
    c.name             AS class_name,
    cat.name           AS category,
    o.shallow_size,
    o.retained_size,
    o.length,
    o.dominator_id,
    o.dominator_depth,
    dc.name            AS dominator_class,
    o.is_gc_root,
    o.outbound_ref_count,
    o.inbound_ref_count,
    o.value,
    sc.name            AS superclass_name
FROM object o
LEFT JOIN class c ON o.class_id = c.id
LEFT JOIN category cat ON c.category_id = cat.id
LEFT JOIN class dc ON o.dominator_class_id = dc.id
LEFT JOIN class sc ON c.superclass_id = sc.id;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_class_summary: class-level aggregations with hierarchy info
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_class_summary AS
SELECT
    c.id,
    c.name,
    cat.name           AS category,
    c.instance_count,
    c.total_shallow,
    c.total_retained,
    c.total_retained - c.total_shallow AS dominated_bytes,
    c.instance_size,
    c.loader_id,
    sc.name            AS superclass_name
FROM class c
JOIN category cat ON c.category_id = cat.id
LEFT JOIN class sc ON c.superclass_id = sc.id;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_class_hierarchy: recursive CTE for the full class inheritance tree
-- Base: classes with no superclass (roots).
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_class_hierarchy AS
WITH RECURSIVE hier(id, name, superclass_id, depth, path) AS (
    SELECT id, name, superclass_id, 0, name
    FROM class WHERE superclass_id IS NULL
  UNION ALL
    SELECT c.id, c.name, c.superclass_id, h.depth + 1, h.path || ' > ' || c.name
    FROM class c JOIN hier h ON c.superclass_id = h.id
)
SELECT * FROM hier;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_gc_roots: GC root objects with class info
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_gc_roots AS
SELECT
    o.id,
    c.name             AS class_name,
    o.shallow_size,
    o.retained_size,
    o.length,
    o.dominator_depth
FROM object o
JOIN class c ON o.class_id = c.id
WHERE o.is_gc_root = 1;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_dominator_tree: parent→child edges in the dominator tree
-- Uses denormalized dominator_class_id (no double-join through parent object).
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_dominator_tree AS
SELECT
    o.id               AS child_id,
    cc.name            AS child_class,
    o.shallow_size     AS child_shallow,
    o.retained_size    AS child_retained,
    o.dominator_id     AS parent_id,
    dc.name            AS parent_class,
    o.dominator_depth
FROM object o
JOIN class cc ON o.class_id = cc.id
LEFT JOIN class dc ON o.dominator_class_id = dc.id
WHERE o.dominator_id IS NOT NULL;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_leak_suspects: objects retaining disproportionately large subgraphs
-- (retained > 10× shallow → the object itself is small but pins a big tree)
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_leak_suspects AS
SELECT
    o.id,
    c.name             AS class_name,
    o.shallow_size,
    o.retained_size,
    o.retained_size - o.shallow_size AS dominated_bytes,
    CASE WHEN o.shallow_size > 0
         THEN CAST(o.retained_size AS REAL) / o.shallow_size
         ELSE 0 END   AS retention_ratio,
    o.dominator_depth
FROM object o
JOIN class c ON o.class_id = c.id
WHERE o.retained_size > o.shallow_size * 10;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_duplicate_strings: duplicate java.lang.String values (waste analysis)
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_duplicate_strings AS
SELECT
    value              AS string_value,
    COUNT(*)           AS copies,
    SUM(shallow_size)  AS total_shallow,
    SUM(retained_size) AS total_retained,
    (COUNT(*) - 1) * MIN(shallow_size) AS wasted_shallow
FROM object
WHERE value IS NOT NULL AND value != ''
GROUP BY value
HAVING COUNT(*) > 1;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_class_fields: class field metadata with class name
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_class_fields AS
SELECT
    ((cf.class_id << 32) | cf.ordinal) AS id,
    c.name             AS class_name,
    cf.field_name,
    cf.field_type,
    cf.ordinal
FROM class_field cf
JOIN class c ON cf.class_id = c.id;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_references: enriched reference edges with class names (graph-mode)
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_references AS
SELECT
    r.source_id,
    sc.name            AS source_class,
    r.target_id,
    tc.name            AS target_class,
    fn.name            AS field_name
FROM reference r
JOIN object so ON r.source_id = so.id
JOIN class  sc ON so.class_id = sc.id
JOIN object t  ON r.target_id = t.id
JOIN class  tc ON t.class_id  = tc.id
JOIN field_name fn ON r.field_name_id = fn.id;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_incoming_refs: inbound references — "who points to me?" (graph-mode)
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_incoming_refs AS
SELECT
    r.target_id        AS object_id,
    r.source_id        AS referrer_id,
    sc.name            AS referrer_class,
    fn.name            AS field_name
FROM reference r
JOIN object so ON r.source_id = so.id
JOIN class  sc ON so.class_id = sc.id
JOIN field_name fn ON r.field_name_id = fn.id;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_category_breakdown: heap usage by class category
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_category_breakdown AS
SELECT
    cat.name            AS category,
    COUNT(o.id)         AS object_count,
    SUM(o.shallow_size) AS total_shallow,
    SUM(o.retained_size) AS total_retained,
    COUNT(DISTINCT c.id) AS class_count
FROM object o
JOIN class    c   ON o.class_id    = c.id
JOIN category cat ON c.category_id = cat.id
GROUP BY cat.name;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_depth_distribution: objects per dominator depth level
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_depth_distribution AS
SELECT
    dominator_depth,
    COUNT(*)            AS object_count,
    SUM(shallow_size)   AS total_shallow,
    SUM(retained_size)  AS total_retained
FROM object
WHERE dominator_depth IS NOT NULL
GROUP BY dominator_depth;

-- ═══════════════════════════════════════════════════════════════════════════
-- v_arrays: all array objects with element info
-- ═══════════════════════════════════════════════════════════════════════════
CREATE VIEW v_arrays AS
SELECT
    o.id,
    c.name             AS class_name,
    o.kind,
    o.length,
    o.shallow_size,
    o.retained_size
FROM object o
LEFT JOIN class c ON o.class_id = c.id
WHERE o.kind IN (1, 2);

-- ═══════════════════════════════════════════════════════════════════════════
-- COMMONLY USED SIMPLE VIEWS
-- ═══════════════════════════════════════════════════════════════════════════

-- v_class_histogram: THE classic heap dump view — mirrors `jmap -histo`
-- One row per class, pre-sorted by retained.
CREATE VIEW v_class_histogram AS
SELECT
    c.name                                      AS class_name,
    c.instance_count,
    c.total_shallow,
    c.total_retained,
    c.total_retained - c.total_shallow          AS dominated_bytes,
    CASE WHEN c.instance_count > 0
         THEN c.total_shallow / c.instance_count
         ELSE 0 END                             AS avg_shallow,
    CASE WHEN c.instance_count > 0
         THEN c.total_retained / c.instance_count
         ELSE 0 END                             AS avg_retained,
    cat.name                                    AS category
FROM class c
JOIN category cat ON c.category_id = cat.id
WHERE c.instance_count > 0;

-- v_strings: all java.lang.String objects with decoded text
-- (value is NULL when export ran with --no-strings)
CREATE VIEW v_strings AS
SELECT
    o.id,
    o.value,
    LENGTH(o.value)     AS char_count,
    o.shallow_size,
    o.retained_size
FROM object o
JOIN class c ON o.class_id = c.id
WHERE c.name = 'java.lang.String';

-- v_collections: known collection types (maps, lists, sets, queues)
-- Matches by naming convention — covers JDK + most frameworks.
CREATE VIEW v_collections AS
SELECT
    o.id,
    c.name              AS class_name,
    o.length,
    o.shallow_size,
    o.retained_size,
    o.dominator_depth
FROM object o
JOIN class c ON o.class_id = c.id
WHERE c.name LIKE '%Map'
   OR c.name LIKE '%Set'
   OR c.name LIKE '%List'
   OR c.name LIKE '%Queue'
   OR c.name LIKE '%Deque'
   OR c.name LIKE '%Stack'
   OR c.name LIKE '%Cache'
   OR c.name LIKE '%Table'
   OR c.name LIKE '%Dictionary'
   OR c.name LIKE '%Bag'
   OR c.name LIKE '%Buffer'
   OR c.name LIKE '%Pool';

-- v_largest_objects: top 1000 objects by retained size
-- Pre-ordered so `SELECT * FROM v_largest_objects LIMIT 20` just works.
CREATE VIEW v_largest_objects AS
SELECT
    o.id,
    c.name              AS class_name,
    o.kind,
    o.shallow_size,
    o.retained_size,
    o.retained_size - o.shallow_size AS dominated_bytes,
    o.dominator_depth,
    o.is_gc_root
FROM object o
JOIN class c ON o.class_id = c.id
ORDER BY o.retained_size DESC
LIMIT 1000;

-- v_empty_arrays: zero-length arrays grouped by class (common waste pattern)
CREATE VIEW v_empty_arrays AS
SELECT
    c.name              AS class_name,
    COUNT(*)            AS empty_count,
    SUM(o.shallow_size) AS total_wasted
FROM object o
JOIN class c ON o.class_id = c.id
WHERE o.length = 0
GROUP BY c.name;

-- v_class_loaders: heap usage grouped by classloader address
CREATE VIEW v_class_loaders AS
SELECT
    c.loader_id,
    COUNT(DISTINCT c.id) AS class_count,
    SUM(c.instance_count) AS object_count,
    SUM(c.total_shallow) AS total_shallow,
    SUM(c.total_retained) AS total_retained
FROM class c
GROUP BY c.loader_id;

-- v_unreachable: objects with no dominator (not part of the dominator tree)
-- These are either virtual-root children or truly unreachable garbage.
CREATE VIEW v_unreachable AS
SELECT
    o.id,
    c.name              AS class_name,
    o.shallow_size,
    o.retained_size
FROM object o
JOIN class c ON o.class_id = c.id
WHERE o.dominator_id IS NULL AND o.is_gc_root = 0;

-- v_retained_by_class: per-class retained breakdown (top view for triage)
-- Identical data to v_class_histogram but fewer columns, faster to scan.
CREATE VIEW v_retained_by_class AS
SELECT
    c.name              AS class_name,
    c.instance_count,
    c.total_retained
FROM class c
WHERE c.instance_count > 0;

-- ═══════════════════════════════════════════════════════════════════════════
-- EXAMPLE QUERIES  (not views — paste into your SQL client)
-- ═══════════════════════════════════════════════════════════════════════════
--
-- ── Dominator path from an object to the GC root ────────────────────────
--   WITH RECURSIVE path(id, class_name, retained_size, depth) AS (
--       SELECT o.id, c.name, o.retained_size, 0
--       FROM object o JOIN class c ON o.class_id = c.id
--       WHERE o.id = :start_id
--     UNION ALL
--       SELECT o.id, c.name, o.retained_size, p.depth + 1
--       FROM path p
--       JOIN object o ON o.id = (SELECT dominator_id FROM object WHERE id = p.id)
--       JOIN class  c ON o.class_id = c.id
--       WHERE o.dominator_id IS NOT NULL
--   )
--   SELECT * FROM path;
--
-- ── Top 20 classes by retained heap ─────────────────────────────────────
--   SELECT * FROM v_class_summary ORDER BY total_retained DESC LIMIT 20;
--
-- ── All instances of a class, by retained ───────────────────────────────
--   SELECT * FROM v_object
--   WHERE class_name = 'java.util.HashMap'
--   ORDER BY retained_size DESC LIMIT 100;
--
-- ── Retained sub-tree walk (all objects dominated by :root_id) ──────────
--   WITH RECURSIVE subtree(id) AS (
--       SELECT :root_id
--     UNION ALL
--       SELECT o.id FROM object o JOIN subtree s ON o.dominator_id = s.id
--   )
--   SELECT o.id, c.name, o.shallow_size, o.retained_size
--   FROM subtree s
--   JOIN object o ON s.id = o.id
--   JOIN class  c ON o.class_id = c.id
--   ORDER BY o.retained_size DESC;
--
-- ── Shortest reference path between two objects (BFS, graph-mode) ───────
--   WITH RECURSIVE bfs(id, depth, path) AS (
--       SELECT :source_id, 0, CAST(:source_id AS TEXT)
--     UNION ALL
--       SELECT r.target_id, b.depth + 1,
--              b.path || ' -> ' || r.target_id
--       FROM bfs b
--       JOIN reference r ON b.id = r.source_id
--       WHERE b.depth < 10
--         AND r.target_id NOT IN (SELECT id FROM bfs)
--   )
--   SELECT * FROM bfs WHERE id = :target_id LIMIT 1;
--
-- ── Waste analysis: biggest duplicate string clusters ───────────────────
--   SELECT * FROM v_duplicate_strings
--   ORDER BY wasted_shallow DESC LIMIT 30;
--
-- ── Full class hierarchy for a specific class ───────────────────────────
--   WITH RECURSIVE ancestors(id, name, depth) AS (
--       SELECT id, name, 0 FROM class WHERE name = :class_name
--     UNION ALL
--       SELECT c.id, c.name, a.depth + 1
--       FROM ancestors a JOIN class c ON a.id = c.superclass_id
--   )
--   SELECT * FROM ancestors;
"#;

// ── Kind derivation ──────────────────────────────────────────────────────────

/// Derive HPROF object kind from class name (0=instance 1=obj_array 2=prim_array 3=class_obj).
fn derive_kind(class_name: &str, is_class_obj: bool) -> u8 {
    if is_class_obj {
        return 3;
    }
    // JVM-internal names: [B, [I, [Ljava/lang/String;, [[I ...
    if class_name.starts_with('[') {
        if class_name.len() == 2 {
            let c = class_name.as_bytes()[1];
            if matches!(c, b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z') {
                return 2; // primitive array
            }
        }
        return 1; // object array (including multi-dimensional)
    }
    // Pretty-printed names: byte[], int[], String[] ...
    if class_name.ends_with("[]") {
        return if matches!(
            class_name,
            "byte[]"
                | "char[]"
                | "double[]"
                | "float[]"
                | "int[]"
                | "long[]"
                | "short[]"
                | "boolean[]"
        ) {
            2
        } else {
            1
        };
    }
    0 // instance
}

/// Normalize a JVM-internal class name to a human-readable form.
/// Converts `/` to `.`, strips `L...;` descriptors, and converts array
/// descriptors like `[B` → `byte[]`, `[Ljava/lang/String;` → `java.lang.String[]`.
fn normalize_class_name(raw: &str) -> String {
    crate::report::format::pretty_class_name(raw)
}

// ── Array length derivation ──────────────────────────────────────────────────

/// Round up to next multiple of 8 (matches MAT `align_up` in sizing.rs).
#[inline]
fn align8(n: u32) -> u32 {
    (n + 7) & !7
}

/// Element byte-size for primitive array types.
fn prim_elem_size(class_name: &str) -> Option<u32> {
    match class_name {
        "byte[]" | "[B" | "boolean[]" | "[Z" => Some(1),
        "char[]" | "[C" | "short[]" | "[S" => Some(2),
        "int[]" | "[I" | "float[]" | "[F" => Some(4),
        "long[]" | "[J" | "double[]" | "[D" => Some(8),
        _ => None,
    }
}

/// Reverse-engineer array element count from cached `shallow_size`.
///
/// Uses the MAT formula: `shallow = align8(header + n * elem_size)`.
/// Header = `ptr_size + ref_size + 4` (mark-word + klass-pointer + array-length field).
///
/// For element sizes >= 4 the result is exact.  For `byte[]`/`boolean[]`
/// alignment padding may cause an overcount of <= 7 elements.
fn derive_array_length(
    shallow: u32,
    kind: u8,
    class_name: &str,
    ptr_size: u32,
    ref_size: u32,
) -> Option<i64> {
    let header = ptr_size + ref_size + 4;
    if shallow <= header {
        return if kind == 1 || kind == 2 {
            Some(0)
        } else {
            None
        };
    }

    let elem_size: u32 = match kind {
        1 => ref_size,                    // object array: each element is a reference
        2 => prim_elem_size(class_name)?, // primitive array: element size from type
        _ => return None,                 // not an array
    };

    if elem_size == 0 {
        return Some(0);
    }

    // Floor division of body / elem_size gives the element count.
    // May overcount by up to ceil(7 / elem_size) for small elem_size due to
    // the align-to-8 padding that is included in `shallow` but not in `body`.
    let body = shallow - header;
    let n = body / elem_size;

    // Verify: if recomputed shallow matches, the count is exact.
    // Otherwise search downward (at most 7/elem_size steps).
    let check = align8(header + n * elem_size);
    if check == shallow {
        return Some(n as i64);
    }
    // Try smaller values (alignment absorbed some padding bytes)
    for delta in 1..=7u32.div_ceil(elem_size) {
        if n < delta {
            return Some(0);
        }
        let candidate = n - delta;
        if align8(header + candidate * elem_size) == shallow {
            return Some(candidate as i64);
        }
    }
    Some(n as i64) // fallback: best estimate
}

// ── Export ────────────────────────────────────────────────────────────────────

/// Export the heap analysis to a SQLite database.
pub fn export_db(
    sess: &CachedSession,
    output_path: &str,
    opts: &ExportDbOptions,
    progress: &dyn Fn(&str),
) -> io::Result<()> {
    let out = Path::new(output_path);
    if out.exists() {
        std::fs::remove_file(out)?;
    }

    progress("opening database...");
    let mut conn = Connection::open(out).map_err(sql_err)?;

    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA cache_size = -256000;
         PRAGMA locking_mode = EXCLUSIVE;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;",
    )
    .map_err(sql_err)?;

    progress("creating tables...");
    conn.execute_batch(TABLE_DDL).map_err(sql_err)?;

    // ── Load dense arrays ────────────────────────────────────────────────
    progress("loading cached arrays...");
    let shallow = sess
        .cache
        .read_shallow()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "shallow missing"))?;
    let retained = sess
        .cache
        .read_retained()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "retained missing"))?;
    let class_idx = sess
        .cache
        .read_class_idx()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "class_idx missing"))?;
    let idom = sess
        .cache
        .read_idom()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "idom missing"))?;

    let n = shallow.len();
    let class_names = &sess.class_names;
    let vroot = n as u32;

    // ── Sizing parameters (for array length derivation) ──────────────────
    let compressed_oops = sess.report.overview.compressed_oops.unwrap_or(false);
    let ptr_size: u32 = sess.pass1.id_size as u32;
    let ref_size: u32 = if compressed_oops && sess.pass1.id_size == 8 {
        4
    } else {
        ptr_size
    };

    // ── Build per-class aggregates (keyed by class object address) ──────────
    let mut class_inst_count: HashMap<u64, u64> = HashMap::new();
    let mut class_shallow_map: HashMap<u64, u64> = HashMap::new();
    let mut class_retained_map: HashMap<u64, u64> = HashMap::new();
    for i in 0..n {
        let dense = class_idx[i] as usize;
        let addr = sess.class_idx_addrs.get(dense).copied().unwrap_or(0);
        if addr != 0 {
            *class_inst_count.entry(addr).or_insert(0) += 1;
            *class_shallow_map.entry(addr).or_insert(0) += shallow[i] as u64;
            *class_retained_map.entry(addr).or_insert(0) += retained[i];
        }
    }

    // ── Build class metadata from report + pass1 ─────────────────────────
    let r = &sess.report;

    // category from report histogram (keyed by pretty class name)
    let mut hist_category: HashMap<&str, &str> = HashMap::new();
    for h in &r.overview.histogram {
        hist_category.insert(&h.pretty_class, &h.category);
    }

    // ── Collect distinct categories and build id mapping ─────────────────
    let mut cat_names: Vec<String> = vec!["other".to_string()];
    let mut cat_name_to_id: HashMap<String, i64> = HashMap::new();
    cat_name_to_id.insert("other".to_string(), 0);

    for h in &r.overview.histogram {
        let cat = if h.category.is_empty() {
            "other"
        } else {
            &h.category
        };
        if !cat_name_to_id.contains_key(cat) {
            let id = cat_names.len() as i64;
            cat_name_to_id.insert(cat.to_string(), id);
            cat_names.push(cat.to_string());
        }
    }

    // java.lang.Class address for class_obj kind detection
    let jlc_addr: Option<u64> = sess.pass1.class_map.iter().find_map(|(&addr, ci)| {
        sess.pass1.strings.get(&ci.name_id).and_then(|n| {
            let norm = normalize_class_name(n);
            if norm == "java.lang.Class" {
                Some(addr)
            } else {
                None
            }
        })
    });

    // ── Decode string values (opt-in) ────────────────────────────────────
    let string_values: HashMap<u32, String> = if opts.include_strings {
        progress("decoding java.lang.String values (OQL scan)...");
        decode_string_values(sess)?
    } else {
        HashMap::new()
    };

    // ── Compute dominator depths (BFS from roots) ────────────────────────
    progress("computing dominator depths...");
    let mut dom_depth: Vec<Option<i32>> = vec![None; n];
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for i in 0..n {
        if idom[i] == vroot {
            dom_depth[i] = Some(0);
            queue.push_back(i);
        }
    }
    let dc = sess.cache.read_dominator_children()?;
    if let Some((dc_off, dc_tgt)) = dc {
        // BFS using dominator-children CSR
        while let Some(parent) = queue.pop_front() {
            let d = dom_depth[parent].unwrap();
            let start = dc_off[parent] as usize;
            let end = dc_off[parent + 1] as usize;
            for pos in start..end {
                let child = dc_tgt[pos] as usize;
                if child < n && dom_depth[child].is_none() {
                    dom_depth[child] = Some(d + 1);
                    queue.push_back(child);
                }
            }
        }
    } else {
        // Fallback: walk idom chains (slower but works without DC CSR)
        for i in 0..n {
            if dom_depth[i].is_some() {
                continue;
            }
            let mut chain = vec![i];
            let mut cur = i;
            loop {
                let d = idom[cur];
                if d == vroot || d == u32::MAX {
                    break;
                }
                let du = d as usize;
                if du >= n {
                    break;
                }
                if let Some(known) = dom_depth[du] {
                    let base = known;
                    for (j, &node) in chain.iter().rev().enumerate() {
                        dom_depth[node] = Some(base + 1 + j as i32);
                    }
                    break;
                }
                chain.push(du);
                cur = du;
            }
        }
    }

    // ── Load ref counts (graph-mode) ─────────────────────────────────────
    let (outbound_counts, inbound_counts) = if opts.include_edges {
        progress("computing reference counts...");
        let fwd = sess.cache.read_forward_edges()?;
        let inb = sess.cache.read_inbound_csr()?;
        let out_c: Option<Vec<i32>> = fwd.as_ref().map(|(off, _)| {
            (0..n)
                .map(|i| (off[i + 1] as i32) - (off[i] as i32))
                .collect()
        });
        let in_c: Option<Vec<i32>> = inb.as_ref().map(|(off, _)| {
            (0..n)
                .map(|i| (off[i + 1] as i32) - (off[i] as i32))
                .collect()
        });
        (out_c, in_c)
    } else {
        (None, None)
    };

    // ── GC root set ──────────────────────────────────────────────────────
    let gc_root_set: HashSet<u32> = (0..n as u32)
        .filter(|&i| idom[i as usize] == vroot)
        .collect();
    let gc_from_addrs: HashSet<u32> = sess
        .pass1
        .gc_root_addrs
        .iter()
        .filter_map(|&addr| sess.pass1.addr_to_index(addr).map(|i| i as u32))
        .collect();

    // ══════════════════════════════════════════════════════════════════════
    // INSERT DATA
    // ══════════════════════════════════════════════════════════════════════

    // ── category ─────────────────────────────────────────────────────────
    progress("writing categories...");
    {
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare("INSERT INTO category (id, name) VALUES (?1, ?2)")
                .map_err(sql_err)?;
            for (i, name) in cat_names.iter().enumerate() {
                stmt.execute(params![i as i64, name]).map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    // ── dump ─────────────────────────────────────────────────────────────
    progress("writing dump metadata...");
    let total_shallow: u64 = r.overview.total_shallow;
    let total_retained: u64 = r.overview.retention_concentration.total_retained;
    conn.execute(
        "INSERT INTO dump (id, source_name, file_size, format, id_size, ref_size,
                           object_count, total_shallow, total_retained, timestamp_ms)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            r.overview.source_name,
            sess.pass1.file_size as i64,
            r.overview.format,
            sess.pass1.id_size as i64,
            ref_size as i64,
            n as i64,
            total_shallow as i64,
            total_retained as i64,
            sess.pass1.header_timestamp_ms as i64,
        ],
    )
    .map_err(sql_err)?;

    // ── class ────────────────────────────────────────────────────────────
    progress("writing classes...");
    {
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO class (id, name, instance_count, total_shallow, total_retained,
                                    loader_id, category_id, superclass_id, instance_size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )
                .map_err(sql_err)?;

            for (&addr, ci) in &sess.pass1.class_map {
                let name = sess
                    .pass1
                    .strings
                    .get(&ci.name_id)
                    .map(|s| normalize_class_name(s))
                    .unwrap_or_else(|| "<unknown>".to_string());
                let cat_str = hist_category.get(name.as_str()).copied().unwrap_or("other");
                let cat_str = if cat_str.is_empty() { "other" } else { cat_str };
                let cat_id = cat_name_to_id.get(cat_str).copied().unwrap_or(0);
                let inst_count = class_inst_count.get(&addr).copied().unwrap_or(0);
                let tot_shallow = class_shallow_map.get(&addr).copied().unwrap_or(0);
                let tot_retained = class_retained_map.get(&addr).copied().unwrap_or(0);
                let super_addr: Option<i64> = if ci.super_id != 0 {
                    Some(ci.super_id as i64)
                } else {
                    None
                };
                stmt.execute(params![
                    addr as i64,
                    name,
                    inst_count as i64,
                    tot_shallow as i64,
                    tot_retained as i64,
                    ci.loader_id as i64,
                    cat_id,
                    super_addr,
                    ci.instance_size as i64,
                ])
                .map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    // ── class_field ──────────────────────────────────────────────────────
    progress("writing class fields...");
    {
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO class_field (class_id, field_name, field_type, ordinal)
                 VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(sql_err)?;

            for (&addr, ci) in &sess.pass1.class_map {
                for (ord, &(name_id, ty)) in ci.fields.iter().enumerate() {
                    let fname = sess
                        .pass1
                        .strings
                        .get(&name_id)
                        .map(|s| s.as_str())
                        .unwrap_or("<unknown>");
                    let ftype = format!("{}", ty);
                    stmt.execute(params![addr as i64, fname, ftype, ord as i64,])
                        .map_err(sql_err)?;
                }
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    // ── field_name dictionary (for reference.field_name_id) ─────────────
    if opts.include_edges {
        progress("writing field-name dictionary...");
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare("INSERT INTO field_name (id, name) VALUES (?1, ?2)")
                .map_err(sql_err)?;

            // Reserve 0 for "no field name".
            stmt.execute(params![0i64, ""]).map_err(sql_err)?;

            if let Some(pool) = &sess.field_name_pool {
                for (idx, name) in pool.iter().enumerate() {
                    if idx == 0 {
                        continue;
                    }
                    if name.is_empty() {
                        continue;
                    }
                    stmt.execute(params![idx as i64, name]).map_err(sql_err)?;
                }
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    // ── object ───────────────────────────────────────────────────────────
    progress("writing objects...");
    {
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO object (id, class_id, kind, shallow_size, retained_size,
                                     dominator_id, dominator_class_id, dominator_depth,
                                     is_gc_root, length,
                                     outbound_ref_count, inbound_ref_count,
                                     value)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                )
                .map_err(sql_err)?;

            // Primitive-array histogram rows are keyed by type code, not by a
            // class object, so their address is 0. Map them to the dump's
            // `byte[]`/`int[]`/… class row by name instead (boot-loaded, one
            // per type), so they appear in the views that join `class`.
            let prim_class_addr: std::collections::HashMap<String, u64> = sess
                .pass1
                .class_map
                .iter()
                .filter_map(|(&addr, ci)| {
                    let name = normalize_class_name(sess.pass1.strings.get(&ci.name_id)?);
                    prim_elem_size(&name).map(|_| (name, addr))
                })
                .collect();

            for i in 0..n {
                if i % 500_000 == 0 {
                    progress(&format!("writing objects... {}/{}", i, n));
                }

                // class_id: use class object address from class_idx_addrs table.
                // For primitive arrays the address is 0 → NULL class_id.
                let (class_addr, cname_str): (u64, String) = {
                    let dense = class_idx[i] as usize;
                    let addr = sess.class_idx_addrs.get(dense).copied().unwrap_or(0);
                    let name = if addr != 0 {
                        sess.pass1
                            .class_map
                            .get(&addr)
                            .and_then(|ci| sess.pass1.strings.get(&ci.name_id))
                            .map(|s| normalize_class_name(s))
                            .unwrap_or_else(|| {
                                class_names
                                    .get(dense)
                                    .cloned()
                                    .unwrap_or_else(|| "unknown".to_string())
                            })
                    } else {
                        class_names
                            .get(dense)
                            .cloned()
                            .unwrap_or_else(|| "unknown".to_string())
                    };
                    (addr, name)
                };

                let is_class_obj = jlc_addr.is_some_and(|ja| class_addr == ja);
                let kind = derive_kind(&cname_str, is_class_obj);

                // Dominator
                let d = idom[i];
                let dom_id: Option<i64> = if d == vroot || d == u32::MAX {
                    None
                } else {
                    Some(d as i64)
                };
                let dom_class: Option<i64> = if d != vroot && d != u32::MAX && (d as usize) < n {
                    let ddense = class_idx[d as usize] as usize;
                    let da = sess.class_idx_addrs.get(ddense).copied().unwrap_or(0);
                    if da != 0 { Some(da as i64) } else { None }
                } else {
                    None
                };
                let depth: Option<i32> = dom_depth[i];

                let is_root =
                    gc_root_set.contains(&(i as u32)) || gc_from_addrs.contains(&(i as u32));

                // Unified length: arrays from shallow_size, strings from value
                let str_val: Option<&str> = string_values.get(&(i as u32)).map(|s| s.as_str());
                let length: Option<i64> =
                    derive_array_length(shallow[i], kind, &cname_str, ptr_size, ref_size)
                        .or_else(|| str_val.map(|s| s.chars().count() as i64));

                let out_c: Option<i64> = outbound_counts.as_ref().map(|c| c[i] as i64);
                let in_c: Option<i64> = inbound_counts.as_ref().map(|c| c[i] as i64);

                let class_id_col: Option<i64> = if class_addr != 0 {
                    Some(class_addr as i64)
                } else if kind == 2 {
                    prim_class_addr
                        .get(&normalize_class_name(&cname_str))
                        .map(|&a| a as i64)
                } else {
                    None
                };

                stmt.execute(params![
                    i as i64,           // id
                    class_id_col,       // class_id (NULL for prim arrays with no class row)
                    kind as i64,        // kind
                    shallow[i] as i64,  // shallow_size
                    retained[i] as i64, // retained_size
                    dom_id,             // dominator_id
                    dom_class,          // dominator_class_id
                    depth,              // dominator_depth
                    is_root as i64,     // is_gc_root
                    length,             // length
                    out_c,              // outbound_ref_count
                    in_c,               // inbound_ref_count
                    str_val,            // value
                ])
                .map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    // ── reference ────────────────────────────────────────────────────────
    if opts.include_edges {
        progress("loading forward edges from cache...");
        let edges = sess.cache.read_forward_edges()?;
        let field_idx = sess.cache.read_fwd_field_idx()?;
        let field_pool = &sess.field_name_pool;

        if let Some((fwd_off, fwd_tgt)) = edges {
            let total_edges = fwd_off.last().copied().unwrap_or(0) as usize;
            progress(&format!("writing {} references...", total_edges));

            let tx = conn.transaction().map_err(sql_err)?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT OR IGNORE INTO reference (source_id, target_id, field_name_id)
                     VALUES (?1, ?2, ?3)",
                    )
                    .map_err(sql_err)?;

                for src in 0..n {
                    if src % 500_000 == 0 && src > 0 {
                        progress(&format!("writing references... {}/{}", src, n));
                    }
                    let start = fwd_off[src] as usize;
                    let end = fwd_off[src + 1] as usize;
                    for pos in start..end {
                        let tgt = fwd_tgt[pos] as i64;
                        let field_name_id: i64 = field_idx
                            .as_ref()
                            .and_then(|fi| {
                                let idx = fi[pos] as usize;
                                if idx == 0 {
                                    None
                                } else {
                                    field_pool.as_ref().and_then(|p| {
                                        p.get(idx).filter(|s| !s.is_empty()).map(|_| idx as i64)
                                    })
                                }
                            })
                            .unwrap_or(0);
                        stmt.execute(params![src as i64, tgt, field_name_id])
                            .map_err(sql_err)?;
                    }
                }
            }
            tx.commit().map_err(sql_err)?;
        } else {
            progress("(no forward edges in cache — skipping reference table)");
        }
    }

    // ── Build indexes ────────────────────────────────────────────────────
    progress("building indexes...");
    conn.execute_batch(INDEX_DDL).map_err(sql_err)?;

    // ── Build views ─────────────────────────────────────────────────────
    progress("creating views...");
    conn.execute_batch(VIEW_DDL).map_err(sql_err)?;

    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(sql_err)?;

    progress("running ANALYZE for query planner statistics...");
    conn.execute_batch("ANALYZE;").map_err(sql_err)?;

    let db_size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    let db_mb = db_size as f64 / (1024.0 * 1024.0);
    progress(&format!(
        "done — {:.1} MB, {} objects, {} classes, {} categories, {} class fields written to {}",
        db_mb,
        n,
        sess.pass1.class_map.len(),
        cat_names.len(),
        sess.pass1
            .class_map
            .values()
            .map(|ci| ci.fields.len())
            .sum::<usize>(),
        output_path
    ));

    Ok(())
}

/// Decode java.lang.String values using the OQL escalated path.
fn decode_string_values(sess: &CachedSession) -> io::Result<HashMap<u32, String>> {
    let dump_path = sess.dump_path.to_string_lossy().to_string();
    let oql = "SELECT @objectId, toString(s) FROM java.lang.String s LIMIT 5000000";
    let opts = crate::AnalyzeOptions {
        reachable_only: true,
        ..Default::default()
    };
    let results = crate::run_oql_query(&dump_path, oql, true, &opts)?;
    let mut map = HashMap::new();
    for result in &results {
        for row in &result.rows {
            if row.len() >= 2 {
                let idx = match &row[0] {
                    crate::query::model::QueryValue::Int(i) => Some(*i as u32),
                    _ => None,
                };
                let val = match &row[1] {
                    crate::query::model::QueryValue::Str(s) => Some(s.clone()),
                    crate::query::model::QueryValue::Null => Some(String::new()),
                    _ => None,
                };
                if let (Some(i), Some(v)) = (idx, val) {
                    map.insert(i, v);
                }
            }
        }
    }
    Ok(map)
}
