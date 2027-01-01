# OQL — Object Query Language

`hprof-analyzer` ships a SQL-flavoured query language, modelled on Eclipse MAT's
OQL, for interrogating a heap dump. You can run queries three ways:

1. **`query` subcommand** — parse the dump once and print result tables to the
   terminal (or start an interactive REPL). Fast; no full report is built.
2. **`--query` / `--query-file` on the main command** — run queries *and* fold
   their results into a full Markdown/HTML/JSON report.
3. **`[[query]]` entries in a config file** — persist a query set alongside a
   dump so every report includes the same views.

Every example below was run against `tests/fixtures/dump_4_philosophers.hprof`.

If your OQL queries are too slow (every query is a full heap scan — no indexes),
consider exporting to SQLite first and querying with SQL:
`hprof-analyzer heap export-db dump.hprof dump.sqlite`.
See [SQLite export](sqlite-export.md) for schema docs, OQL→SQL translation
examples, and benchmark numbers.  Across 45 queries on five dumps (103 K–10 M
objects), SQL was **12–55× faster** than OQL — typically 20–30× on medium-sized
heaps, narrowing to 12–17× on dumps with millions of objects where B-tree pages
no longer fit in the page cache.  Every single query was faster in SQL.

---

## Quick start

```console
$ hprof-analyzer query heap.hprof --query "SELECT COUNT(*) FROM java.lang.String"
COUNT(*)
23331
(1 row)
```

Interactive REPL (tab-completion for keywords, class names, attributes, and the
`-- @viz` directive):

```console
$ hprof-analyzer query heap.hprof --repl
oql> SELECT @displayName FROM java.lang.Thread LIMIT 3
```

Multiple queries in one run (repeat `--query`, or one query per line in a file):

```console
$ hprof-analyzer query heap.hprof \
    --query "SELECT COUNT(*) FROM java.lang.String" \
    --query "SELECT COUNT(*) FROM java.lang.Thread"
```

---

## Interactive REPL

Start the REPL with `hprof-analyzer query heap.hprof --repl`.  It provides a
full line-editing environment for exploratory heap analysis.

### Basics

- **Tab completion** — keywords, class names, field names, attributes, `!`-commands, view names, and column names from the last result.
- **Persistent history** — `~/.hprof_oql_history` (up to 1,000 entries).  `↑`/`↓` navigate history; `Ctrl-R` reverse-searches.
- **Multi-line queries** — end with `;` or a blank line.

### Named views

Pre-written queries you can run by name instead of typing OQL:

```
/views                                # list all views (built-in + user)
/views thread                         # filter by substring
!run top-classes-by-count             # run a built-in view
top-classes-by-count                  # bare name works too
top-cl                                # unique prefix works
```

#### User-defined views

Save your own queries so they persist across sessions:

```
!define big-strings SELECT * FROM java.lang.String s WHERE s.value.length > 1000 LIMIT 50
big-strings                           # run it
!undefine big-strings                 # remove it
```

User views are saved to `~/.config/hprof-analyzer/config.toml` (or
`$XDG_CONFIG_HOME/hprof-analyzer/config.toml`).  They shadow built-in views
with the same name.

### Result shaping (`!` commands)

After a query returns, you can reshape the result without re-running:

| Command | Effect |
|---------|--------|
| `!filter <pat>` | keep rows matching substring or `/regex/` (`/i` = case-insensitive) |
| `!filter @<col> <pat>` | filter on a specific column (alias: `!grep`) |
| `!not <pat>` | exclude matching rows (alias: `!exclude`) |
| `!sort <col>` | sort ascending; `-col` for descending; comma-separate for multi-column |
| `!select <cols>` | keep only named columns (names, numbers, or ranges like `1-3`) |
| `!drop <cols>` | remove columns |
| `!rename <old> <new>` | rename a column |
| `!distinct` | remove duplicate rows (alias: `!dedup`) |
| `!sample [N]` | N random rows (default 10) |
| `!top [N]` / `!head [N]` | first N rows (default 10) |
| `!tail [N]` | last N rows (default 10) |
| `!unique <col> [N]` | distinct value counts, top N by frequency |
| `!pivot <col> [N]` | group by column → (value, count) table |
| `!undo` | undo the last shaping command |

### Inspecting results

| Command | Effect |
|---------|--------|
| `!count` / `!wc` | row × column shape |
| `!wc <col>` | non-null count for a column |
| `!cols` | list columns with inferred type and fill rate |
| `!row [N\|first\|last\|next\|prev]` | detail view of a single row (key=value pairs) |
| `!stats [col]` | numeric summary: min, max, mean, stddev, p50, p90, p99, sum |

### Exporting

| Command | Effect |
|---------|--------|
| `!save <file> [OQL]` | write CSV/TSV/JSON (format detected from extension); optional inline query |
| `!export [csv\|tsv\|json] [file]` | export to stdout or file (default: CSV to stdout) |

### Display settings

| Command | Effect |
|---------|--------|
| `!set` | show current settings |
| `!set limit <N>` | cap displayed rows (0 = unlimited) |
| `!set bytes raw\|human` | byte columns as integers or `4.3 KiB` |
| `!set color on\|off` | ANSI color in output |
| `!set null <str>` | null display string (default: `null`) |
| `!width [N]` | cell display width cap (0 = unlimited) |

### Heap exploration

| Command | Effect |
|---------|--------|
| `!classes [pat]` | list class names (substring filter) |
| `!fields [pat]` | list field names |
| `!describe <class>` | show fields, types, superclass |
| `!obj <class>#<N>` | inspect a single object by dense index |
| `!count <class>` | instance count shortcut |
| `!reachable` / `!all` / `!mode` | toggle/show GC-reachability mode |

### Help

Type `!help` for a compact overview, or `!help <topic>` for a deep-dive:

```
!help oql        OQL language reference
!help views      named views: running, defining, listing
!help filter     filtering and searching rows
!help sort       sorting
!help export     CSV / TSV / JSON export
!help set        display settings
!help explore    heap exploration
!help inspect    inspecting results
!help shape      all result-shaping commands
!help history    command history
!help keys       keyboard shortcuts
!help tips       workflow recipes
```

---

## Grammar surface

```
SELECT [DISTINCT] [OBJECTS] <select-list> [AS RETAINED SET]
  FROM [OBJECTS [OF CLASS]] <class | "regex" | INSTANCEOF class | ( subquery ) | (VALUES …) AS t(cols) | ENTRIES class> [alias]
  [JOIN <source> [AS alias] ON <expr> = <expr>]
  [WHERE <predicate>]
  [GROUP BY <expr> [, <expr>]]
  [HAVING <predicate>]
  [ORDER BY <expr> [ASC|DESC] [, …]]
  [LIMIT <n>] [OFFSET <n>]
[UNION [ALL] <select> ...] | [INTERSECT <select>] | [EXCEPT <select>]
```

A `WITH <name> AS (<select>) [, …]` clause may precede the first `SELECT`
(see [WITH (CTEs)](#with-ctes)).

### SELECT list

- `*` — project the matched object itself.
- A bare alias (`s`) — projects the object, same as `*`.
- A reference field (`s.value`, `h.table`) yields the referenced object, shown as `Class@index`. A String's `value` is its backing `byte[]`/`char[]`, not text: use `toString(s)` for the text (a query projecting `s.value` of a String says so in its result note).
- An attribute: `@objectId`, `@objectAddress`, `@usedHeapSize`,
  `@retainedHeapSize`¹, `@displayName`, `@length`, `@inbounds`¹, `@outbounds`¹,
  `@category`, `@superclass`, `@collectionSize`, `@fillRatio`,
  `@dominatorClass`¹, `@dominatorDepth`¹, `@valueArray`, `@referenceArray`,
  `@root` (bool: is this object a GC root?), `@GCRootInfo` (alias `@info`),
  `@GCRoots`, `@name`. Aliases: `@index` → `@objectId`, `@class` → `@displayName`.
- A field path: `s.fieldName`, `s.a.b`.
- A function: `classof(x)`, `toString(x)`, `toHex(e)`, `jsonify(x[, depth])`,
  `path(a, b)`, `dominators(x)`¹, `dominatorof(x)`¹, `pathToRoot(x)`¹.
- A string function (also callable as a method, `s.upper()`): `upper`, `lower`,
  `trim`, `ltrim`, `rtrim`, `length`, `substring(s, start[, len])` (alias
  `substr`), `concat`, `replace(s, from, to)`.
- An aggregate: `COUNT(*)`, `SUM(e)`, `MIN(e)`, `MAX(e)`, `AVG(e)`,
  `MEDIAN(e)`, `PERCENTILE(e, <int>)`, `COUNT(DISTINCT e)`. Any aggregate may
  carry a `FILTER (WHERE <predicate>)` clause that restricts it to matching rows,
  e.g. `COUNT(*) FILTER (WHERE @usedHeapSize > 1024)`.
- A window function: `ROW_NUMBER()`, `RANK()`, `DENSE_RANK()`, `LAG(e[,off[,default]])`,
  `LEAD(e[,off[,default]])` followed by `OVER (…)` — see [Window functions](#window-functions).
- `<expr> AS <name>` — rename the output column.

¹ Requires the **full analysis pipeline** — see the caveat below.

### FROM source

| Form | Meaning |
|------|---------|
| `FROM java.lang.String` | exact class name |
| `FROM OBJECTS java.lang.String` | identical to the above (`OBJECTS` is an optional MAT no-op keyword) |
| `FROM OBJECTS OF CLASS java.lang.Number` | MAT spelling of `FROM INSTANCEOF`: the class **and its subclasses** (unlike plain `FROM OBJECTS <class>`, which is exact) |
| `FROM INSTANCEOF java.lang.Object` | the class and all subclasses (superclass chain only; see below) |
| `FROM java.util.zip.ZipFile*` | prefix glob: the class itself plus subclasses and `$`-joined inner classes (`ZipFile$Source`) |
| `FROM "java\.lang\..*"` | class-name regex (double-quoted) |
| `FROM OBJECTS 0x1295e2f8` | single object by **heap address** (hex literal) |
| `FROM OBJECTS 42` | single object by **dense index** (decimal literal — the `@objectId` value from a query result) |
| `FROM ( SELECT … ) s` | subquery as the row source |
| `FROM ENTRIES java.util.ArrayList`¹ | iterate logical entries of a collection — see [FROM ENTRIES](#from-entries) |
| `FROM (VALUES (1, "a"), (2, "b")) AS t(n, s)` | inline literal rows — see [VALUES](#values-source) |

**`INSTANCEOF` and interfaces.** HPROF dumps record each class's superclass but not the
interfaces it implements, so `INSTANCEOF` (in `FROM` and in `WHERE x INSTANCEOF C`) matches a
class and its subclasses only. `INSTANCEOF java.util.List`, `java.util.Map`,
`java.lang.CharSequence`, `java.io.Serializable` and other interfaces match nothing (Eclipse MAT
has the same limitation); an empty result for such a target carries a note saying so. Use an
abstract base class (`java.util.AbstractList`, `java.util.AbstractMap`,
`java.util.AbstractCollection`), a concrete class, or a name regex such as
`FROM "java\.util\..*Map"`.

### JOIN

`INNER JOIN` and `LEFT JOIN` attach extra columns from a second source to each matched row:

```
SELECT classof(t), c.instance_count
FROM java.lang.Thread t
JOIN __classes__ c ON classof(t) = c.class_name
```

Supported join sources:

| Source | Columns |
|--------|---------|
| `(VALUES (…)) AS t(cols)` | user-defined inline rows |
| `__classes__` | `class_name`, `instance_count`, `shallow_total`, `retained_total` |
| `__gc_roots__` | `dense_idx`, `root_type`, `root_type_name` |
| `__threads__` | `serial`, `obj_idx`, `name`, `is_daemon`, `priority` |

The virtual tables also work as a FROM target — one row per class / GC root /
thread record, materialized from the pipeline data with no heap-object scan:

```
SELECT class_name, instance_count, shallow_total
FROM __classes__
ORDER BY shallow_total DESC LIMIT 10
```

Bare `JOIN` means `INNER JOIN`. `LEFT JOIN` keeps outer rows that have no match (right-side columns become `NULL`).

`WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, aggregates and window functions see the **joined row**, so
they may use the columns of either side:

```sql
-- How many Thread objects, per class that has more than 3 instances in the dump
SELECT c.class_name, COUNT(*) AS n
FROM java.lang.Thread t
JOIN __classes__ c ON classof(t) = c.class_name
WHERE c.instance_count > 3
GROUP BY c.class_name
```

A virtual table is run as an ordinary inner query (`SELECT * FROM __classes__`) and joined as rows,
so the cost is one extra query over the (small) table, not a heap scan. The same holds for
`JOIN (SELECT …) AS t` and `JOIN (VALUES …) AS t(…)`.

### Predicates (WHERE)

- Comparisons: `=`, `!=`, `<`, `<=`, `>`, `>=`.
- `<expr> IS NULL` / `<expr> IS NOT NULL` — test a reference/field for null
  (e.g. `WHERE s.value IS NOT NULL`).
- `LIKE "pattern"` / `NOT LIKE "pattern"` — RHS must be a string literal. Accepts
  both **SQL globs** (`%` = any sequence, `_` = any single character) and
  **regex** patterns interchangeably: `LIKE "%error%"` and `LIKE ".*error.*"` both work.
- `<expr> BETWEEN <lo> AND <hi>` / `NOT BETWEEN` — inclusive range (see
  [COALESCE, NULLIF, BETWEEN](#coalesce-nullif-between)).
- `EXISTS ( SELECT … )` / `NOT EXISTS ( … )` — correlated existence test (see
  [EXISTS subquery](#exists-subquery)).
- `<attr> INSTANCEOF <class>`.
- `<attr> IN ( SELECT @objectAddress FROM … )` — membership against a subquery
  that selects a single address-valued column.
- `<expr> IN (<v1>, <v2>, …)` — literal-list membership (desugars to `=` OR-chain).
- `<attr> NOT IN ( SELECT @objectAddress FROM … )` — exclusion; equivalent to
  `NOT (<attr> IN (…))`.
- `<expr> NOT IN (<v1>, <v2>, …)` — literal-list exclusion (desugars to `!=` AND-chain).
- Boolean literals `true` / `false` are valid predicates (e.g. `WHERE true`).
- Combine with `AND`, `OR`, `NOT`, parentheses.

### Ordering, limiting, union

- `ORDER BY <expr> [ASC|DESC]` sorts the full result before `LIMIT`. Multiple
  comma-separated sort keys are allowed. Sort keys may be projected or
  unprojected expressions; unprojected keys are evaluated internally for sorting
  and are not appended to output columns.
- `LIMIT n` caps rows. `OFFSET m` skips the first `m` rows (apply after
  `ORDER BY`); `LIMIT n OFFSET m` paginates. In a `UNION`, a trailing
  `LIMIT`/`OFFSET` applies to the combined result.
- `UNION` concatenates branches and removes duplicate rows; `UNION ALL` keeps
  duplicates (cheaper — no dedup pass). Aggregates are **not** allowed inside a
  UNION branch.

### Not supported

`eval(...)` and `${snapshot}` reflection are MAT features we do **not**
implement.

---

## GROUP BY and HAVING

`GROUP BY` groups rows by one or more expressions and applies aggregate
functions per group. `HAVING` filters groups after aggregation (analogous to
`WHERE` filtering rows before aggregation).

```sql
-- Count instances per class
SELECT @displayName, COUNT(*) AS n
FROM INSTANCEOF java.lang.Object
GROUP BY @displayName
ORDER BY n DESC
LIMIT 10

-- Only classes with many instances
SELECT @displayName, COUNT(*) AS n
FROM INSTANCEOF java.lang.Object
GROUP BY @displayName
HAVING COUNT(*) > 100
ORDER BY n DESC
```

A GROUP BY key may also be a SELECT alias: `SELECT @displayName AS cn, COUNT(*) FROM
INSTANCEOF java.lang.Object GROUP BY cn`. If an alias has the same name as a field, the alias
wins (as in SQL/MAT). Grouping by the alias of an aggregate is an error.

`toString(s)` can appear as a GROUP BY key to find duplicate String values:

```sql
-- Top duplicate String values (the `duplicate-strings` named query)
SELECT toString(s) AS value, COUNT(*) AS count
FROM java.lang.String s
GROUP BY toString(s)
HAVING COUNT(*) > 1
ORDER BY count DESC
LIMIT 30
```

Only `COUNT(*)` and `COUNT(toString(s))` are supported as aggregates in a
`toString`-query — `SUM`, `AVG`, `MIN`, `MAX` over an attribute that is only
available at decode time are rejected with an actionable error.

---

## Window functions

Window functions compute a value across a set of rows related to the current
row, without collapsing them the way `GROUP BY` does. Each is followed by an
`OVER (…)` clause giving an optional `PARTITION BY` (reset per group) and an
optional `ORDER BY` (ranking/offset order):

```
<window-fn> OVER ([PARTITION BY <expr> [, …]] [ORDER BY <expr> [ASC|DESC] [, …]])
```

Supported window functions:

| Function | Result |
|----------|--------|
| `ROW_NUMBER()` | 1-based sequential number within the partition |
| `RANK()` | rank with gaps after ties |
| `DENSE_RANK()` | rank without gaps |
| `LAG(e [, offset [, default]])` | value of `e` `offset` rows before (default 1); `default` when out of range |
| `LEAD(e [, offset [, default]])` | value of `e` `offset` rows after (default 1) |

```sql
-- Number each String by size, largest first
SELECT @objectId AS id, @usedHeapSize AS bytes,
       ROW_NUMBER() OVER (ORDER BY @usedHeapSize DESC) AS n
FROM java.lang.String LIMIT 10

-- Rank instances WITHIN each class by retained size
SELECT classof(x) AS class, @retainedHeapSize AS ret,
       RANK() OVER (PARTITION BY classof(x) ORDER BY @retainedHeapSize DESC) AS r
FROM INSTANCEOF java.lang.Object x

-- Compare each size to the previous row's size
SELECT @usedHeapSize AS bytes,
       LAG(@usedHeapSize, 1, 0) OVER (ORDER BY @usedHeapSize) AS prev
FROM java.lang.String LIMIT 10
```

A trailing `ORDER BY` / `LIMIT` on the whole query still applies to the final
result after the window function is evaluated.

---

## CASE WHEN

`CASE WHEN … THEN … ELSE … END` returns different values based on conditions.
It can be used in `SELECT` and `GROUP BY` expressions.

```sql
-- Bucket objects by size class
SELECT
  CASE
    WHEN @usedHeapSize > 10000 THEN "large"
    WHEN @usedHeapSize > 1000  THEN "medium"
    ELSE "small"
  END AS size_class,
  COUNT(*) AS n
FROM INSTANCEOF java.lang.Object
GROUP BY
  CASE
    WHEN @usedHeapSize > 10000 THEN "large"
    WHEN @usedHeapSize > 1000  THEN "medium"
    ELSE "small"
  END
ORDER BY n DESC
```

---

## COALESCE, NULLIF, BETWEEN

`COALESCE(e1, e2, …)` returns the first non-null argument.
`NULLIF(e1, e2)` returns `null` when `e1 = e2`, otherwise returns `e1`.
`e BETWEEN a AND b` is equivalent to `e >= a AND e <= b`.

```sql
-- Replace null with a default (toString returns null when the backing array is absent)
SELECT COALESCE(toString(s), "<null>") AS val FROM java.lang.String s

-- Filter to objects of moderate size
SELECT COUNT(*) FROM java.lang.Object
WHERE @usedHeapSize BETWEEN 100 AND 1000
```

---

## String fields and text

A field that holds a `java.lang.String` is a **reference**: `SELECT i.name FROM app.Item i` yields the
String *object* (`java.lang.String@0x…`), not its text. Wherever a query asks a question about the
text, the String is decoded and the text is used, so a field behaves like a string column:

| Use | Example | Compares |
|-----|---------|----------|
| equality, `<>`, `<`, `<=`, `>`, `>=`, `BETWEEN` | `WHERE i.name > "B"`, `i.name BETWEEN "a" AND "m"` | text (code-point order, case-sensitive) |
| `LIKE` / `NOT LIKE` | `WHERE i.name LIKE "ab%"` | text |
| `NULLIF`, `COALESCE` with a text operand | `NULLIF(i.name, "none")` | text |
| text functions | `UPPER(i.name)`, `i.name.length()`, `TRIM`, `SUBSTR`, `REPLACE`, `STARTSWITH`, `ENDSWITH` | text |
| a path that ends in a String field | `WHERE i.next.name = "x"` | text of the String the path reaches |
| `IN (SELECT …)` over String fields | `WHERE i.name IN (SELECT j.name FROM app.Item j WHERE j.qty = 1)` | text on both sides |

Two different `String` objects holding the same characters are therefore equal under `=` and
`IN`. To work with **object identity** instead, use the object's `@objectId`: `COUNT(DISTINCT i.name.@objectId)`
counts distinct String objects, `COUNT(DISTINCT toString(i.name))` distinct texts.

Notes:

- A `NULL` reference (or a String whose backing array is not in the dump) is `NULL` in every
  comparison, so it never matches `=`, `<>`, `<` … and is skipped by `COUNT(col)`.
- Selecting the field keeps the object (`Class@addr`); select `toString(i.name)` when you want the
  text in the output. A reference column carried through a subquery or CTE
  (`SELECT t.n FROM (SELECT i.name AS n …) t`) is still the object.
- Text length counts Unicode code points (`LENGTH("😀a")` is 2), not UTF-16 units.
- `COUNT(i.next.name)` counts the non-null references at the end of the path; `COALESCE(i.next.name, x)`
  yields the first non-null one, and `COALESCE(i.name, "none") = "world"` compares text.
- `CONCAT(i.name, "!")` joins the text of a String field (a numeric field stays a number).
- `GROUP BY i.name HAVING i.name = "hello"` (or `LIKE`, `LENGTH(i.name) = 5`) groups and filters by the
  text of the field; `COUNT(*) FILTER (WHERE i.next.name = "world")` compares text too.
- In `JOIN (VALUES ("hello", "one")) v(k, tag) ON i.name = v.k` the String field is compared as text.

---

## Mixing instance fields with late attributes

`@retainedHeapSize`, `@dominatorDepth`, `@dominatorClass` and `dominatorof(x)` come from the
analysis that runs *after* the heap scan, while instance fields (`i.qty`) are read *during* it.
They can still be combined freely in one expression, predicate, aggregate or sort key:

```sql
SELECT i.qty, i.@retainedHeapSize - i.qty * 8 AS overhead
FROM app.Item i
WHERE i.qty < 5 OR i.@retainedHeapSize > 1048576   -- field OR retained
ORDER BY i.@retainedHeapSize / (i.qty + 1) DESC     -- field and retained in one key
LIMIT 10
```

`NOT (field AND retained)`, `HAVING SUM(i.qty + i.@retainedHeapSize) > …`, `SELECT DISTINCT
field + retained`, `ROW_NUMBER() OVER (ORDER BY field - retained)` and
`COUNT(*) FILTER (WHERE field < retained)` all work the same way.

How: such a query is answered over one inner scan that materialises every attribute of the query as a
column (`i.qty`, `i.@retainedHeapSize`, …); the expression, filter, grouping and sort then run over
those columns. Consequences: the whole class is scanned (the `WHERE` is evaluated afterwards, not
used to prune the scan). A query
that only uses each kind in separate terms (`WHERE i.qty > 5 AND i.@retainedHeapSize > 100`) is
not rewritten.

The same inner-scan technique answers **array subscripts under an aggregate or `GROUP BY`**
(`SELECT SUM(x[0]) FROM int[] x`, `GROUP BY x[0]`).

---

## Arithmetic, NULL and aggregate edge cases

Every execution path (scan, cached, escalated) follows the same rules:

- **Integer arithmetic wraps** like Java `long`: `+`, `-`, `*` (and `SUM`'s running total) overflow
  silently in two's complement; `/ 0` and `% 0` give `NULL`. If a result must not wrap, `CAST` an
  operand to `FLOAT`.
- **`CAST(x AS INT)`** is the 64-bit integer type (there is no narrower type, so
  `CAST(9000000000 AS INT)` is `9000000000`); a float outside the 64-bit range, `NaN` or an
  unparsable string gives `NULL`.
- **Aggregates over nothing**: `COUNT` is `0`; `SUM`, `AVG`, `MIN`, `MAX`, `MEDIAN`, `PERCENTILE`
  and `STDDEV` are `NULL` when there are no rows or every input is `NULL` (also per group, and for
  `FILTER`ed aggregates whose filter matches nothing).
- **`-0.0` and `0.0`** are the same `GROUP BY` / `DISTINCT` key.
- **`substring(s, start, len)`** with a negative `len` is `NULL`; a `start` past the end gives `""`.
- **Type errors on constants**: a literal of the wrong type for a string function
  (`upper(5)`, `substring(s, "a")`, `replace(s, 1, 2)`) is a query error, not a silent `NULL`.
  (A non-constant operand of the wrong type still evaluates to `NULL` for that row.)
- **`LAG` / `LEAD`** take a non-negative integer offset; a negative offset is an error.

---

## EXISTS subquery

`EXISTS (SELECT …)` is true when the inner query returns at least one row.
It is non-correlated: the inner query runs once before the outer scan. If
`EXISTS` evaluates to false, the outer query returns 0 rows immediately.
Because the subquery is not re-evaluated per outer row, `EXISTS` cannot filter
by a per-row condition — it either admits all outer rows or none.

```sql
-- Run analysis only when leaked connections exist
SELECT COUNT(*) FROM java.lang.Object
WHERE EXISTS (SELECT * FROM com.example.Connection c WHERE c.closed = false)
```

---

## INTERSECT and EXCEPT

`INTERSECT` returns rows present in **both** result sets.
`EXCEPT` returns rows present in the first set but **not** the second.

```sql
-- Class names in both cache and pool namespaces
SELECT @displayName FROM "com\.example\.cache\..*"
INTERSECT
SELECT @displayName FROM "com\.example\.pool\..*"

-- Strings only in the large set, not the small set
SELECT toString(s) FROM java.lang.String s WHERE @usedHeapSize > 100
EXCEPT
SELECT toString(s) FROM java.lang.String s WHERE @usedHeapSize > 1000
```

---

## WITH (CTEs)

`WITH <name> AS (<subquery>)` binds a name you can use as a `FROM` target in the
main query — a common table expression. Each reference runs its own copy of the
body (results are correct; the body is not materialized once and shared):

```sql
WITH big AS (
  SELECT @objectId FROM java.lang.String WHERE @usedHeapSize > 10000
)
SELECT @objectId AS id, @usedHeapSize AS bytes
FROM big ORDER BY bytes DESC LIMIT 10
```

A CTE body that selects whole objects or `@objectId` is a semi-join keyed on object
identity, so project the attributes you want in the **main** query. A CTE body that
selects **columns** (`WITH x AS (SELECT i.qty AS q, i.name AS n FROM app.Item i)`) is a row
source instead: read its columns as `x.q`, `x.n` in the main query, aggregate them
(`SELECT COUNT(x.q), SUM(x.q) FROM x`), filter, group and sort them. Reference columns stay
objects (see [String fields and text](#string-fields-and-text)).

Rules:

- CTE names must be unique within the `WITH` clause.
- A CTE is self-contained: it cannot reference another CTE (that would nest
  subqueries beyond one level), and recursive CTEs are rejected.
- `FROM <name> [alias]` may keep an explicit alias (`FROM big b`); otherwise the
  CTE name doubles as the alias.
- Each CTE body is a single `SELECT` — a `UNION` tail inside a CTE body is not
  allowed (same restriction as inline `FROM`-subqueries).

---

## Array indexing and slicing

`value[i]` returns the element at index `i` (0-based). `value[i:j]` returns a
slice of elements from index `i` up to (but not including) `j`. Out-of-bounds
accesses return `null`.

```sql
-- First element of each array (null if empty or out of bounds)
SELECT @objectId, value[0] AS first FROM byte[] b LIMIT 10

-- Slice of elements
SELECT @objectId, value[1:4] AS mid FROM byte[] b LIMIT 10
```

The base may be the FROM alias of an array class (`x[0]` over `FROM int[] x`) or a reference field
or path that holds an array (`h.data[1]`, `h.data[0:2]`). Subscripts work in the `SELECT` list, in
`WHERE` (`WHERE x[0] = 1`, `WHERE x[0] IS NULL`), in `ORDER BY`, and under aggregates and
`GROUP BY` (`SELECT x[0], COUNT(*) FROM int[] x GROUP BY x[0]`, `SUM(x[0])`). A slice is returned
as a JSON array text (`[2,3]`).

**Requires `offsets.bin`** (built by `heap load` / `load_dump`; a plain `query` run captures the
offsets it needs itself). Without it, subscript expressions return `null` with no error. Not
available in the web version.

---

## Object expansion: `jsonify`

`jsonify(x)` expands an object to a JSON tree, following references up to a
configurable depth (default 3). It is the equivalent of Eclipse MAT's object
inspector, usable directly in OQL.

```sql
SELECT jsonify(x) FROM INSTANCEOF java.util.HashMap x LIMIT 3
SELECT jsonify(x, 2) FROM java.lang.Thread x LIMIT 5
```

**Requires `offsets.bin`** (built automatically by `heap load` / `load_dump`).
Not available in the web version.

### jsonify output format

Each expanded object is a JSON object with `@address`, `@class`, and a key per
field. References are expanded recursively up to `depth` levels.

When a limit is reached, the affected field carries `@notExpanded` explaining
why:

| `@notExpanded` value | Meaning |
|----------------------|---------|
| `"depth limit (N)"` | Reference sits past the depth cap |
| `"cycle"` | Back-edge to an ancestor — the reference graph contains a cycle |
| `"object budget reached (…)"` | Too many objects decoded in this cell |

When any cut happened, the root object gains an `"@truncated"` key listing all
reasons (e.g. `"depth limit reached (3 levels); a reference cycle was cut"`).

**Cycle example** — `A.next → B`, `B.prev → A`:

```json
{
  "@class": "com.acme.A",
  "@address": "0x1000",
  "next": {
    "@class": "com.acme.B",
    "@address": "0x2000",
    "prev": {
      "@ref": "0x1000",
      "@index": 0,
      "@class": "com.acme.A",
      "@notExpanded": "cycle"
    }
  },
  "@truncated": "a reference cycle was cut"
}
```

The `@ref` / `@index` / `@class` keys on a cut node let you identify the target
object without re-expanding it. `@index` is the dense object index (same as
`@objectId`) — pass it to `inspect_object` or `browse_dominators` for further
inspection.

---

## Virtual attributes reference

These attributes are available in any `SELECT` or `WHERE` expression. Attributes
marked ¹ require the full analysis pipeline.

| Attribute | Type | Description |
|-----------|------|-------------|
| `@objectId` | Int | Dense object index (0-based); pass as `FROM OBJECTS N` (decimal) to look up a specific object |
| `@objectAddress` | Int | Raw HPROF heap address; pass as `FROM OBJECTS 0x…` (hex) to look up a specific object |
| `@usedHeapSize` | Int | Shallow heap size of this object |
| `@retainedHeapSize`¹ | Int | Total heap retained exclusively by this object |
| `@displayName` | Str | Class name (dot-form) |
| `@length` | Int | Array length; `null` for non-arrays |
| `@inbounds`¹ | Obj | Incoming reference objects — **must be the sole SELECT item** (row-expanding: one row per referencing object) |
| `@outbounds`¹ | Obj | Outgoing reference objects — **must be the sole SELECT item** (row-expanding: one row per referenced object) |
| `@category` | Str | Classifier bucket: `"jdk"`, `"framework"`, `"other"`, or a user-defined name |
| `@superclass` | Str | Pretty class name of the immediate superclass; `null` for `java.lang.Object` |
| `@collectionSize` | Int | Logical element count from the collection's size field; `null` for non-collections |
| `@dominatorClass`¹ | Str | Class name of the immediate dominator object |
| `@dominatorDepth`¹ | Int | Distance (in dominator hops) from GC roots |

> **Caution — `SUM(@retainedHeapSize)`:** it double-counts objects retained by
> MULTIPLE holders (shared children are counted once per holder). It is NOT
> comparable to the histogram/report retained totals, which use single-ownership
> dominator accounting. Use it only for relative per-class comparisons.

> The triage's **Off-Heap (DirectByteBuffer)** total sums `capacity` fields and
> is only verifiable via OQL when the dump is loaded with the reference graph
> (`--with-graph` / `load_dump({with_graph: true})`).

### `pathToRoot(alias)`¹

Walks `idom[]` upward from each matched object to the GC root, emitting one row
per hop. Same output schema as `dominators(alias)` but traverses *up* instead of
collecting children.

```sql
-- Show the retainer chain of the biggest String
SELECT pathToRoot(s)
FROM java.lang.String s
ORDER BY @retainedHeapSize DESC
LIMIT 1
```

---

## FROM ENTRIES

`FROM ENTRIES <ClassName>` iterates the **logical entries** of a Java collection
instead of the collection objects themselves. Each row represents one element
(List/array types) or one key-value pair (Map types).

```sql
-- All elements of ArrayList instances
SELECT index, element FROM ENTRIES java.util.ArrayList LIMIT 20

-- Equivalent to inspecting elementData[] manually, but cleaner
```

**Supported:** `java.util.ArrayList`, `java.util.Vector`, `java.util.ArrayDeque`
(list types — yield `(index: Int, element: Int)` rows where `element` is the
dense object index of each non-null element), and `java.util.HashMap`,
`java.util.LinkedHashMap`, `java.util.HashSet` (map/set types — yield
`(key: Int, value: Int)` rows). Unknown collection types return an informative
note instead of silently producing no rows.

`FROM ENTRIES` requires the **full analysis pipeline** (forward reference graph).
Running it in query-only mode (`query` subcommand) returns zero rows with a clear
error message.

### Adding support for new collection types

The collection registry lives in `src/collections.rs` as `builtin_coll_descs()` —
a `Vec<CollDesc>` where each entry describes one class:

```rust
CollDesc {
    class_name: "com/example/MyList",   // slash-form
    size_field:  Some(("size", "com/example/MyList")),   // (field, declaring_class)
    array_field: Some(("elements", "com/example/MyList")),
    nested_map_field: None,
    kind: CollKind::List,
}
```

You can also add entries via config (`.hprof-analyzer.toml`):

```toml
[[collection]]
class_name = "com.example.MyList"
kind = "list"
size_field = "size"
array_field = "elements"
```

The config entries are prepended ahead of the built-ins, so they shadow any
built-in descriptor with the same class name. Custom entries affect:

- Fill-ratio statistics in the `collections` report section
- `@collectionSize` OQL attribute
- `FROM ENTRIES` iteration (once the class's `kind` and fields are registered)

The superclass chain is walked automatically when matching — a descriptor for
`java.util.AbstractList` covers all subclasses that don't have their own entry.

---

## VALUES source

`VALUES (…)` embeds literal rows directly in a query. Use it to build small
lookup tables inline, or to cross-join heap results with known constants.

```sql
-- Map priority numbers to labels
SELECT x.name, p.label
FROM java.lang.Thread x
JOIN (VALUES (1, "MIN"), (5, "NORM"), (10, "MAX")) AS p(n, label)
  ON x.priority = p.n

-- Inline threshold comparison
SELECT COUNT(*) FROM INSTANCEOF java.util.AbstractList s
WHERE @usedHeapSize > (SELECT t.threshold FROM (VALUES (65536)) AS t(threshold))
```

Column names are declared in `AS alias(col1, col2, …)` and referenced as
`alias.col1` in JOIN conditions or `@col0`, `@col1`, … by position.

Every tuple must have exactly as many values as the alias declares columns (otherwise the query is
rejected), and `alias.foo` / `foo` for an undeclared column is an "unknown column" error rather than a
silent `NULL`. The same check applies to a `FROM (SELECT a, b …) t` subquery with an explicit select
list (`t.c` is an error); a `SELECT *` subquery is not checked.

---

## Worked examples

### Counting and filtering

```console
$ hprof-analyzer query heap.hprof --query "SELECT COUNT(*) FROM java.lang.String" --all
COUNT(*)
24760

$ hprof-analyzer query heap.hprof --query "SELECT COUNT(*) FROM INSTANCEOF java.lang.Object" --all
COUNT(*)
203782

$ hprof-analyzer query heap.hprof --query 'SELECT COUNT(*) FROM "java\.lang\..*"' --all
COUNT(*)
169980
```

Without `--all` (the default) only GC-reachable objects are counted; counts are
lower. Pass `--all` to include unreachable objects and match these example
outputs exactly.

`FROM OBJECTS <class>` is identical to `FROM <class>`:

```console
$ hprof-analyzer query heap.hprof --query "SELECT COUNT(*) FROM OBJECTS java.lang.String" --all
COUNT(*)
24760
```

### Single-object lookup

Use `FROM OBJECTS` with a numeric literal to inspect one specific object:

- **Hex literal** → heap address (the `@objectAddress` value):
  ```console
  $ hprof-analyzer query heap.hprof --query "SELECT @displayName, @usedHeapSize FROM OBJECTS 0x1295e2f8"
  @displayName | @usedHeapSize
  java.lang.String | 24
  ```

- **Decimal literal** → dense index (the `@objectId` value from a prior query result):
  ```console
  $ hprof-analyzer query heap.hprof --query "SELECT @objectId FROM java.lang.String LIMIT 1"
  @objectId
  42

  $ hprof-analyzer query heap.hprof --query "SELECT @displayName, @usedHeapSize FROM OBJECTS 42"
  @displayName | @usedHeapSize
  java.lang.String | 24
  ```

Zero rows are returned if the address or index does not match a live object.

### Attributes, ordering, and limits

```console
$ hprof-analyzer query heap.hprof \
    --query "SELECT @displayName, @usedHeapSize FROM java.lang.Thread ORDER BY @usedHeapSize DESC LIMIT 3"
@displayName | @usedHeapSize
java.lang.Thread | 104
java.lang.Thread | 104
java.lang.Thread | 104
(3 rows)
```

### Column aliases

```console
$ hprof-analyzer query heap.hprof \
    --query "SELECT @usedHeapSize AS bytes FROM java.lang.String LIMIT 1"
bytes
24
```

### DISTINCT

`DISTINCT` de-duplicates whole result rows (after any `UNION`, before `LIMIT`):

```console
$ hprof-analyzer query heap.hprof \
    --query "SELECT DISTINCT @displayName FROM java.lang.Thread"
@displayName
java.lang.Thread
(1 row)
```

### Aggregates

```console
$ hprof-analyzer query heap.hprof --query "SELECT MEDIAN(@usedHeapSize) FROM java.lang.String"
MEDIAN(@usedHeapSize)
24

$ hprof-analyzer query heap.hprof --query "SELECT PERCENTILE(@usedHeapSize, 95) FROM java.lang.String"
PERCENTILE(95)(@usedHeapSize)
24
```

`PERCENTILE`'s second argument is an **integer** percentile (`95`), not a
fraction (`0.95`).

### Membership with IN

```console
$ hprof-analyzer query heap.hprof \
    --query 'SELECT COUNT(*) FROM java.lang.String s WHERE s IN (SELECT @objectAddress FROM java.lang.String)'
COUNT(*)
24760
```

### UNION

```console
$ hprof-analyzer query heap.hprof \
    --query "SELECT @displayName FROM java.lang.Thread LIMIT 2 UNION SELECT @displayName FROM java.lang.String LIMIT 2"
```

---

## Visualization directives (`-- @viz`)

Prefix a query with a `-- @viz` comment line to declare how its result should be
drawn in the **report** (HTML rich charts, Markdown ASCII bars). The directive is
a stripped comment — it is not part of the OQL grammar and has no effect on the
plain `query`-subcommand table output.

```
-- @viz <kind> [label=<col>] [value=<col>] [cap=<n>] [title="<text>"] [name="<text>"]
SELECT ...
```

| Field | Meaning |
|-------|---------|
| `<kind>` | `table` (default), `histogram`, `piechart`, or `treemap` |
| `label=<col>` | column supplying slice/bar labels (defaults to first non-numeric column) |
| `value=<col>` | column supplying numeric magnitudes (defaults to first numeric column) |
| `cap=<n>` | limit the **chart** to the first `n` rows (the table still shows all) |
| `title="<text>"` | heading rendered above the chart; quote it for multiple words |
| `name="<text>"` | display name for the whole query block, replacing the auto `q{N}` label |

Column names may be attributes (`@usedHeapSize`), aliases, or positional. A
`title=`/`name=` value may be a single bare word or a `"quoted string"` for
multiple words. A malformed directive or an unchartable result falls back to a
plain table with a warning — it never hard-fails the query. Note that `name=`
applies even when the chart itself cannot be drawn (it only labels the block).

Example (as it appears in a `--query-file` or config entry):

```
-- @viz histogram title="Threads by heap" name=threads label=@displayName value=@usedHeapSize cap=10
SELECT @displayName, @usedHeapSize FROM java.lang.Thread ORDER BY @usedHeapSize DESC
```

- **HTML report:** renders a horizontal-bar chart / pie / treemap.
- **Markdown report:** renders ASCII bars (treemap degrades to a
  "chart available in the HTML report" note plus the table).

### CLI gotcha: use the `--query=` equals form for directives

`clap` treats a leading `--` in an argument value as the start of a flag, so
`--query "-- @viz …"` is **rejected**:

```console
$ hprof-analyzer query heap.hprof --query "-- @viz histogram
SELECT * FROM java.lang.String LIMIT 1"
error: unexpected argument '-- @viz histogram …' found
```

Use the attached `--query=` form (or put the directive in a `--query-file` /
config entry, where it is not a shell argument):

```console
$ hprof-analyzer query heap.hprof --query="-- @viz histogram label=@displayName value=@usedHeapSize
SELECT @displayName, @usedHeapSize FROM java.lang.Thread ORDER BY @usedHeapSize DESC LIMIT 10"
```

---

## Two execution paths: query-only vs. full report

The `query` subcommand runs a **query-only** path: it parses the dump in a few
streaming passes and answers queries directly, without building the dominator
tree, retained sizes, or the reference graph. This is fast and low-memory, but
some attributes and functions are unavailable there:

| Needs the full pipeline | query-only error |
|-------------------------|------------------|
| `@retainedHeapSize`, `AS RETAINED SET` | "…requires the full analysis pipeline…" |
| `dominators(x)`, `dominatorof(x)`, `pathToRoot(x)` | "dominator queries … require the full analysis pipeline…" |
| `@inbounds`, `@outbounds`, `path(a, b)` | reference-graph queries need the full path |
| `@dominatorClass`, `@dominatorDepth` | dominator metadata, same requirement |
| `FROM ENTRIES <ClassName>` | requires the forward reference graph |

To use those, run the **full report** command (no `query` subcommand) and pass
`--query` / `--query-file`. The report build produces the retained sizes,
dominator tree, and reference graph the query then reads:

```console
$ hprof-analyzer heap.hprof report.html \
    --query "SELECT @displayName, @retainedHeapSize FROM java.lang.Thread ORDER BY @retainedHeapSize DESC LIMIT 20"
```

---

## Query files and config

**`--query-file`** — one query per line; blank lines and `#` comments are
skipped. A `-- @viz` line attaches to the query on the following line:

```
# threads-by-retained.oql
-- @viz histogram label=@displayName value=@retainedHeapSize cap=15
SELECT @displayName, @retainedHeapSize FROM java.lang.Thread ORDER BY @retainedHeapSize DESC
SELECT COUNT(*) FROM java.lang.String
```

```console
$ hprof-analyzer heap.hprof report.html --query-file threads-by-retained.oql
```

**Config `[[query]]` entries** — a `.hprof-analyzer.toml` in the working
directory (or `$HOME/.config/hprof-analyzer/collections.toml`) is auto-discovered:

```toml
[[query]]
oql = """
-- @viz piechart label=@displayName value=@retainedHeapSize
SELECT @displayName, @retainedHeapSize FROM java.lang.Thread ORDER BY @retainedHeapSize DESC
"""

[[query]]
oql = "SELECT COUNT(*) FROM INSTANCEOF java.util.Map"
```

Point at a specific file with `--collection-config <path>`.

---

## server subcommand

```console
$ hprof-analyzer server heap.hprof [--port 7070]
```

Starts an HTTP server on `127.0.0.1` (loopback only, default port 7070) that
exposes OQL query execution and report sections as JSON/Markdown endpoints.
The server prints a startup banner listing every available endpoint.

### Endpoints

| Method | Path | Description |
|--------|------|-------------|
| GET | `/` | Welcome + endpoint catalog |
| GET | `/version` | `{"version":…,"endpoints":[…]}` |
| GET | `/status` | `{"status":"ready"\|"analyzing"\|"not_started"}` |
| POST | `/analyze` | Trigger full analysis |
| POST | `/` | Run OQL → `{"ok":true,"result":{…QueryResult…}}` |
| POST | `/query` | Alias of `POST /` |
| POST | `/stream` | Run OQL → NDJSON |
| GET | `/help` | OQL language reference JSON |
| GET | `/schema` | JSON Schema for `QueryResult` |
| GET | `/report` | Full report JSON (or `?format=md`) |
| GET | `/report/overview` | `SystemOverview` JSON (or `?format=md`) |
| GET | `/report/leaks` | `LeakSuspects` JSON (or `?format=md`) |
| GET | `/report/top` | `TopConsumers` JSON (or `?format=md`) |
| GET | `/report/threads` | `ThreadOverview` JSON (or `?format=md`) |

### Format negotiation

Append `?format=md` to any `/report/…` endpoint to receive Markdown instead of
JSON:

```console
$ curl -s 'http://127.0.0.1:7070/report?format=md'
$ curl -s 'http://127.0.0.1:7070/report/leaks?format=md'
```

### Lazy analysis

The first `GET /report/…` request automatically triggers analysis if it has not
been started yet. While analysis is running the server returns `202 Accepted`.
Use `GET /status` to poll until the status is `"ready"`, or trigger analysis
explicitly with `POST /analyze` before issuing report requests.

`POST /analyze` always returns 200 with a JSON body describing what happened:

```json
{"ok":true,"status":"started"}          // analysis kicked off now
{"ok":true,"status":"already_running"}  // already in progress
{"ok":true,"status":"already_done"}     // nothing to do
```

### Retained sizes and full-analysis queries

At startup the server runs a **query-only parse** (fast, no dominator tree).
This means `@retainedHeapSize`, `dominators()`, `dominatorof()`, `@inbounds`,
and `@outbounds` are **not available** until the full analysis has been
completed via `POST /analyze` (or an implicit trigger from a `GET /report/…`
request).

Once analysis is done the OQL engine automatically upgrades to the full
pipeline, and retained-size queries work without restarting the server.

### Limiting result rows

Append `?limit=N` to any `/report/leaks`, `/report/top`, or `/report/threads`
endpoint to cap the number of rows in the response:

```console
$ curl -s 'http://127.0.0.1:7070/report/leaks?limit=5'
$ curl -s 'http://127.0.0.1:7070/report/leaks?limit=5&format=md'
```

### OQL body format

`POST /` (and its alias `POST /query`) accept either a raw SQL string or a JSON
object in the request body:

```console
# Plain SQL string
$ curl -s http://127.0.0.1:7070/ -d 'SELECT COUNT(*) FROM java.lang.String'

# JSON body (useful for embedding queries with special characters)
$ curl -s http://127.0.0.1:7070/ \
    -H 'Content-Type: application/json' \
    -d '{"query":"SELECT COUNT(*) FROM java.lang.String","limit":10}'
```

The JSON body accepts:

| Field | Type | Description |
|-------|------|-------------|
| `query` | string | OQL query text (required) |
| `limit` | integer | Cap result rows (optional; overrides `LIMIT` clause) |

Request bodies larger than **64 KiB** are rejected with HTTP 413.

### NDJSON streaming (`POST /stream`)

`POST /stream` runs an OQL query and returns results as
[Newline-Delimited JSON](https://ndjson.org/): one JSON object per line,
flushed as rows are produced. This is useful for large result sets or
streaming to a pipeline.

```console
$ curl -s http://127.0.0.1:7070/stream \
    -d 'SELECT @objectId, @usedHeapSize FROM java.lang.String' \
    | head -5
{"@objectId":1234,"@usedHeapSize":24}
{"@objectId":1235,"@usedHeapSize":24}
...
```

### Success and error envelope

Every `POST /` and `POST /query` response is a JSON object with an `ok` field:

```json
{"ok":true,"result":{…QueryResult…}}
{"ok":false,"error":{"kind":"<kind>","message":"<reason>"}}
```

The `result` object shape is described by `GET /schema`. Errors also use this
envelope — they are **not** plain HTTP error bodies.

The `QueryResult` fields returned in `result`:

| Field | Type | Description |
|-------|------|-------------|
| `columns` | array | Column metadata: `[{"name":"…","kind":"…"}]` |
| `rows` | array | Array of rows; each row is an array of values |
| `row_count` | integer | Number of rows (may differ from `rows.length` if truncated) |
| `truncated` | bool | `true` if rows were capped by `LIMIT` or HTTP `limit` |
| `elapsed_ms` | integer | Server-side query time in milliseconds |
| `warning` | string? | Optional advisory warning (e.g. missing index, `--all` hint) |


### Error responses

All endpoints return structured JSON errors:

```json
{"ok":false,"error":{"kind":"query","message":"<reason>"}}
{"ok":false,"error":{"kind":"analysis_failed","message":"<reason>"}}
{"ok":false,"error":{"kind":"not_ready","message":"analysis not started — POST /analyze first"}}
{"ok":false,"error":{"kind":"body_too_large","message":"request body exceeds 65536 bytes"}}
```

HTTP status codes: `400` for bad queries or missing `query` field, `404` for
unknown paths, `405` for wrong method, `413` for oversized bodies, `503` if
a `/report/…` section is requested before analysis has been triggered.

### Example workflow

```console
# Start the server
$ hprof-analyzer server heap.hprof --port 7070 &

# Check current status
$ curl -s http://127.0.0.1:7070/status
{"status":"not_started"}

# Trigger full analysis
$ curl -s -X POST http://127.0.0.1:7070/analyze
{"ok":true,"status":"started"}

# Poll until ready
$ until curl -sf http://127.0.0.1:7070/status | grep -q '"ready"'; do sleep 1; done

# Full report as Markdown
$ curl -s 'http://127.0.0.1:7070/report?format=md'

# Leak suspects as JSON (top 5)
$ curl -s 'http://127.0.0.1:7070/report/leaks?limit=5' | jq .

# Run an OQL query (plain text)
$ curl -s http://127.0.0.1:7070/ -d 'SELECT @displayName FROM java.lang.Thread'

# Run a retained-size query (requires analysis to be done first)
$ curl -s http://127.0.0.1:7070/ \
    -d 'SELECT @displayName, @retainedHeapSize FROM java.lang.Thread ORDER BY @retainedHeapSize DESC LIMIT 5'

# Stream a large result set
$ curl -s http://127.0.0.1:7070/stream \
    -d 'SELECT @objectId, @usedHeapSize FROM java.lang.String' \
    | wc -l
```

---

## Eclipse MAT OQL compatibility

`hprof-analyzer`'s OQL is modelled on Eclipse MAT's OQL dialect. This section
documents what works identically, what works with known differences, and what is
not yet supported.

### Extensions beyond MAT

These features are available in `hprof-analyzer` but not in Eclipse MAT's OQL:

| Feature | Example |
|---------|---------|
| `MEDIAN(e)`, `PERCENTILE(e, n)` aggregates | `MEDIAN(@usedHeapSize)` |
| `path(a, b)` bounded forward-reachability walk | `SELECT path(root, target)` |
| `-- @viz <type> …` visualization directive | `-- @viz histogram label=class value=bytes` |
| `GROUP BY` / `HAVING` | `GROUP BY classof(x) HAVING COUNT(*) > 100` |
| Arithmetic expressions in SELECT and WHERE | `@usedHeapSize * 8 AS bits` |
| Reachable-only filter (default) / raw scan (`all=true` / `--all`) | `--all` bypasses GC-reachability; useful when a dump has many unreachable objects |
| Interactive REPL with Tab completion and history | `hprof-analyzer query heap.hprof --repl` |
| Report embedding (`--query` / `--query-file`) | fold OQL results into HTML/MD/JSON report |
| Named queries library (`/run <name>`) | `/run top-classes-by-count` |
| User-defined views (`!define`/`!undefine`) — persistent across sessions | `!define big-strings SELECT * FROM java.lang.String s WHERE s.value.length > 1000` |
| REPL result shaping (`!filter`, `!sort`, `!select`, `!pivot`, …) | `!sort -retainedHeap` then `!top 10` then `!save top.csv` |
| Topic-based help system (`!help <topic>`) | `!help views`, `!help filter`, `!help tips` |
| `@index` / `@class` attribute aliases | `@index` = `@objectId`; `@class` = `@displayName` |
| `jsonify(x [, depth])` — expand object to JSON tree | `SELECT jsonify(x) FROM INSTANCEOF java.util.HashMap x LIMIT 3` |
| `s[n]` / `s[a:b]` array subscript / slice | `SELECT s[0] FROM int[] s LIMIT 10` |
| `@category` — classifier bucket for each object's class | `WHERE @category = "framework"` |
| `@superclass` — immediate superclass name | `SELECT @superclass FROM INSTANCEOF java.lang.Thread` |
| `@collectionSize` — logical element count | `WHERE @collectionSize > 1000` |
| `@dominatorClass`¹ / `@dominatorDepth`¹ — dominator metadata | `ORDER BY @dominatorDepth DESC` |
| `pathToRoot(x)`¹ — walk idom[] upward to GC root | `SELECT pathToRoot(s) FROM … LIMIT 1` |
| `FROM ENTRIES <ClassName>`¹ — collection entry iteration (ArrayList, Vector, ArrayDeque, HashMap, LinkedHashMap, HashSet) | `SELECT index, element FROM ENTRIES java.util.ArrayList` |
| SQL LIKE wildcards (`%`, `_`) auto-translated to regex | `LIKE "%error%"` works alongside `LIKE ".*error.*"` |
| `(VALUES (…))` inline table source | `SELECT * FROM (VALUES (1, "a"), (2, "b")) AS t(n, s)` |
| `INNER JOIN` / `LEFT JOIN` against `VALUES` tables or virtual tables (`__classes__`, `__gc_roots__`, `__threads__`) | `FROM java.lang.Thread t JOIN __classes__ c ON classof(t) = c.class_name` |
| `NOT IN (subquery)` | `WHERE @objectAddress NOT IN (SELECT @objectAddress FROM Foo)` |
| `GROUP BY` over reference-path hops and `@valueArray` | `GROUP BY x.key` |

### Compatible with MAT

These constructs produce results matching MAT (modulo the reachability note below):

| Construct | Example |
|-----------|---------|
| `FROM <class>`, `FROM OBJECTS <class>` | `FROM java.lang.Thread` |
| `FROM INSTANCEOF <class>` including subclasses | `FROM INSTANCEOF java.util.Map` |
| `FROM "<regex>"` double-quoted class-name regex | `FROM "java\.util\..*"` |
| `FROM OBJECTS 0x1295e2f8` (hex = heap address) | single object by address |
| `FROM OBJECTS 42` (decimal = dense index / `@objectId`) | single object by index |
| `FROM (subquery)` semi-join | `FROM (SELECT * FROM java.lang.Thread) t` |
| `WITH <name> AS (<subquery>)` CTEs | `WITH big AS (SELECT …) SELECT … FROM big` (CTE bodies must be self-contained — CTE→CTE references and recursion are rejected; each reference runs its own copy) |
| `WHERE`, `ORDER BY`, `LIMIT`, `UNION`, `SELECT DISTINCT` | standard SQL clauses |
| `LIKE "pattern"` / `NOT LIKE` — SQL globs (`%`, `_`) and regex both accepted | `LIKE "%error%"`, `LIKE ".*error.*"` |
| `WHERE x INSTANCEOF C` | |
| `SELECT OBJECTS …` | MAT marker (no-op here) |
| `SELECT x AS RETAINED SET …` | implemented (full pipeline): every matched object (the *source*) is expanded into its dominator-retained closure. The result always has two columns, the source and `retained`, with one row per (source, retained object) pair (a source retains itself, so `[obj, obj]` is one of its rows); the SELECT list and `ORDER BY` do not shape or sort it. Aggregates with `AS RETAINED SET` are rejected |
| `<expr> AS <name>` column alias | `@usedHeapSize AS bytes` |
| `COUNT(*)`, `SUM`, `MIN`, `MAX`, `AVG` | |
| `classof(x)`, `toString(x)` (String only), `dominators(x)`, `dominatorof(x)` | |
| `@objectAddress`, `@objectId` (alias: `@index`), `@usedHeapSize`, `@retainedHeapSize`¹, `@displayName` (alias: `@class`), `@length`, `@GCRoots` | |
| Field paths: `s.fieldName`, `s.a.b` | |
| MAT-API method aliases: `getObjectAddress()`, `getUsedHeapSize()`, `getKey()`, `getValue()`, `intValue()`, `size()`, … | method → attr/field rewrite |

¹ Requires full analysis (run `hprof-analyzer heap.hprof` / `hprof-analyzer heap load heap.hprof`, or `POST /analyze` on the HTTP server).

### Differences from MAT

| Area | MAT | hprof-analyzer |
|------|-----|----------------|
| **Unreachable objects** | Discarded at index time — queries only see GC-reachable objects | `heap query` defaults to reachable-only (MAT parity). Pass `--all` / `all=true` to include unreachable objects. `heap report` and `heap analyze` default to all objects; pass `--reachable-only` to restrict. |
| **`s.count` / `s.offset` on String** | Works (pre-JDK9 layout) | "Unknown field" — use `s.value`, `s.coder`, `s.hash` (modern JDK) |
| **Integer `/0`** | Throws `ArithmeticException` | Returns `NULL` — analyzer never crashes on a bad row |
| **`toString()` on non-String** | Calls JVM `toString()` via reflection | Returns `NULL` — static analysis cannot invoke live JVM methods |
| **`get(n)` indexed access** | Works on arrays/collections | Rejected — dereference the backing field directly (e.g. `a.elementData`) |
| **`SELECT COUNT(*) FROM (subquery)`** | Returns count | Pure `COUNT(*) FROM (<subquery>)` IS supported (short-circuits to the inner row count); other aggregates over a FROM-subquery are rejected with an actionable error |
| **`LIKE` pattern syntax** | Regex only | Both SQL globs (`%`, `_`) and regex accepted; `%` auto-translates to `.*` |
| **`FROM INSTANCEOF <interface>`** | Returns implementing classes | Returns 0 rows — HPROF CLASS_DUMP records do not include implemented-interface metadata; interface assignability cannot be determined statically. Use the concrete class or a common abstract superclass instead (e.g. `FROM INSTANCEOF java.util.AbstractMap` instead of `FROM INSTANCEOF java.util.Map`). |

### Not yet supported

| Construct | Example | Notes |
|-----------|---------|-------|
| `${snapshot}.getClasses()` | `FROM ${snapshot}.getClasses()` | Iterating class objects (not heap instances) — needs a new executor path |

### Silent NULLs (not an error, but worth knowing)

One field navigation silently returns `NULL` rather than raising an error, because the necessary type information is not available at plan time:

| Case | Example | Workaround |
|------|---------|------------|
| **Two-hop collection introspection** | `x.size` on `java.util.HashSet` | `HashSet` delegates to a backing `HashMap`; a single-hop field read returns `NULL`. Use `FROM INSTANCEOF java.util.AbstractCollection` to reach classes that store size directly. |

Reference fields are not affected: `x.parent` yields the referenced object, and `toString(x.route)` / `toString(x.ctx.route)` decode the `java.lang.String` it points to (`null` for a null reference or a String whose backing array is not in the dump; a non-String target keeps the `<class> @ 0x<addr>` rendering).

### Behaviours worth knowing

| Area | Behaviour |
|------|-----------|
| `UNION` / `INTERSECT` / `EXCEPT` chains | Evaluated **left to right**; there is no SQL-style precedence of `INTERSECT` over `UNION` — parenthesise a branch to group it. |
| Trailing `LIMIT` / `ORDER BY` after the last (unparenthesised) branch | Applies to the **whole** combined result, as in standard SQL. Wrap a branch in parentheses to limit that branch alone. |
| `ORDER BY` over a `UNION` | A key is an output column (or its alias), a position, an expression over output columns, or the source expression of an output column (`ORDER BY i.qty` for `SELECT i.qty AS q`). |
| `SELECT DISTINCT` in a branch | Deduplicates that branch only, before the concatenation; a later plain `UNION` deduplicates everything before it. |
| Mixed `UNION` and `UNION ALL` | Folded left to right: each plain `UNION` deduplicates everything before it, a later `UNION ALL` keeps its rows as they are. |
| `SELECT *` (or the bare alias) with a `JOIN` | The FROM object followed by the columns of the joined sources. |
| Unknown alias / field | `SELECT z.qty FROM app.Item i` is a plan error (`z` is neither the alias nor a field of the class). An unknown field at the end of a longer path (`i.next.nope`) is `NULL`, because the type behind `next` is not known when the query is planned. |
| `GROUP BY` / `ORDER BY` / `MIN` / `MAX` on a String field | These work on the field's **object** (identity), because the query is planned before the class layout is known and a String field cannot be told from a number. Write `GROUP BY toString(i.name)`, `ORDER BY toString(i.name)`, `MIN(toString(i.name))` to work on the text. (A grouped String field used in `HAVING` text predicates is grouped by text.) |
| Field next to `@retainedHeapSize` inside a `JOIN`, a `UNION` branch or a CTE body | Supported for a single class query; inside those shapes only a late attribute on its own (`@retainedHeapSize` as a column or in a lone comparison) is. Compute the mixed value in a subquery column instead. |
| `FROM OBJECTS <n>` fields | `SELECT i.qty FROM OBJECTS 18` reads the field (the one qualifier the query uses is taken as the alias); with several different qualifiers write the alias: `FROM OBJECTS 18 i`. |
| `__classes__.retained_total` | Reserved: always `NULL` for now (a per-class sum of retained sizes would count nested objects several times). Use `SUM(@retainedHeapSize)` over the class instead. |
| Two String paths compared with each other | `i.name = i.grp` (two plain fields) compares text; a comparison that has a reference *path* on either side (`i.next.name = i.name`) compares objects: write `toString(i.next.name) = toString(i.name)`. |
| Scalar subquery | Only the constant form `(SELECT t.c FROM (VALUES (65536)) AS t(c))` is supported (it is the value); other scalar subqueries are rejected. |
| Window functions | Ties in the window `ORDER BY` are ordered by the rest of the row, so `ROW_NUMBER()` does not depend on scan order. A window key that is a String **field** orders by object identity; write `ORDER BY toString(i.name)` to order by text. |
| `AVG` of 64-bit integers | Accumulated exactly (128-bit) and divided once; `SUM` wraps like Java `long`, so near ±2^63 `AVG` can differ from `SUM / COUNT`. |
| `@retainedHeapSize` inside `IN (SELECT …)` | Not supported in the inner query; compute it in the outer query or a CTE column. |
| `IN (SELECT …)` over object references | `@objectId` / `@objectAddress` compare identity; String fields compare text (see above); other reference fields compare identity. |
| `jsonify` | Needs the object-offset table (`offsets.bin`) of a cached dump. Without it the cell says so (`[jsonify unavailable: …]` / `"@jsonify": "not expanded"`) instead of guessing; run `heap load` first, or query through the server or REPL. |
| `FROM java.lang.Object` | Matches instances of exactly that class. An array of objects is `java.lang.Object[]`, selected with `FROM java.lang.Object[]`. |
| Strings sharing one backing array | The JVM only shares an array between Strings of the same coder, so each decodes to its own text; a synthetic dump that pairs one array with two coders decodes it once, with the first owner's coder. |

### `--query-file` parse error format

When `--query-file` contains a syntax error, the error should include the
filename and 1-based line number so you can jump straight to the offending line:

```
error: --query-file 'queries.oql': parse error on line 3
  3 | SELEC COUNT(*) FROM java.lang.String
    | ^^^^^ expected SELECT
  hint: did you mean SELECT?
```

> **Note:** Line numbers in `--query-file` errors are not yet wired up. The
> current output shows the parse error text but without the filename/line
> prefix. This will be fixed in a future release.

