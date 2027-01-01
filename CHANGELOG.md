# Changelog

All notable changes to hprof-analyzer are documented here.

## [Unreleased]

### Documentation

- **OQL guide**: new sections *String fields and text* (what compares as text, what stays an object, identity vs text), *Mixing instance fields with late attributes* (field next to `@retainedHeapSize` / `@dominatorDepth`), JOIN with `WHERE` / `GROUP BY` on virtual tables, array subscripts in `WHERE` / aggregates / paths, CTE column bodies, and a *Behaviours worth knowing* table (set-operation order, trailing `LIMIT`, `AVG` vs `SUM`, `COALESCE` over references).

### Fixed

- **OQL: reference-typed fields as sort / group / MIN / MAX keys** read as the text of the object they point to (a String by its characters); `COUNT(DISTINCT ref)` keeps object identity. Reference cells from a scan name their class (`java.lang.String`, not `?`) on every path, including `UNION`, and `@name` in a window `PARTITION BY` is no longer an unknown alias.
- **OQL: a reference/String field projected next to a late predicate** — `SELECT i.name, i.next FROM C i WHERE i.name = "x"` (or any query that takes the late route) projected NULL for the reference columns; the scan now keeps the reference and the late window fills in its class.
- **OQL: `<`, `<=`, `>`, `>=`, `BETWEEN`, `NULLIF` and `i.next.name = "x"` compare a String field's text**, like `=` and `LIKE` already did, instead of comparing object identity (always false / never NULL).
- **OQL: text functions on a String field** — `UPPER(i.name)`, `i.name.length()`, `LENGTH`, `TRIM`, `SUBSTR`, `REPLACE`, `STARTSWITH`/`ENDSWITH` read the String's text instead of a constant or NULL.
- **OQL: aggregates over a CTE column** — `WITH x AS (SELECT i.qty AS q ...) SELECT COUNT(x.q), SUM(x.q) FROM x` kept the `x.` qualifier and read NULL.
- **OQL: array subscripts** — `x[0]` in a `WHERE` of an array query and `h.data[1]` through a field now resolve their base array (they were NULL / matched nothing).
- **OQL: `JOIN __classes__ / __gc_roots__ / __threads__` with `WHERE`, `GROUP BY`, aggregates and `ORDER BY` on the joined columns** — the virtual table is run as an inner query and joined as rows, so `WHERE c.instance_count > 3`, `GROUP BY c.class_name` and `COUNT(*)` see the joined row (they returned no rows). A direct `WHERE c.class_name = "x"` on `FROM __classes__` no longer compares text through a path.
- **OQL: `i.name IN (SELECT j.name ...)` over String fields compares the text**, like `=`, instead of object identity (it matched nothing).
- **OQL: a reference column passing through a subquery or CTE** (`SELECT t.n FROM (SELECT i.name AS n ...) t`) shows the object, not its dense index; `COUNT(i.next.name)` and `COALESCE(i.next.name, ...)` over a path ending in a reference field count the non-null references.
- **OQL: text functions and paths over carried columns** — `UPPER(i.name)` next to a `JOIN`, `UPPER(x.n)` / `x.nx.qty` over a CTE or subquery column that holds a String or reference field are answered by the inner scan (they were NULL); `IN (SELECT toString(j.name) ...)` against a String field compares text; `COALESCE(i.name, ...)` and `toString(i)` keep their value when another column takes the late route; `h.data[0]` through a reference field resolves its array and no longer NULLs the plain fields next to it; an object reference is no longer added up by `SUM` through a subquery.
- **OQL: `HAVING SUM(i.qty + 1) > 0`** — the argument of an aggregate in `HAVING` may be an arithmetic expression (it was a parse error).
- **OQL: more text-over-reference cases** — `@name` on a class query with an alias (it read NULL), `CONCAT(i.name, ...)`, `HAVING` / `GROUP BY` on a String field's text, `COUNT(*) FILTER (WHERE i.next.name = ...)`, `LIKE` and text functions over a path ending in a String field (`UPPER(i.next.name)`), a JOIN `ON i.name = v.k` against text, `COALESCE(i.name, ...) = "x"`, `i.name.contains(..)` / `.equals(..)`.
- **OQL: `SELECT *` / the bare alias with a JOIN** returns the object and the joined columns (it returned no rows); `JOIN __classes__` shares that path.
- **OQL: `UNION` chains** — `SELECT DISTINCT` in a later branch deduplicates that branch; `ORDER BY i.qty` over a union sorts by the output column it names.
- **OQL: windows** — `RANK() OVER (ORDER BY q)` with `q` a SELECT alias works; ties in a window `ORDER BY` are ordered by the rest of the row, so default and `--all` agree.
- **OQL: `LIKE` matches line breaks** with `%` / `_`; `AVG` over integers is exact; `HAVING SUM(i.qty + 1)` no longer panics; `x.d[0]` over an array column carried through a CTE or subquery.
- **OQL: an unknown alias or first path hop is an error** (`SELECT z.qty FROM app.Item i`) instead of silent NULLs.
- **OQL: `STARTSWITH` / `ENDSWITH` / `CONTAINS` (function and method forms) and `.equals()` on String fields; `toString(i)` in a `WHERE` next to a late column; `i.next IN (SELECT @objectAddress ...)` (a reference compares by its address); the documented constant scalar subquery `(SELECT t.c FROM (VALUES (65536)) AS t(c))`; an unknown alias inside an aggregate `FILTER` is an error.**
- **OQL: `ORDER BY -q` / `ORDER BY q + 0 DESC` over SELECT aliases** sorted nothing; the key is now computed as a hidden column (an expression over an *aggregate* alias, `ORDER BY n * -1`, is a clear error: order by the alias itself). **`FROM ENTRIES`** honours the select list, `WHERE`, `GROUP BY`/aggregates and `ORDER BY` (it returned the raw `index, element` pairs).
- **OQL: a String field compared with a computed text (`i.name = LOWER("ALPHA")`, `= CONCAT(..)`, `= COALESCE(i.grp, "x")`)**; text functions inside `IN (SELECT LOWER(j.name) ...)`, `EXISTS` and `JOIN (SELECT ...)` subqueries (they were never rewritten and read NULL); a path on the left of `IN` compares text; `RANK() OVER (ORDER BY COUNT(*) DESC)` / `PARTITION BY COUNT(*)` use the aggregate's column (every row ranked 1).
- **OQL: `SELECT i.qty FROM OBJECTS 18`** reads the field (the single qualifier the query uses is taken as the alias; it was a reference path and read NULL).
- **OQL: round 7** — a warm cache no longer answers `SELECT @objectAddress FROM HashMap h ORDER BY h.size LIMIT 10` in input order (an `ORDER BY` key that is not selected is a scan need); `COALESCE(i.name, "x") = "alpha"` (COALESCE on the left), `UPPER(COALESCE(..))`; text functions in a JOIN `ON`; `AVG` / `SUM` only count numeric values (an object reference no longer counts in the divisor; `SUM` of a carried text column is NULL, not 0.0); a SELECT alias with a field's name (`SELECT i.qty AS name, UPPER(i.name)`) no longer hides the field.
- **OQL: round 8** — `@dominatorDepth` / `@dominatorClass` inside an expression (`i.@dominatorDepth + 1`, `CASE WHEN ...`, `SUM(...)`) and a late attribute alone in an aggregate `FILTER` (`COUNT(*) FILTER (WHERE i.@retainedHeapSize > 0)` counted nothing) are read as inner-scan columns; `HAVING COUNT(*) > 0 AND i.name = "x"` keeps its groups; `i.name = i.grp` compares the text of two String fields.
- **OQL: a plain field combined with `@retainedHeapSize` (or `@dominatorDepth`, `@dominatorClass`) in one term**, and array subscripts under an aggregate or `GROUP BY`: `WHERE i.qty < i.@retainedHeapSize`, `NOT (field AND retained)`, `field OR retained`, `i.qty + i.@retainedHeapSize`, `ORDER BY retained - field`, `HAVING SUM(field + retained)`, `SUM(x[0])`, `GROUP BY x[0]`. The query is answered over a column-per-attribute inner scan, which every engine evaluates correctly.

## [0.4.1] — 2026-12-31

### Added

- **Testing: OQL oracle suite** — `tests/oql_oracles.rs` generates ~1k seeded queries per synthetic dump (projection, 3-valued `WHERE`, expressions, `ORDER BY`/`LIMIT`/`OFFSET`, aggregates with `FILTER`/`DISTINCT`, `GROUP BY`/`HAVING`, windows, set operations, CTE / subqueries / `JOIN (VALUES)`, 0-3 hop paths, text) and judges them without hand-written expectations: five-strategy differential (many `--query` flags per process, batches bisected on failure), ternary-logic partitioning, NoREC, aggregate decomposition, pagination, predicate / set algebra, window stability, projection / subquery / CTE rewrites, batch invariance, shuffled heap order, reachability accounting, and absolute ground truth computed from the JSON spec by a small SQL-semantics evaluator. `tests/oql_sqlite_diff.rs` runs the same generated queries against an SQLite table built from the spec, `tests/oql_exportdb_diff.rs` compares OQL with hand-translated SQL on the `heap export-db` output. Known failures are baselined in `tests/fixtures/oql_*_known.txt` (the tests fail on a new failure and when a baselined one starts passing). See `docs/OQL-TESTING.md`.
- **`heap report --cache`: report and OQL from one parse** — every `query`, REPL, `query --server`, MCP `query` and `heap query` parsed the whole dump (pass 1 + pass 2 + reachability walk) before answering, every time, on top of the parse the report needed: 353 s for `SELECT COUNT(*) FROM java.lang.String` on the 34 GB reference dump. `heap report --cache` / `heap load --cache` (or `HPROF_QUERY_CACHE=1`, e.g. for the MCP server) now also persist the per-object `kind` and `class_ids` tables as two extra entries of `arrays.bin` (about 0.4 MB per million objects, no extra pass on a fresh analysis; an existing cache gets them with one extra pass 1; cache format `VERSION` 38, so older caches are rebuilt). `query` and MCP `query` then start from the disk cache when it is valid (dump size/mtime/header and `VERSION` match) and fall back to the full parse otherwise, saying why on stderr. From the cache: class-metadata queries read nothing from the dump, `@retainedHeapSize` queries use the cached retained sizes instead of building dominators, and field queries (`SELECT ... FROM <class> WHERE ...`, plain `.hprof`) seek to just the instances of the matching classes. `heap report --query/--query-file` runs queries after the report from the cache the same run wrote (implies `--cache`). In the default reachable-only mode, aggregates with a `WHERE`/`GROUP BY` over instance fields now skip unreachable objects when served from the cache, as `COUNT(*)` by class already did (the full parse counted them regardless). Trade-offs, query shapes and troubleshooting: `docs/QUERY-CACHE.md`; the `query --help` performance note no longer claims "no indexes".
- **Query cache: `toString(...)`, N-hop reference paths and `@retainedHeapSize` next to field reads are served without a dump parse** — on a query-ready cache (`heap report --cache`) these shapes used to parse the whole dump (33 s cached = uncached for `SELECT toString(s.value), s.@retainedHeapSize FROM java.lang.String s WHERE s.@retainedHeapSize > 100000` on a 5 GB dump). The warm path now reads only the FROM-class instances by seek, then seeks hop by hop to just the objects each reference path reaches (targets resolved through the cached address index), fetches the `value` arrays of the Strings `toString` renders by seek, and takes `@retainedHeapSize` from the cached retained sizes; the late stage is the one the scan feeds, so rows and order are identical (parity tests in `tests/query_cache_late.rs`: null links, shared Strings and arrays, Latin-1/UTF-16/empty Strings, cycles, unreachable objects, UNION). The scan stays the plan when the FROM class covers more than a quarter of the objects, a hop frontier exceeds the seek budget, a path is unscoped or reads arrays (`@length`, `@objectAddress`), or a `toString` lands on an array no String owns. Query shapes: `docs/QUERY-CACHE.md`.
- **OQL: `<text or number> IN (SELECT ...)`** — `toString(n.key) IN (SELECT toString(s.name) FROM ...)` and `n.count IN (SELECT t.weight FROM ...)` now work (and `NOT IN`, and nesting). The inner query runs first; its distinct non-NULL values become a literal list in the outer `WHERE` (up to 5,000 values, then a clear error pointing at `@objectId IN (SELECT @objectId ...)`). A truncated inner result marks the outer one truncated.
- **OQL: a trailing `;` is accepted** — `SELECT ... FROM ...;` no longer fails to tokenize.
- **OQL: scoped reference-path capture** — a path's edges are recorded only from the objects it walks: the first hop from instances of the query's FROM class, each further hop in one extra dump read restricted to the objects the previous hop reached. On a dump with hundreds of millions of `HashMap$Node`/`String` objects the edge table stays proportional to the queried paths instead of flooding with every `key`/`value` field. `FROM ENTRIES`, `@fillRatio`, FROM-subquery and `FROM OBJECTS` queries keep the previous capture; `HPROF_UNSCOPED_REFWALK=1` forces it for A/B comparison.
- **Report: where to send a wrong signal** — the Memory Triage list (HTML and Markdown) ends with "Signal wrong or missing? Open an issue, ideally with a dump you redact first (in the browser, Redact mode, or `hprof-analyzer redact`)", linking the issue tracker and the web tool.
- **Triage names the thread that threw the OutOfMemoryError (`oom-thrower`, critical)** — when a thread's stack starts with `OutOfMemoryError.<init>`, the report says so first and names the allocation that failed and its callers down to the first application frame: "Thread `HTTP-Dispatcher` was throwing the `OutOfMemoryError` …: the allocation that failed is in `java.lang.AbstractStringBuilder.<init> (…)`, called from `java.lang.StringBuilder.<init>` ← `java.math.BigDecimal.toPlainString (BigDecimal.java:3445)` ← `ParseBomb.parse (ParseBomb.java:92)`". This is often the only evidence: a failed allocation is never in the heap (a 1E999999999 `toPlainString` leaves a 4 MB dump behind, which used to lead with a GC-waste warning). It leads as critical only when every other signal is informational; when another warning-or-above signal already explains the heap (a memo cache, a thread-local pool, a class-loader leak), the failed allocation is just the last straw and the signal is informational, right after that one.
- **One array dominating the heap is a warning (`dominant-primitive-array`)** — a primitive array that is at least half of the reachable heap is named with its share, holder and, when a thread holds it as a stack local, the frame ("One `byte[]` of 47.7 MB (50,000,001 elements) is 92.1% of the reachable heap, held by `java.lang.StringBuilder#value`, a stack local of thread `HTTP-Dispatcher` in `java.util.Arrays.copyOfRange (…)`"), with advice to bound the input. The info-level "Humongous Primitive Array" note stays for large arrays below that share.
- **Web tool: open a heap dump from a link** — `index.html?dump=<url>` fetches the dump (`.hprof`, `.hprof.gz`, `.hprof.zip`; relative to the page, or another origin with CORS) and starts Full Analysis without a click, ending on the full interactive report. `&mode=analysis` or `&mode=shell` pick the other modes. A missing file or an unknown mode is reported on the upload screen.
- **Empty collections state their cost** — the Empty-Collection Cemetery signal now says how much of the heap the empty wrappers take ("using 17.6 MB (25.6% of the heap) in the empty wrapper objects alone") and is a warning from 15% of the heap (and 8 MB) instead of always info. New `collections_by_size.empty_shallow` field in the JSON report.
- **Boxed numbers and tiny objects surface at demo scale** — Boxed-Primitive Bloat states its heap share and is a warning from 15% of the heap (and 8 MB). Fixed per-Object Header Overhead also fires when headers are an anomalous share of the heap (≥ 45%, i.e. average objects under ~27 B, and ≥ 16 MB), not only above 1 GiB; normal heaps (20–30% headers) stay silent.
- **`heap report --find-duplicates` and `heap load --find-duplicates`** — the duplicate-String / primitive-array analysis was only reachable from the top-level command. A report cached without it is discarded and the dump re-analyzed instead of silently serving "no duplicates".
- **Real hash collisions are detected (`hash-collision-treeified`)** — since Java 8 a `HashMap`/`ConcurrentHashMap` bin turns into a tree of `TreeNode`s once 8 or more keys share a bucket, so TreeNodes on the heap are direct evidence of colliding keys. The new warning names the key class (from `TreeNode.key`), the largest affected map with its holder and bucket usage, and the extra cost against plain nodes (node sizes read from the dump): "250,000 keys of `HashCollisions$GridCell` share 512 of 524,288 buckets (~488 per used bucket, 512 tree bins) in a `java.util.HashMap` held by a static field of `HashCollisions` … 13.4 MB, 5.7 MB more than plain 32 B `HashMap$Node`s … Fix `HashCollisions$GridCell.hashCode()`" (the 131,072 "Aa"/"BB" String keys in one bucket get "`java.lang.String` hash codes are fixed by the JDK, so the key values are crafted or highly regular … bound or validate untrusted keys" instead). Computed in the existing field-decode scan (no extra pass; bounded state: one record per table with tree bins, capped, and a key-class tally). New `collections.treeified_bins` field in the JSON report.
- **`detect-secrets` reports personal data as a separate group** — e-mail addresses (real TLD shape; not `@Override`, `git@github.com`, `noreply@`, `icon@2x.png`, `Object@1a2b3c`), IBANs (ISO 13616 country length + mod-97 checksum, with or without spaces; 45 countries) and payment-card numbers without separators (13-19 digits, Luhn plus a known issuer prefix: Visa, Mastercard, Amex, Discover, JCB, Diners, UnionPay; not part of a longer digit run). The existing separated-card rule now belongs to the same group. Human output has a "Personal data" section next to "Credentials", TSV gets a fourth `GROUP` column (`credentials` / `personal-data`), the new `--format json` carries per-category counts and the group of every finding, and `--no-personal-data` reports credentials only. The holder is shown (`SecretsShop$Customer.email`); values are masked by default (e-mail: first character and domain, card: last four digits). SecretsShop (150,000 customers): 150,000 e-mails, 150,000 IBANs, 150,000 cards, each attributed to `Customer.email` / `.iban` / `.card` (and the cached order-row maps); lean-redacted: none.
- **`detect-secrets` reports personal data as a separate group** — e-mail addresses (real TLD shape; not `@Override`, `git@github.com`, `noreply@`, `icon@2x.png`, `Object@1a2b3c`), IBANs (ISO 13616 country length + mod-97 checksum, with or without spaces; 45 countries) and payment-card numbers without separators (13-19 digits, Luhn plus a known issuer prefix: Visa, Mastercard, Amex, Discover, JCB, Diners, UnionPay; not part of a longer digit run). The existing separated-card rule now belongs to the same group. Human output has a "Personal data" section next to "Credentials", TSV gets a fourth `GROUP` column (`credentials` / `personal-data`), the new `--format json` carries per-category counts and the group of every finding, and `--no-personal-data` reports credentials only. The holder is shown (`SecretsShop$Customer.email`); values are masked by default (e-mail: first character and domain, card: last four digits). SecretsShop (150,000 customers): 150,000 e-mails, 150,000 IBANs, 150,000 cards, each attributed to `Customer.email` / `.iban` / `.card` (and the cached order-row maps). The symbol table is scanned too, so an address used as a source literal is found there. Lean-redacted dump: only that symbol-table literal remains; `redact --complete` removes it.

### Fixed

- OQL: a scan-evaluated expression that is NULL (`NULLIF(COALESCE(x.f, 6), 3)` for `f = 3`) is kept as NULL instead of being re-evaluated late on missing fields; a chain mixing `UNION` and `UNION ALL` is folded left to right (`A UNION ALL B UNION C` dedups, `A UNION B UNION ALL C` keeps the last branch's duplicates); `COUNT(v.tag)` / `SUM(v.k)` / `MAX(v.tag)` over a `JOIN (VALUES ...)` column no longer read NULL.
- OQL: `x.f INSTANCEOF C` (a path or field on the left) is a parse error instead of silently testing the row itself; aggregates / `GROUP BY` over a `JOIN` with `__classes__` / `__gc_roots__` / `__threads__` are a plan error instead of returning no rows.
- OQL: `WHERE NOT (A OR <constant comparison>)` / `NOT (field AND <constant>)` next to a late column returned no rows; a late `GROUP BY` with a path key and a constant key (`GROUP BY COALESCE(x.next.q, -2), COALESCE(3, 14)`) repeated the first key in the second column.
- OQL: `WHERE NOT (<plain field comparison>)` returned no rows when the query also carried a late column (`toString(x.f)`, a path, a window, ...): the late phase passed the scan-applied comparison through as TRUE and then negated it. Also fixes the wrong set-operation / window / aggregate results that had such a `NOT` in a branch.
- OQL: `INTERSECT` / `EXCEPT` branches now get the same path/field lowering as `UNION` branches (`A INTERSECT B` with a `path < field` comparison in the second branch returned nothing); `JOIN __classes__ ON classof(i) = c.class_name` (a non-field heap-side join key) returns its rows on the scan path.
- OQL: aggregate and expression semantics. `SUM`/`AVG` over no rows or only NULL inputs (also per group and in the late stage) are NULL, not 0; `SUM(CASE WHEN x.f < x.next.f ...)` and `ORDER BY x.next.f` / `ORDER BY` a path expression no longer lose the plain-field operand or the sort key; `x IN (SELECT @objectAddress ...)` works for the bare alias, and subquery bodies (IN / EXISTS / FROM / JOIN) get the same path-plus-field lowering as the outer query; `GROUP BY` / `PARTITION BY` treat `-0.0` and `0.0` as one key; a negative `substring` length is NULL on every path; `CAST(<huge float> AS INT)` is NULL; integer overflow wrapping is documented (`docs/OQL.md`).
- OQL: clearer errors instead of silent NULLs. A `VALUES` tuple with the wrong arity, `v.foo` / `t.foo` on an undeclared VALUES or subquery column, a wrong-type constant for a string function (`upper(5)`, `substring(s, "a")`), a negative `LAG`/`LEAD` offset, and a window key that is not a selected column under `SELECT DISTINCT` / `SELECT *` are now reported. `FROM OBJECTS OF CLASS` (instanceof) and `AS RETAINED SET` (two-column source/retained rows) are documented as implemented.
- OQL: the query cache and the scan now agree. A plan with a late stage (`@superclass`, `@category`, `@collectionSize`, `path(a, b)`, `@inbounds` in `WHERE`) is no longer answered by the cached resident walk (NULL, or a bogus "requires the full analysis pipeline" error): it takes the scan; `toHex(i.field)` reads its field on the cached path; the cached walk visits objects in file order like the scan, so unordered `LIMIT n`, tie winners and row order are identical; `truncated` is set whenever `LIMIT` cut rows (also `--all` and cached `ORDER BY ... LIMIT`); `a.data[1]` / `a.data[1:3]` answer on a plain dump too (the scan captures the offsets it needs) instead of NULL; `FROM __classes__` reports real `instance_count` / `shallow_total`; `@dominatorDepth` of an unreachable object is NULL (as in `heap export-db`).
- OQL: predicate contexts and subqueries. `HAVING` now takes `EXISTS` / `NOT EXISTS` / `IN` / `NOT IN (SELECT ...)` and compares a text alias (`HAVING c = "x"` over `toString(..)`, `classof(..)`, `UPPER(..)`); a path compared with a field (`WHERE i.next.qty > i.qty`) and `FILTER (WHERE i.next.qty > 0)` (also with `GROUP BY`) match; `IN` / `NOT IN` / `EXISTS` see a `WITH` CTE, and `NOT IN (SELECT ..)` follows SQL three-valued logic when the set holds NULL; `FROM (SELECT * ..) t` reads its fields and `JOIN (SELECT ..) AS t` joins instead of returning nothing; `SELECT DISTINCT` on the first `UNION ALL` branch no longer dedups the whole union and non-head `UNION` / `INTERSECT` / `EXCEPT` branches may read `VALUES`, a subquery or a CTE; `x INSTANCEOF C OR v.col = ..` over a `JOIN (VALUES ..)`, unqualified `toString(name)` and a `CASE` GROUP BY key next to a `toString` aggregate work.
- OQL: window functions and `ORDER BY` now find the keys they need. `ROW_NUMBER()` / `RANK()` / `DENSE_RANK()` / `LAG` / `LEAD ... OVER (PARTITION BY ... ORDER BY ...)` whose keys were plain fields (`i.price`), alias-qualified columns, `@objectId DESC` or expressions that are not output columns ranked every row as a tie (RANK() = 1 everywhere, ROW_NUMBER() in scan order, LAG/LEAD NULL), ASC and DESC gave the same result, the window columns were all NULL when the query ran in a batch with a retained-size query, and in the default reachable-only mode a window was computed after `LIMIT` (so `ORDER BY price DESC LIMIT 2` numbered the two surviving rows 1, 2 instead of their rank in the whole result). Every window key (and `LAG`/`LEAD` argument) that is not already a SELECT alias is now carried as a hidden trailing column of the heap scan, so scan, cache, `--all` and the retained-size pipeline all see it, and windows are applied before `LIMIT`. `ORDER BY i.qty` no longer binds to a SELECT alias that happens to be called `qty` (`SELECT i.price AS qty ... ORDER BY i.qty`); a bare `ORDER BY qty` still means the alias. `ORDER BY 2 DESC` (a 1-based column position) now sorts, for plain queries and UNIONs.
- OQL: `UNION` ordering. An `ORDER BY` after the last branch orders the whole result and may be an expression (`ORDER BY -q`) or a column position; it used to be silently ignored unless it named an output column. A branch's own `ORDER BY ... LIMIT` in `(SELECT ... ORDER BY q DESC LIMIT 1) UNION ALL (...)` is no longer re-applied to the merged result, which swapped the branches.
- OQL: `JOIN (VALUES ...)` and expressions around aggregates. `... AS v(qty,tag) ON i.qty = v.qty` and `SELECT i.qty AS qty, v.tag ...` returned no rows when a VALUES column or a SELECT alias had the same name as a field of the FROM class; `COUNT(*)` / `GROUP BY v.tag` / `SUM(...)` over such a join ignored the join; a `WHERE` mixing both sides in an `OR`, and `WHERE i INSTANCEOF C` next to a join, returned nothing or an error. `SELECT CAST(COUNT(*) AS FLOAT) AS n FROM C` (an expression wrapping an aggregate) returned one NULL row per object instead of one row: such a query is now evaluated as the aggregate (plain, grouped, or with `HAVING`) followed by the expression over its result. `FROM (VALUES ...)` batched with a retained-size query returned garbage rows. An aggregate-only inner subquery (`SELECT t.n FROM (SELECT COUNT(*) AS n FROM C) t`) panicked in the default reachable-only mode.
- OQL: `GROUP BY` queries (with `HAVING`, several aggregates, `SUM`/`MIN`/`MAX`/
  `AVG`/`COUNT(DISTINCT)` of fields, `ORDER BY`/`LIMIT`), and pure aggregates
  over instance fields (`SUM(s.size)`, `COUNT(DISTINCT ...)`, `FILTER`), counted
  unreachable objects when the dump was scanned (no cache, `--all` off): on
  `dump_4_philosophers`, `GROUP BY h.size` over `java.util.HashMap` gave 36
  groups (362 maps) where the cache and `COUNT(*)` gave 35 (361). The scan now
  keeps a compact per-object log (source index, group id, argument values) and
  re-aggregates over the GC-reachable objects once reachability is known, in
  every scan entry point (CLI, escalated batches, report queries). `--all` is
  unchanged.
- OQL: `GROUP BY b.@length` (and `SELECT b.@length, b.@retainedHeapSize`) on an
  array class returned one group with a NULL key once the query was escalated
  by `@retainedHeapSize`; the array header is not available in the late phase.
  The length is now captured per array during the scan.
- OQL: window functions whose `ORDER BY` / `PARTITION BY` key is not an output
  column (`RANK() OVER (PARTITION BY @name ORDER BY @objectId) ... , @name`)
  came out as all-ties (RANK 1 everywhere, LAG/LEAD NULL) from the query cache
  and from reachable-only runs of late-stage queries, because the deferred
  window pass was repeated over the finished rows, which only know the output
  columns. Late-stage results are no longer re-ranked, and deferred windows of a
  batch that escalates are now filled in.
- OQL: a pure aggregate such as `COUNT(*) … WHERE true` counted unreachable
  objects when the query ran through the escalated pipeline (MCP `query`, or a
  batch with a retained-size sibling), so it disagreed with the same query run
  alone. It now counts only GC-reachable objects.
- OQL: `SELECT s.field FROM <Class>` without an alias returned NULL for every
  row. It is now an error that names the missing alias.

- **OQL: `JOIN (VALUES ...) ON x.f = v.k` matched nothing when `x.f` was selected under an alias** (`SELECT i.qty AS q, v.tag ...`); `LIMIT n OFFSET m` over a `UNION`/`UNION ALL` limited before skipping (`LIMIT 4 OFFSET 1` returned 3 rows, a plain `UNION` could return none); `... OFFSET m LIMIT n` silently dropped the LIMIT; `ORDER BY <window alias>` over a CTE was not sorted (the key was read before the window was computed).
- **OQL: an aggregate `FILTER (WHERE toString(x.field) ...)` returned wrong counts/nulls** (the text of a referenced object is not available while the aggregate folds); it is now rejected with an explanation instead of answering wrongly.
- **OQL: aggregates, `FILTER` and `GROUP BY` over plain fields next to decoded text read `null`/`0`** (`SELECT toString(l.name), MAX(l.value) … GROUP BY toString(l.name)`, `COUNT(n.next)`, `SUM(x.value) FILTER (WHERE …)`). The scan now captures those field values (and `FILTER` conditions) for the late phase, which runs them on the general late aggregator; `FILTER` was previously ignored there.
- **OQL: window functions ordered/partitioned by decoded text or an expression were not applied** (`ROW_NUMBER() OVER (ORDER BY toString(n.label))`, `LAG(toString(n.name), 1, "x")`, `OVER (ORDER BY LENGTH(toString(…)))`), inside CTEs/subqueries too, and `ORDER BY rn` on a window column now sorts by the computed rank.
- **OQL: `JOIN (VALUES …) ON toString(x.f) = v.col` matched nothing**, qualified join columns (`v.tag`) read `null` when they collided with an output alias, and `x.qty * COALESCE(v.w, 0)` was `null`. Joins over a `FROM (subquery)`/CTE no longer run twice.
- **OQL: a CTE or subquery written as `(A) UNION ALL (B)` ran only its first branch**; `LIMIT … OFFSET` over a CTE/subquery skipped the offset twice; `SELECT DISTINCT … LIMIT n OFFSET m` returned too few rows; `ORDER BY LENGTH(t)` on an `INTERSECT`/`EXCEPT` result was ignored.
- **OQL: `path_predicate AND NOT (l.next IS NULL)` returned no rows** (a plain-field `OR`/`NOT` group next to a multi-hop path is now evaluated in the late phase with it).
- **OQL: `GROUP BY` without `ORDER BY` returned its groups in a different order on every run**; groups are now emitted in key order.
- **OQL: a plain field mixed with a multi-hop path under `OR` / `NOT` / `CASE` matched every row** — `WHERE n.count = 99 OR n.next.next IS NULL` and `CASE WHEN n.next.next IS NULL ...` ignored the field (the late phase that resolves paths has no instance data). Field leaves in such predicates are now read from the value captured at scan time, and the edges of paths inside CASE conditions are captured (they never were, so those conditions always saw NULL).
- **OQL: `ORDER BY` a column that is not selected was silently ignored next to decoded text** — `SELECT toString(n.label) FROM Node n ORDER BY n.count DESC LIMIT 2` returned scan order. Hidden sort keys (plain fields and decoded text) are now honoured.
- **OQL: `ORDER BY toString(x)` did nothing when the SELECT item had an alias.**
- **OQL: arithmetic over a field next to decoded text read `null`** (`SELECT toString(n.label), n.count * 2`).
- **OQL: `toString(x.value)` printed `byte[] @ 0x...`**, `classof(path).@name` failed to tokenize and ignored its path, and a path ending in `@retainedHeapSize` returned `null`.
- **OQL: an explicit `--refwalk-edge-cap` overflow was silent** — the result is now flagged truncated with a note naming the flag.
- **Triage no longer contradicts itself on SubList chains** — "Deep Retention Chain" (advice: switch to an array-backed `ArrayList`) is dropped when "SubList View Retaining Backing Array" explains the chain.
- **Zero-filled arrays get the right advice** — "Constant-Value Arrays" told zero-filled buffers (allocated, never written) to share a `static final` constant; they are now called zero-filled with advice to allocate when the data arrives. Arrays of another constant keep the old advice.
- **Collection backing arrays are not counted twice** — "Sparse Object Arrays" stays silent when "Over-Capacity Collections" reports the same bytes (a map's 16-slot table with one entry is both), instead of advising a `HashMap` for a `HashMap`'s own table.
- **Empty-Collection Cemetery drops the sentinel aside** — the clause about JDK/Scala singleton sentinels (`scala.Nil$`, `Collections.emptyList()`) appears only when they are at least 1% of the empty collections.
- **Static-Field Anchor named the wrong class** — when a transient `Thread` dominated a static-held collection (a dump taken while the collection was growing, or a thread holding a static-field object), the signal said "`java.lang.Thread` is anchored via static field `SwissCheese.CATALOG`". It now names the object the field holds (`java.util.ArrayList`); the leak suspect carries it as the new `owner_static_target_class` field, and the signal states that object's own retained size (`owner_static_target_retained`), not the suspect's — a class-loader suspect lent a 4.3 MB list its whole 4.4 MB.
- **GC Waste no longer warns about a few MB of garbage** — below 32 MB of unreachable objects the signal is informational (a 4 MB dump with 3.9 MB not yet collected led its triage with a warning).
- **Mock online analyzer: field names ran into the values** — on the reveal page of `docs/mock-hprof-upload/`, long holder names such as `SecretsShop$Session.bearerToken` overflowed the fixed 160 px column and were drawn on top of the masked secret. The column now grows up to 280 px and long names wrap.
- **Map-entry triage called keys "values"** — "The map entries predominantly hold `X` as values" also fired when `X` was the map's key (a memo cache keyed by a record showed its key class). The dominator data can't tell key from value, so the text now says the entries keep `X` alive "as key or value".
- **Memory Triage was empty on healthy dumps** — when every signal was informational, the HTML and Markdown reports collapsed all of them into "N more signals" and the visible list stayed empty. The first signal (the headline) is now always shown.
- **Browser build failed to compile** — the in-browser (wasm) analyzer didn't build after the secrets scan learned to resolve map-key labels across batches.
- **OQL: `SELECT s.value` on a String printed a bare reference** — `SELECT s.value FROM java.lang.String s` shows `?@178` (a reference to the backing `byte[]`/`char[]`), which looks like a bug. Results of a query that projects a String's `value` field now carry a note pointing to `toString(s)`, and the docs say so.
- **`update`: release description was install boilerplate** — the summary line and the changelog shown by `update`/`update --check` started with the release body's "Install" section ("(Or download a prebuilt binary from the assets below.)"). They now show the changelog entry of the release (first bullet as the one-line summary), or nothing when the body has no notes.
- **OQL: `INSTANCEOF <interface>` matched nothing without saying why** — `SELECT COUNT(*) FROM INSTANCEOF java.lang.CharSequence`, `WHERE s INSTANCEOF java.io.Serializable`, `INSTANCEOF java.util.Map` and friends return 0 (superclasses such as `AbstractMap`/`Object` work) because HPROF `CLASS_DUMP` records only the superclass, never the implemented interfaces — so there is nothing to map them from (Eclipse MAT has the same limitation). An empty (or all-zero aggregate) result whose `INSTANCEOF` target exists in the dump but has no subclass now carries a note ("HPROF dumps record only superclasses … use `FROM <ConcreteClass>`, an abstract base class or a name regex") in the CLI, MCP, `mcp --http-port` and `query --server` results; the OQL docs state the limitation and no longer use `INSTANCEOF java.util.List` as an example.
- **CLI: `heap query` on a class that is not in the dump printed an empty table and exited 0** — MCP and HTTP already answered `class X not present in dump`. `heap query` (text and `--json`, also for `SELECT COUNT(*)`) now prints that error on stderr and exits 1; it also exits 1 for any other result-level error.
- **HTTP: invalid OQL is a clean 400, not "internal error"** — `POST /query` on the `mcp --http-port` server answered a malformed query with HTTP 500 and `"internal error: OQL: Error: …"` carrying the terminal (ariadne) rendering with box-drawing characters. Parse and plan errors are now `400 {"ok":false,"error":{"kind":"parse"|"plan","message":…,"line":…,"column":…,"hint":…,"errors":[…]}}` in plain text (`/plan` and `/explain` too, and the MCP `invalid_params` message); the CLI/REPL keep the caret rendering.
- **OQL: `truncated` was wrong at the LIMIT boundary** — `heap query --json` (and the MCP/HTTP server paths that share it) reported `truncated: true` for `LIMIT 0` (nothing was requested, so nothing is cut), and the early-stopping scan flagged `truncated: true` when a `LIMIT n` query had exactly `n` rows available (`--all`, 29 threads: `LIMIT 29` said truncated, `LIMIT 28` correctly did too). The scan now stops only after it has seen and refused an `(n+1)`th match, so `truncated` means "a row was actually cut"; `LIMIT 0` is never truncated.
- **OQL: `GROUP BY <select alias>` silently grouped by null** — `SELECT s.coder AS c, COUNT(*) FROM java.lang.String s GROUP BY c` returned one row `null, 24760` on the philosophers fixture, while `GROUP BY s.coder` returned `0, 24688` / `1, 72`; the same for `@usedHeapSize AS c … GROUP BY c` and `@displayName AS cn … GROUP BY cn`. The alias was read as a field lookup (always null). A GROUP BY name that is a SELECT alias now means that column's expression (the alias wins over a same-named field, as in SQL/MAT); grouping by the alias of an aggregate is a plan error instead of a null group. Documented in `docs/OQL.md` and the MCP OQL docs.
- **OQL: String fields read through a reference** (the 0.4.0 known limit) — `h.route` on an object reference was always `null`, and `toString(h.route)` / `toString(h.ctx.route)` ignored the field path and returned the holder object. A reference field now yields the referenced object, and `toString(<path>)` decodes the String it points to (null reference or missing backing array: `null`; non-String target: the usual object rendering).
- **UTF-16 Strings from JDK 9+ dumps decoded as garbage** — a `byte[]` with `coder` 1 holds raw VM memory, i.e. little-endian UTF-16 on x86-64/AArch64, but was read big-endian (`日本x` came out as `栀⼠愀`-style text). Affects `toString`, thread names, system properties and duplicate-string samples. JDK 8 `char[]` Strings (big-endian in HPROF) are unchanged.
- **OQL: String fields read null in large dumps** — the scan-time String capture kept only the first 500,000 Strings in heap order and silently dropped the rest (still reporting `truncated: false`), so String fields of objects late in a real dump (millions of Strings) read `null`. When the capture overflows, the Strings that the query's reference paths point at are now captured in a second scan (bounded by the edge cap). The capture also matched any class with a `value` reference field (StringBuilder, AtomicReference, ...), wasting the budget and warning about conflicting coders; it now captures `java.lang.String` only.
- **OQL: primitive fields null next to `toString()` or a reference path** — such queries are finished in the late phase, which has no instance data, so `h.threadId` next to `toString(h.route)` came out `null`. The scan now keeps each carried object's primitive SELECT fields for the late projection.
- **Thread locals listed once** — an object rooted in several stack frames appeared once per frame in a thread's local objects (and in the Markdown/HTML thread tables as "×2"), and the duplicates crowded distinct locals out of the per-thread cap of 20.
- **Big Drop no longer names a non-dominant child** — instead of "its largest child is `Product` (0% of its retained heap)", a node that fans out into many small children is described as such.
- **Diffuse headline retainer is no longer a warning** — "Largest retainer … is below the 50% dominance floor, so retention is not concentrated" was reported as a warning (and the biggest-objects fallback likewise), so every healthy heap opened with a warning-level headline (e.g. `threadlocal-pool-fixed`, `jcmd-dump`). Both are now info; a dominant culprit is still critical, a static-held cache is still a warning.
- **Shutdown Hook Accumulation counts hook threads, not hook-named classes** — the rule summed every histogram class whose name contains `ShutdownHook` (application hook classes and their lambdas counted the same hooks again) and compared all `Thread` instances against the floor, live JVM threads included. It now counts `Thread` instances beyond the live (thread-dump) threads: `shutdown-hooks` reports "14,554 unstarted `java.lang.Thread` instances (… 4 live)".
- **Component Retention Imbalance only compares application loaders** — JDK classes (`byte[]`, `HashMap`, …) belong to `<boot>`, so `<boot>` held 99.5% of every heap and the rule fired on single-app dumps ("next largest `jdk/internal/loader/ClassLoaders$AppClassLoader` 0.4%"; 18 single-app talk-demo dumps). `<boot>`, JDK/platform loaders, `sun/misc/Launcher$*` and the source-launcher `MemoryClassLoader` are excluded; the rule needs two or more application loaders, the top one at ≥ 60% of theirs and ≥ 15% of the whole heap, and the runner-up at ≥ 2% of the whole heap (an incidental tiny second loader is not a peer). It is silent on all single-app demo dumps.
- **Static-field owner names the real class and field** — the owner of a leaking container was picked from every edge of every `Class` object in hash-map order, so a class mirror's holder won ("held by static field `sun.launcher.LauncherHelper`" for `StaticSeenSet`), and the field name was never recorded unless `--ref-paths` was on ("held by static field in `SwissCheese`"). Static-field edges are now recorded in file order with their names during the forward fill (super-class and loader edges are no longer treated as statics), and class mirrors are skipped as probes. Headlines read "held by static field `StaticSeenSet.SEEN_EVENT_IDS`", `SwissCheese.CATALOG`, `LockPerEntity.LOCK_BY_ORDER`. When the suspect is the class mirror itself, the headline names the container the static holds (`java.util.HashMap` via `HashCollisions.CACHE`) instead of the class ("`HashCollisions` (a single object) … held by static field `HashCollisions`").
- **Static-Field Anchor fires for application statics** — it required a `Sticky Class` root, which HotSpot only emits for boot/system classes, so it never fired for an application's static field. It now also fires when the top suspect has a resolved static owner (≥ 20% of the heap) and names `Class.field`; the headline drops its own "held by static field" clause when the anchor says it. `static-seen-set` now reports the anchor (it was missing).
- **Duplicate Strings cost the whole duplicate, and the waste is counted once** — the figure was Σ(count−1)·length, payload bytes only (7.4 MB on `duplicate-strings`); each duplicate also costs the `String` object and the backing array's header and padding (32.7 MB). The duplicated backing `byte[]`s were also counted again under Duplicate Primitive Arrays (18.9 MB) in the waste summary and breakdown; Duplicate Strings now owns them and the primitive-array figure excludes them (`wasted_array_bytes` in the JSON `duplicate_strings`).
- **Executor Self-Submit Deadlock can fire** — it compared the thread state to `"WAITING"`/`"TIMED_WAITING"`, but the label is MAT-style (`[alive, waiting, waiting indefinitely, parked]`), so it never matched (the other thread rules already lowercased and searched for `waiting`). `executor-self-submit` (20,005 queued FutureTasks, 26/28 threads waiting) now reports it as critical.
- **Soft-Reference Cache Expansion can fire** — it summed the referent histogram's `retained`, which is 0 for objects only reachable through the soft edge (no strong dominator), against its 128 MB floor. It now uses the larger of retained and shallow: `soft-cache` (10,730 live SoftReferences) reports 143.8 MB.
- **Interned-String Bloat no longer claims what a heap dump cannot show** — it required 1,000 JNI Global roots, which `String.intern()` never creates (`intern-abuse`: 2 million Strings, 97 JNI globals), so it could not fire. HotSpot does not write its string table into dumps; the rule now keys on `Interned String` GC roots (HPROF `ROOT_INTERNED_STRING`, emitted by VMs that dump the table) and stays silent on HotSpot dumps, where the Strings show up under Heap Composition and Duplicate Strings.
- **Default-package classes starting with `L` keep their name in stack frames** — `LongStackFrame.sendNewsletter` was shown as `ongStackFrame.sendNewsletter` because the leading `L` was stripped from every class name, not only from `Lfoo/Bar;` descriptors.
- **Anonymous inner classes show their `this$0` hop** — on `inner-class-outer` (a double-brace `HashSet` subclass in a static index keeping its whole enclosing `UserProfile`), the dominator subtree and the path to GC roots listed `UserProfile$1` and `UserProfile` with no edge between them. Without `--ref-paths` no field names are captured, so an anonymous class (`Outer$1`) directly below its enclosing `Outer` on the path is now labelled `.this$0` on the root path and ``UserProfile` via `this$0` `` in the dominator subtree (the synthetic outer-instance field), as named fields already were.
- **Thread Pinning steps aside for a thread swarm** — `http-client-per-request` (450 HttpClient selector threads) opened with "thread `main` retains 3.6 MB (37.2%) via 49 thread-local GC root references", a true but secondary number next to the real finding (the number of threads). Thread Pinning is dropped when Thread Swarm fires and the biggest thread retains less than the 50% dominance floor.
- **Constant-Value Arrays ignore redaction's zeroed arrays** — redaction zeroes every primitive array, so a lean-redacted dump reported 192.5 MB of constant-value arrays where the original had 149.0 MB. On a redacted dump the zero-valued groups are excluded and the signal says so.
- **Hash-Map Collision Hotspot no longer claims collisions it doesn't measure** — `hash-collision-hotspot` reads table occupancy (non-null buckets / table length), not colliding keys: with the default load factor it practically only fires for a raised load factor, and keys that all share one hash code occupy a single bucket and keep it silent. Its text now says it measures how full the tables are and points to `hash-collision-treeified` for real collisions; id and thresholds unchanged.
- **`detect-secrets`: no JDBC false positive on `\u0001` placeholders** — the string-concat recipe literal `jdbc:...&password=\u0001` (a runtime argument slot) sits in the JVM symbol table and survives lean redaction, where `JDBC URL with credentials` matched it. Credential values in the JDBC, URL-parameter, `password=`/`secret=` and URL-userinfo patterns now exclude control characters (and whitespace). Lean-redacted SecretsShop dump: 1 JDBC finding → 0 (only the Stripe constant in the symbol table remains).
- **`detect-secrets` scanned only the first 500,000 Strings** — it reused the REPL's `toString` capture, which silently drops every String past `STRING_VALUES_CAP` (500,000) in file order, so on bigger heaps the findings depended on file layout: SecretsShop with 150,000 sessions (about 1.2 M Strings) reported 49,234 of 150,000 bearer tokens and missed the AWS key. It now scans every String in bounded batches of 4 million (one compact `(object, backing array, coder)` record per String, 16 bytes; decoded text and referrer attribution live one batch at a time) and prints a warning with scanned/total counts if any String cannot be decoded. Same dump: all 150,001 bearer tokens and the AWS key; runtime 12 s → 21 s and peak RSS 0.56 → 1.2 GB together with the new rules below. The OQL/REPL cap is unchanged.
- **String decoding no longer treats every class with a `value` field as a String** — the capture behind `toString(s)` and `detect-secrets` read the field named `value` of ANY class (`HashMap$Node`, `AtomicReference`, ...) as a String backing array, producing no text or garbage for them (276,087 of 1,194,565 "Strings" on SecretsShop were such objects). Only `java.lang.String` instances are decoded now.
- **`detect-secrets` human output is no longer split across stdout and stderr** — the "Found N secret(s)" header and category headers went to stderr while the values went to stdout, so `detect-secrets heap.hprof > out.txt` produced values without any grouping (contradicting "grouped by category" in `--help` and the README). Headers and "No secrets found." now go to stdout; TSV output stays machine-clean (stdout only has findings).
- **`detect-secrets` missed passwords held as key/value pairs** — `-Ddb.password=...`, `SPRING_DATASOURCE_PASSWORD=...` and `spring.datasource.password=...` config text were only found when embedded in a JDBC URL, because the low-confidence generic rules are skipped on purpose. New precise rules: (1) a String held under a map key or field named like a credential (name ends in password / passwd / passphrase / secret / token / api key / access key / private key / credential; not `PWD`) whose value is at least 6 characters and not a placeholder (`${...}`, `changeme`, `****`, `<...>`), number or boolean — `credential under password/secret/token key`; (2) an unanchored, multi-line `...password=value` scan inside longer Strings (JVM arguments, `.properties`/YAML text) — `password assignment in text/config`. `System.getenv()` maps wrap keys and values in `ProcessEnvironment$Variable`/`$Value`, which are now unwrapped so the env var name becomes the key label. SecretsShop: DB password found via the `-D` property, the environment variable, the config object and the config text (before: only inside the JDBC URL); no new finding on Spring bean names or other keys (`spring_bean_names_under_map_keys_are_not_secrets` still passes).
- **`detect-secrets`: no more "API key property value" hits on JDK prose** — the `key`/`token`/`password`/`secret` property patterns accepted a plain space as the separator, so JDK TLS/crypto strings such as "key compromise", "key wrapping" and "key unwrapping" (3 hits on the `http-client-per-request` demo dump) matched `key` + 8 letters. The separator is now `=` or `:` (spaces around it allowed): `api.key=Zk39dLmQ81xPq` and `Password: hunter2abc` still match, prose does not.
- **`detect-secrets` scanned only the first 500,000 Strings** — it reused the REPL's `toString` capture, which silently drops every String past `STRING_VALUES_CAP` (500,000) in file order, so on bigger heaps the findings depended on file layout: SecretsShop with 150,000 sessions (about 1.2 M Strings) reported 49,234 of 150,000 bearer tokens and missed the AWS key. It now scans every String in bounded batches of 250,000 (one compact `(object, backing array, coder)` record per String, 16 bytes; decoded text and referrer attribution live one batch at a time) and prints a warning with scanned/total counts if any String cannot be decoded; a map value's key label is resolved even when the key String sits in another batch (decoded on demand). Same dump: all 150,001 bearer tokens and the AWS key; runtime 12 s → 21 s and peak RSS 0.56 → 0.74 GB together with the new rules below (0.57 GB without the personal-data group). The OQL/REPL cap is unchanged.

## [0.4.0] — 2026-12-21

### Added

- **`--help` documents dumps still being written and exit codes** — a "DUMPS STILL BEING WRITTEN" section (waits, `HPROF_DUMP_STABLE_QUIET_MS`, `HPROF_DUMP_STABLE_MAX_MS`) and "EXIT CODES" (0 success, 1 error, 2 invalid arguments, 75 the dump was still being written when the wait gave up); README and `docs/troubleshooting.md` describe the same behaviour.
- **Smaller, clearer reports** — the class histogram lists classes with instances plus classes retaining ≥ 16 KiB through static fields (the omitted ~100k rows on a 34 GB dump are counted); JSON output is compact; immediate-dominator pairs keep only the significant ones; stack-frame locals below 64 KiB are not listed; Markdown and HTML cap long tables with "N more" notes; HTML: one-row navigation, wider layout, thread cards sorted by retained size (top 20 + any ≥ 1 MiB), a single "not analyzed in this run" note instead of empty sections. The 34 GB JSON report shrank from 72 MB to about 13 MB.
- **`scripts/update-bench.sh`** regenerates the README tables for plain and `.hprof.gz` dumps (best of 3 under 5 GiB, results cached in a work dir); the README has a new compressed-dumps table.
- **Faster pass-2 setup (~28 s on 34 GB)** — computing each object's shallow size and class-histogram index did two hash lookups per object (≈1 billion on the 34 GB reference dump); both depend only on the class, so they are now resolved once per class and read from a small array. The setup span went from 36.8 s to 8.9 s; class order and reports are unchanged.
- **Thread names and system properties: no extra pass on compressed dumps** — the lookups for thread names and `System.props` used to decompress a `.hprof.gz` 2–3 more times, because thread names (and property strings) are often stored before the objects that refer to them. Pass 1 now starts following from the thread GC roots and `java.lang.System`'s `props` static (by class, for JDK 8-style dumps that write the thread roots after the objects), so pass 2a captures those objects from the start of the file, and 2a remembers the last few small arrays, so a String's backing array (written just before it) is caught too. All in memory, a few small objects; plain dumps keep seeking through the record-chunk index. 34 GB reference dump (`.hprof.gz`): 5 → 3 full decompressions, basic 14:42 → 13:27, full 16:44 → 15:28, same peak RSS; vscode (231 MB gzip) 24.6 → 21.6 s; identical thread names and properties. Plain dumps are unchanged (34 GB basic 10:47 vs 10:40 for the previous and this build, run back to back).
- **Faster gzip dumps: zlib-rs decoder** — `flate2` now uses its `zlib-rs` backend (a pure-Rust zlib port, so the browser build uses it too) instead of `miniz_oxide`: 803 vs 623 MB/s single-threaded inflate on the 34 GB reference dump. Every pass over a `.hprof.gz` is 7–22 s faster; 34 GB gzip basic 17:23 → 16:13, same peak RSS, identical report.
- **Thread names and system properties no longer re-read the whole dump** — resolving them took ~3 full scans (58 s, 102 GB read on the 34 GB reference dump). Pass 1 now keeps a sparse seek index over the heap records (a checkpoint every 256 KiB with the chunk's address range, ~32 bytes each, ~4 MB at 34 GB), so on uncompressed dumps (files and in-memory buffers) each round reads only the chunks holding its objects: 11 s, 127 MB read. Compressed and archived dumps keep the full scan, and so does any round that would touch more than 40 % of the heap. 34 GB basic: 11:43 → 11:07, identical report; `HPROF_NO_CHUNK_INDEX=1` forces the old path.
- **Faster pass 1 on large dumps** — pass 1 sorts every object by address; HPROF writes objects in long ascending address runs (74 K runs over 514 M objects on the 34 GB reference dump), so the unstable sort is replaced by a stable merge sort, which merges those natural runs with sequential reads. Pass 1 went from 65.5 s to 48.8 s and 34 GB basic from 11:59 to 11:43, with peak RSS unchanged and an identical report.
- **Basic analysis of the 34 GB reference dump now peaks under 15 GiB (14.73 GiB, from 16.05 GiB in v0.3.5)** — besides the `parent_pre` and dominator-stage changes, the dominator-children CSR keeps offsets only for objects that have children (most objects dominate nothing): ~1.5 GB less in the retained-sizes / report window. Plain analyses only; OQL queries, `--mat` and the disk cache keep the dense form. Reports unchanged.
- **Faster analysis of large dumps: address lookups ~7× faster** — every reference in the 2a, 2b and inbound scans resolves an object address to its index; the interpolation search behind it degraded to long binary searches on real (clumpy) heaps, ~1.7 µs per random lookup on the 34 GB reference dump. A radix directory over the sorted addresses (one u32 per ~16 objects, built on first use) narrows each lookup to a short contiguous run: 224 ns random, 27 ns sequential. With the other changes in this release, 34 GB basic analysis went from 14:13 to 12:24 and full from 29:21 to 14:31; reports unchanged.
- **`--full-analysis` is much faster on large dumps** — the type-reference / object-graph capture walked every reference with a random class lookup and a hash-map update; it now prefetches ahead and counts class pairs through a small cache in front of the map (single-threaded, identical output). On the 34 GB reference dump the step went from 620 s to 15 s and the whole full run from 29:21 to 18:28.
- **Lower peak memory in the dominator stage** — dominator phase 1 reads `parent_pre` and `vertex` (2 × 4 bytes per object) in descending order only, so they are now held block-compressed through it and restored afterwards; byte-identical reports (`tests/dominator_blocked.rs` forces the path on every fixture).
- **`--perf-report <path>`: a performance profile for optimisation work** — one timeline of every phase marker (formerly `HPROF_TIMING` only) and RSS probe (`--trace-rss`), with wall time since start, RSS, peak RSS (VmHWM), CPU time and bytes read (`/proc/self/io`, Linux). Writes JSON (per step: duration, CPU share — ~1 means CPU-bound, low means waiting on I/O —, bytes read, so a full re-scan of the dump stands out, RSS and how much the step raised the peak; plus per-group totals and the step that set the peak) and prints the 20 slowest steps to stderr. Also written when the analysis fails. Costs one atomic load per marker when off.
- **Faster `toString(s)` queries in the REPL and browser shell** — decoded String values are built once per session instead of re-reading the dump for every query.
- **Reference chains (JXRay-style)** — for the 10 classes holding the most shallow memory (at least 1,000 instances), instances are grouped by the chain of classes that keeps them alive, e.g. `SessionCache → HashMap → HashMap$Node[] → HashMap$Node → String`. The chain is the dominator chain read as classes (the forward graph and its field names are freed before the report is built, so chains name classes, not fields); repeated classes such as list nodes collapse to one `Class×` step. Up to 5 clusters per class with count, share and exact shallow bytes, plus the GC root type when the chain reaches one. In JSON (`reference_chains`), Markdown and the HTML report; bounded work (≤ 12 hops, ≤ 4M sampled instances), no extra file passes.
- **HTML report: histogram "Group by"** — regroup the class histogram by package (with a depth selector, so nested packages roll up), superclass, class loader or category, like MAT's group-by views. Instance and shallow sums are exact; the per-group retained figure is labelled as an upper bound (a class in the group can retain another member's instances). Each group expands to its member classes. Histogram rows gain a `superclass` field.
- **HTML report: "Where Is My Memory Going?"** — renders `waste_breakdown`: every triage signal that quantifies reclaimable bytes, with category, size and a link to its section.
- **HTML report: reference-field stats** — renders `field_stats` (`--field-stats`): per class and reference field, how often it is null or set and how much its pointees retain.
- **HTML report: dominator breadcrumb in Biggest Objects** — a "Dominated by" column shows the first one or two dominator hops toward the GC root (`holder_chain`).
- **Derived collection sizes** — `@collectionSize`, collection size histograms and per-kind summaries now cover collections without a plain `int` size field: `ConcurrentHashMap` (`baseCount` + counter cells; previously no size), `Properties` (its internal map; previously always 0, inflating the empty-collection signal on every JVM), `Collections.unmodifiable*`/`synchronized*` wrappers, `newSetFromMap`, `CopyOnWriteArraySet`, `CHM.newKeySet()`, `DelayQueue` (delegated), `Arrays.asList`/`CopyOnWriteArrayList`/`List.of(...)` (backing-array length), `LinkedBlockingQueue` (`AtomicInteger` count), `EnumSet` (bitmask popcount / `size`), plus new `LinkedBlockingDeque` and `PriorityBlockingQueue` descriptors. Resolved after the scan, independent of record order; no extra file scans. Wrappers get a per-object size only, so wrapped collections are not double-counted. Layouts verified on JDK 11, 21 and 26.
- **Panics always print a full backtrace** — release builds abort on panic, so a field report used to contain only "run with `RUST_BACKTRACE=1`". The panic hook now prints location, message, thread, a forced backtrace, and notes that this is an analyzer bug rather than necessarily an invalid dump.
- **Graph-level property tests (`tests/fuzz_graph.rs`)** — proptest generates dumps with real reference graphs (field layouts, superclass chains, statics, thread roots/frames, shuffled records across segments, duplicates, undumped classes, wrong instance lengths, byte mutations) and checks no panic; on well-formed dumps it also asserts the 2a/2b counts agree. `PROPTEST_CASES` raises the case count for soak runs.
- **`load_dump` front-loads the verdict** — inlines the strongest triage signals, accumulation chain, and static-field owner so most leak/OOM questions need zero follow-up tool calls.
- **Smaller MCP tool/schema descriptions** — trimmed ~13.9k → ~10.5k tokens; no capability removed.
- **Leak suspects name the static-field GC-root owner** — `owner_static_class`/`owner_static_field` on every suspect across all transports (MCP, JSON, Markdown).
- **Eval harness (`eval-loop/`)** — blind MCP diagnosis loop for measuring tool quality against `leak-demos/` scenarios.
- **REPL: user-defined views (`!define` / `!undefine`)** — persist named OQL queries to `~/.config/hprof-analyzer/config.toml`; tab-completed.
- **REPL: topic-based help (`!help <topic>`)** — twelve topics with examples; `!help <Tab>` completes names.
- **REPL: custom prompt** — shows dump filename instead of the default reedline prompt.
- **`heap export-db`** — exports a heap dump to SQLite (7 tables, 21 views); SQL queries run 12–55× faster than OQL. See `docs/sqlite-export.md`.
- **`oql_vs_sql.py`** — 45-query OQL vs SQL benchmark script with optional matplotlib plots (`tools/oql_vs_sql.py`).
- **betterleaks v1.10.1** — updated pattern library; `skipReport = true` component-identifier rules are now skipped to eliminate false positives on JVM class names.

### Fixed

- **Secret finder: no more Alibaba Cloud false positives** — the betterleaks Alibaba Cloud secret-key rules match any 30–64-character alphanumeric value held under a field or map key containing `key`/`secret`, so Spring bean names like `simpleAsyncTaskExecutorBuilder` in a `ConcurrentHashMap` were reported as secrets (23 of 31 findings on the demo dump). Those rules are now skipped at codegen; the demo dump reports its 8 real findings.
- **Mock upload page** — scans failed with `session.load is not a function` after the WASM API change, finding locations crashed the renderer, and "Open full analyzer" never handed the dump to the secret finder.
- **Up to 1.6 GB less peak memory (dense collection-size array)** — `@collectionSize` was recorded in a `Vec<u32>` with one slot per heap object, filled with "not a collection" and grown (with a doubling copy) up to the highest-indexed collection, so a 58M-object dump paid 232 MB to describe its comparatively few collections, live until the end of the run. Sizes are now a sparse `(object, size)` list sorted once after field decode (8 bytes per collection, binary-search lookup). Peak RSS, identical reports: 34 GB reference dump basic 15.08 → 13.48 GB, full 19.02 → 17.39 GB (same for `.hprof.gz`); HeapothesYs 16 GB basic 1,186 → 1,057 MB, 28 GB 2,165 → 1,901 MB; vscode 572 → 531 MB. Found with an allocation tracer; a commit bisect had pointed at a dependency upgrade because the per-commit builds silently reused stale artifacts.
- **MAT cache export: object fields, static values and instance lists** — Eclipse MAT showed classes without fields, `SELECT … FROM <class>` found no instances, and class instance counts were wrong when it reopened our `.index` files. Classes now carry their field descriptors (`FieldDescriptor[]` with MAT's type codes) and static field values (boxed primitives or object references), each class's inbound list starts with its reachable instances with the matching `cacheEntry` run, and instance counts are the reachable ones MAT computes. The MAT test now runs an OQL query (`SELECT t.name FROM java.lang.Thread t`) against the reopened files and checks it returns rows. Class statics are captured in pass 1 only when the MAT export is requested.
- **Dump still being written: recovers instead of failing** — an analyzer started right after the JVM created the dump file (before it wrote anything) failed at once with "not an HPROF file"; it now waits (with a message) for a recently created or empty file and retries if it changes. A compressed dump that reads as truncated (no end-of-dump record) while it was modified moments ago is treated the same way: the JDK writes `.hprof.gz` as independent gzip members, so a file cut between members is a valid, shorter gzip stream. Recovery is bounded by time (`HPROF_DUMP_STABLE_MAX_MS`, 60 min) instead of 3 restarts, a dump replaced by rename with the same size and mtime is detected (inode), the partial cache of an aborted attempt is removed, and the CLI exits with code 75 (`EX_TEMPFAIL`) when the dump never settles, so watcher scripts can retry.
- **Impossible percentages and sizes in reports** — Top Components summed per-class retained sizes (up to 659 % of the heap on a 34 GB dump); it now uses per-loader retained without double counting (computed in the retained-size pass). Dominator pairs and "who holds each class" tables counted objects nested under another object of the same class again (25 GB "retained" on a 21 GB heap), and multi-hop holder rows carried the intermediate holder's whole retained size (holders summed to ~2× the class) and merged several paths under one "via" class; they are now one row per path, bounded by what the next holder on it retains (Markdown shows the path), and all of these are bounded by the class's retained size.
- **Reports named the thread instead of the culprit** — the summary, KPI tiles and suspect headings named the GC-root thread (`WorkerThread`) while triage named the object it holds; they now name the refined culprit ("held by `WorkerThread`"). When the culprit is the thread itself, the headline lists its largest stack locals with their frames. A thread that is also a JNI global is labelled by its thread root (was "84.8 % held by JNI Global").
- **Noisy triage** — signals that restate the headline (concentration with a thread holder, thread pinning, daemon-thread retention, big drop on the same object, thread-root share) are merged into it; floors for the hash-collision (≥ 5 % of maps), header-overhead (≥ 1 GiB) and listener (no JDK-internal classes) rules; "collection waste not analyzed" is a note, not a signal; less important signals are collapsed in HTML and Markdown; advice no longer mentions a non-existent `--thread-locals` flag or MCP call syntax. Empty-heap "0.0 % … N objects hold ≥1 %" contradiction removed.
- **Resource Handles false positives** — one narrow classifier (JDK file/socket classes, JDBC classes in JDBC/pool packages) replaces substring matching that flagged ORM metadata, SQL-parser AST classes and APM agent classes (and raised false connection-leak warnings); capped at 25 rows.
- **A dummy allocation site** — dumps without allocation tracking showed one frameless "site" holding every object; it is gone, and the per-object serial stream is skipped (~8 s on 34 GB).
- **`heap export-db`: primitive arrays missing from `v_arrays` / `v_object`** — they had no `class_id`; they now reference the dump's `byte[]`/`int[]`/… class row, and the views left-join `class`.
- **MAT could not reopen the generated cache files (`--mat`, `mat caches`)** — Eclipse MAT 1.17 failed with a `NullPointerException` and stayed running. The master `.index` was missing or wrong in several places: `null` class field arrays, the HPROF version as a label instead of MAT's enum name, an array-object bit field with field names MAT does not have, `SnapshotInfo` without its object/root/class counters, an empty GC-root table, every class at address 0 with no superclass or loader, no class-loader table, and JVM-internal class names (`java/lang/Thread`); `o2c` pointed the synthetic object 0 at class id 0 (endless recursion). MAT now reopens all test dumps from our files without a single error, including paths from GC roots, and writes its reports 1.1–3.8× faster than its own parse. The test asserts that MAT reopened the files (not re-parsed) with no exception, and bounds each MAT run.
- **Development and CI** — `cargo test --all` builds and passes again (hprof-redact's shared modules lacked `tempfile`, and one test opened a fixture by a path relative to the root crate); CI now also tests the workspace crates; the experimental wasm64 browser build compiles with the zlib-rs backend (`simd_wasm64` enabled for that crate only); `build.rs` reinstalls npm packages only when the lock file changed (it ran `npm ci` — which deletes `node_modules` — on every rebuild, breaking concurrent builds); test servers are stopped when a test fails; MAT and scenario tests use per-run temp files instead of fixed names that collided between concurrent runs; the OOM-hook test finds a JDK through `JAVA_HOME` (it skipped where `javac` was not on `PATH`); a new regression test asserts that a compressed dump is read exactly three times (pass 1, 2a, 2b) with no lookup reads, for thread roots before and after the objects.
- **Category rollup order changed between runs** for categories with equal shallow size, and a repeated primitive-array record was reported as a duplicate array.
- **Two processes on the same dump could crash each other** — cache files were written through one fixed temp name (`<file>.tmp`), so concurrent writers (e.g. an MCP server and a CLI run, or parallel tests) clobbered it: "incomplete frame", "No such file or directory", or a misleading "dump file not found". Temp names are now unique per process and write. `tests/cache_concurrent.rs` starts 6 analyses of one dump at once. This was the intermittent `cli_mcp_http` CI failure.
- **`--full-analysis` reports differed between runs on the same dump** — the type-reference graph (its order, which entries made the top 500, and each pair's top field names) broke ties in `HashMap` order, which varies per process. Ties now break by edge count and class / field name; `tests/full_analysis_deterministic.rs` compares repeated runs.
- **Lower peak memory around the reachability walk** — the RPO `parent_pre` array (~2 GB at 514M objects) was held dense next to the forward reference graph through the walk and the unreachable-retained step, the highest memory window of a basic analysis on large dumps (16.4 GB on the 34 GB reference dump). It is now compressed while the walk produces it; reports are unchanged (byte-exact parity).
- **Browser: running out of memory switches to the 64-bit (wasm64) build automatically** — a failed allocation in the standard wasm32 build aborts as `RuntimeError: unreachable`, which the page treated as a crash, so the existing fallback to wasm64 never fired. An abort with ≥ 2 GiB of wasm32 memory in use now counts as out of memory, and loading, analysis (Analysis, Full Analysis and OQL shell), compare and redact all retry on wasm64 with the same file. `tests/playwright/browser-wasm64-fallback.spec.ts` simulates the abort and checks each flow finishes on wasm64.
- **Browser OQL shell: every built-in view now gives the CLI's answer** — the shell ran every query on its warm cache, which has no field data. Reference paths (`@name`, `s.value.@length`) failed with "requires the full analysis pipeline"; after the analysis, grouped views such as `top-classes-by-size` failed with a false "`@retainedHeapSize` requires the full analysis pipeline"; and arrays were silently left out of `INSTANCEOF java.lang.Object` (e.g. `object-count-total` 201,987 instead of 233,672). Queries the cache cannot answer now scan the in-memory dump (with the session's retained sizes when needed), histogram-style aggregates come from the class histogram, and the cache visits arrays. `tests/wasm_session_views.rs` runs all 28 views through the browser's code path and compares them with the CLI. The native REPL and `server` share the fixes.
- **`static-collections` and `unclosed-resources` views were always empty** — they used `INSTANCEOF java.util.Collection` / `java.io.Closeable`; heap dumps record superclasses, not implemented interfaces, so an interface matches nothing. They now match JDK collection / resource classes by name, and lose the `needs_collections` flag that wrongly blamed a missing collections analysis. `largest-strings` now sorts by the backing array (every `String` object is 24 B). An empty `INSTANCEOF <interface>` result in the shell says why instead of a silent "(no rows)".
- **OQL: `toString(s)` next to a reference path returned `null`**, and `.@usedHeapSize` / `classof` tails of a reference path were always `null`.
- **OQL scan path: `SUM`/`AVG(@usedHeapSize)` histogram aggregates returned 0** under reachable-only (REPL, `server`, browser shell); the `query` subcommand was unaffected.
- **Browser shell navigation** — "Show Report" opens in the page (it opened a new tab), so Back/Forward move between shell and report and the terminal keeps its scrollback; "New file" keeps the loaded dump until another one replaces it, with a "Back to …" link on the upload screen; a stale `#report-screen` URL opens the upload screen. The "★ Dashboard" button did nothing (scope bug) and is now a quiet "★ Starred (N)" shown once something is starred. Object ids print without thousands separators.

- **HTML report: Retention Concentration "Retained" column always showed 0 B** — it now shows the exact bytes from the report (`top1_retained` etc.).
- **HTML report: histogram category buttons could show stale rows** — the class filter didn't re-run when the category changed.
- **Dumps still being written: detected, waited for, and no longer hang the gzip decoder** — every pass re-reads the dump, so a file the JVM was still writing (a multi-GB dump takes minutes and is written under its final name) gave later passes more data than earlier ones. This is the likely cause of the reported v0.3.5 crash below. On a `.hprof.gz` it could also hang at 100% CPU forever (v0.3.5 and later): when a pass hit end-of-file mid-stream and the file then grew, flate2's decoder, already given its final-input flush, consumed none of the new bytes and retried; a file handle's end-of-file is now permanent for the pass, so the pass ends on a consistent prefix (regression test times out without the fix). The dump's size and mtime are recorded on first open and checked on every pass and at the end. On a change — or on any failure of a run during which the file changed (e.g. "no heap objects" because the heap section was not written yet) — the analyzer warns, waits until the file has been unchanged for 10 s (`HPROF_DUMP_STABLE_QUIET_MS`), and restarts from scratch, clearing a partial disk cache first; the CLI never writes a report from a dump that changed underneath it. It gives up with a clear error after 3 restarts or 60 min (`HPROF_DUMP_STABLE_MAX_MS`). Dumps that don't change pay one metadata read per pass. Only changes *during* the analysis are detectable: an incomplete dump that is not changing at that moment is reported as `truncated_input`, never as complete. See `docs/troubleshooting.md`.
- **Crash on 2a/2b reference-count divergence** (`index out of bounds: the len is N but the index is N` in `chunkvec.rs`, reported on a 5.3 GB gzip dump from a recent JDK) — when the edge-fill pass disagreed with the counting pass, extra edges silently overwrote neighbouring nodes' slots and the last one indexed past the array. The fill is now verified per node with a weighted checksum (exact, no extra memory, one extra O(n) pass); on a mismatch the forward graph is rebuilt from the fill's own edge semantics (count-only scan + refill) and inbound cursors are re-derived from it, so the report matches a clean run. Healthy dumps pay no RSS and negligible runtime: the check is one multiply-add per object, about 0.2 s at 500M objects (178 ms extra pass + 37 ms in the existing restore loop, measured standalone), ~0.02% of a 34 GB analysis; the repair's two extra scans run only on a dump whose fill disagreed. A repair frees the inconsistent arrays first and never exceeds the normal peak. Inbound edges that still cannot be placed are reported as a warning instead of being dropped silently. The likely trigger is the analyzer starting on a dump that was still being written (see the first entry); not confirmed on that dump.
- **Stack-overflow abort on superclass cycles** — a corrupt dump whose class hierarchy loops back on itself (e.g. a class that is its own superclass) made instance sizing recurse until the stack overflowed: a release-build abort (exit 134) that bypasses the panic hook; about 11 other hierarchy walks would hang. Pass 1 now cuts each cycle once (also on cached snapshots) and sizing is iterative with a hop limit. Found by `tests/fuzz_graph.rs`.
- **Overflow in collection size totals** — a collection class whose size field is declared `long` (odd or corrupt layout) could overflow the per-kind sums (debug panic, silently wrong totals in release). Sizes are clamped to the Java `int` range. Found by `tests/fuzz_graph.rs`.
- **Panic with `--collections --ref-paths` on collections outside the object index** — the collection-values fold passed a "not in index" sentinel to `IdMap::addr_at`, indexing out of bounds. The fold now skips such records like the other container sites, and `addr_at` returns the null address for out-of-range indices. Found by `tests/fuzz_graph.rs`.
- **Lost class edges went undetected** — a rejected write while filling a class object's edges (superclass, loader, statics) was dropped without being counted, so the fill verification could not see it and everything reachable only through that class vanished from retained sizes. Now counted like every other edge write.
- **Defensive bounds in dominator and report code** — predecessor-delta overflow is a desync error instead of wrapping; dominator-children lookups, forward-edge ranges in the DFS and in unreachable-retained analysis, and field-name lookups are bounds-checked; the unreachable-subgraph dominator iteration is capped; exceeding 2³⁰ classes returns an error instead of panicking.
- **Thread `dominant_retained_class` was nondeterministic** — ties between classes with equal retained size (common with identical virtual threads) were broken in `HashMap` iteration order, so two runs of the same dump disagreed (376 threads on a JDK 26 dump with 20k virtual threads). Ties now break by class name. Cache version bumped so cached reports are rebuilt.
- **Inbound Phase-4 hardening** — non-monotonic inbound cursors on corrupt dumps no longer underflow `end - start`; predecessor `dfn` lookups are bounds-checked.
- **Duplicate-string waste counted once per array** — a repeated `PRIM_ARRAY_DUMP` for the same address no longer double-counts.
- **Corrupt HPROF robustness** — several panic vectors on malformed dumps eliminated:
  - `CLASS_DUMP` constant-pool and static-field loops return `Err(InvalidData)` on unknown type codes (previously skipped 0 bytes → infinite loop).
  - `ChunkU32::free_below` / `copy_range` / `range_slice` are bounds-safe against freed or OOB chunks.
  - Inbound-CSR recount uses `fwd_targets.len()` as the authoritative edge count rather than `fwd_offsets.last()`, preventing OOB reads on corrupt data.
  - Forward-CSR scatter loop uses `lo >= hi` guard (was `lo == hi`) to skip non-monotonic offsets.
  - `rpo_dfs` uses `saturating_sub` for the out-degree calculation to avoid underflow panic in debug builds.
  - `name_idx_for` uses `.get(pos)` instead of a direct index, preventing panic when `--ref-paths` captures are sparse.
  - `ChunkU32::try_set` uses a single-comparison fast path with an unchecked write (no redundant Vec bounds check on the scatter-fill hot path).
- **Stream desync on oversized `LOAD_CLASS` / `STACK_FRAME` / `STACK_TRACE` records** — parser now skips excess bytes instead of desyncing.
- **Inbound scatter OOB on corrupt dumps** — `fill_heap_2b` uses `try_set` (bounds-checked, no panic) for all inbound-edge writes; a slow-path recompute corrects per-node cursor positions when overflow is detected.
- **Degree-count wrap on extreme corrupt data** — out-degree and in-degree counters use `saturating_add` to prevent silent u32 wrap → zero-slot allocation → misplaced edges.
- **OQL: `WHERE @root`** — was desugared to `IS NOT NULL` (always true); now correctly desugars to `= true`.
- **OQL: `WHERE @root` / `@GCRoots` in `heap query` mode** — deferred to the late phase where GC-root tags are populated.
- **OQL: `GROUP BY` deferred WHERE with `@length`** — reads the scan-time-captured value instead of re-evaluating (which returned `Null`).
- **`export-db`: JVM array class names normalized** — `[B` → `byte[]`, `[[Ljava.lang.String;` → `java.lang.String[][]` in the exported `class` table.
- **Thread-local leak suspects** — carry `owner_thread_local_class` (parallel to `owner_static_class`) for `ThreadLocal`-held leaks.
- **Off-heap signal** — excludes the ~130 MB JVM boot-image `DirectByteBuffer` (always present, not app-attributable) to avoid false warnings on healthy heaps.
- **MCP: no session bleed across concurrent clients** — loaded dumps are kept in a path-keyed registry; `expected_epoch` checks fail fast with an actionable stale-session error.
- **Triage: healthy static cache no longer fires Critical** — static-field-held collection suspects are downgraded to Warning with a "verify unbounded growth" note.
- **HTML report: flame graph stack overflow on cyclic dominator pairs** — cycle-breaking added to the class-level dominator tree builder.
- **Redact: sentinel detection corrected** — `hprof-analyzer:redacted:` prefix detection fixed; lean-mode gaps documented; wire tests added.

## [0.3.5] — 2026-11-18

### Added


- **OQL: `WITH` (common table expressions)** — `WITH big AS (SELECT …) SELECT
  … FROM big` binds a name usable as a FROM target in the main query. Multiple
  CTEs, explicit or default alias (the CTE name), and UNION branches are
  supported; every reference runs its own copy of the body through the
  FROM-subquery machinery. CTE bodies must be self-contained: CTE→CTE references
  and recursive CTEs are rejected with clear parse-time messages (single-level
  subquery nesting). Documented in `docs/OQL.md` and the MCP `get_oql_docs`.
- **OQL: virtual tables** — `__classes__` (per-class instance/shallow/retained
  totals), `__gc_roots__` (root objects + types), `__threads__` (thread records
  with names) as FROM targets and JOIN partners, materialized in pass2.
- **MCP: condensed mode for `overview` and `leaks`** — every list in these two
  sections is capped to the `limit` most-significant entries (overview default
  12 / max 200; leaks default 10 / max 50), with `<field>_total` and
  `_note` annotations on truncated lists. This keeps the response well within
  model context windows; widen on demand via `limit`.
- **MCP: session epoch** — every tool response carries `session_epoch`
  (bumped on every `load_dump`); the index-taking tools accept an optional
  `expected_epoch` and reject stale indices after a dump switch ("stale
  session: dump changed (epoch e ≠ expected x)").
- **MCP: `needs_collections` view flags** — `list_views` (and `heap views`)
  mark `static-collections`/`unclosed-resources` as requiring
  `load_dump({collections:true})`, which previously made them silently empty.
- **CLI: `heap histogram --class-filter <substr>`** — filter the histogram by
  (pretty) class-name substring, applied before `--limit`.
- **CLI: `heap cache-list`/`cache-clear --category` warnings** — the category
  flags are analysis options ignored by the cache commands; they now warn
  instead of silently doing nothing.
- **Version lockstep for `hprof-redact`** — the package version moved into
  `[workspace.package]` and `hprof-redact` inherits it
  (`version.workspace = true`): upgrading hprof-analyzer now upgrades the
  standalone redactor in the same step (0.3.2 → 0.3.4 immediately).
- **Plain `.gz`, `.zip`, and `.tar` inputs** — accepted everywhere a dump is
  read (analyze, `heap` subcommands, redact, check-redacted), in addition to
  `.hprof`, `.hprof.gz`, `.hprof.zip`, `.tar.gz`, and `.tgz`: a gzip stream
  that decompresses to a tar is routed to the tar reader automatically
  (ustar-magic sniff of the decompressed head), plain `.tar` archives get a
  dedicated reader, and a single-entry zip with a non-`.hprof` entry name is
  now accepted. Redact/check-redacted outputs also treat `.gz` and `.zip`
  suffixes as gzip/zip.
- **`hprof-redact` uses clap** — the standalone redactor's hand-rolled argv
  matching is replaced by a clap-derive CLI: proper `--help`, flag parsing,
  `--version`, and the same `--check` semantics as before.
- **Redaction marker is now a sentinel STRING record** — the custom record
  (tag `0xDE`) is replaced with a standard `STRING_IN_UTF8` record (tag
  `0x01`) whose payload is the well-known string
  `hprof-analyzer:redacted:v1:<mode>`. The old `0xDE` tag was a non-standard
  extension that broke Eclipse MAT in strict mode (the default since 2013)
  and hprof-slurp. Because `STRING_IN_UTF8` is the most common HPROF record
  type, every parser handles it — MAT (strict), hprof-slurp, VisualVM,
  jhat. The string ID uses a reserved value
  (0 or max+1) that no `LOAD_CLASS` or `CLASS_DUMP` references, making it an
  inert orphan in every tool's string table. Detection: pass1 scans the
  strings map for the `hprof-analyzer:redacted:` prefix. The legacy `0xDE`
  marker is still recognized on read (backward compat) and stripped on
  re-redaction. Re-redacting a dump with the new marker is byte-identical
  (idempotent).

### Fixed

- **Misleading error hint for compressed dumps** — `analyze_error_hint`
  checked the raw file bytes for the HPROF magic, so a gzip/zip/tar input
  that failed to parse was told it "does not start with the HPROF magic;
  if it is a saved report JSON, rename it…" even when it was a genuine
  (corrupt) dump container. The sniff is now container-aware
  (`sniff_is_hprof`: decompresses gzip heads, detects zip/ustar magics), and
  the misleading hint only fires for files that are neither raw dumps nor
  containers — the real reader error (e.g. the exact gzip decode failure or
  "no .hprof entry found in zip") surfaces instead.
- **Truncated dumps refused** — `heap summary`/`heap load`/`heap report` detect
  a plain `.hprof` that ended mid-record (missing HEAP_DUMP_END) and fail with
  a prominent ⚠ DUMP IS TRUNCATED message; `--force` accepts the partial
  analysis (the gzip/zip paths stay lenient).
- **MCP: subquery routing** — batches with FROM-/IN-/EXISTS-subqueries route
  through the two-phase pipeline inside `run_oql_escalated` for EVERY caller;
  previously only the MCP tool had the routing, so `heap query` panicked
  ("flat results shorter than groups describe") on
  `SELECT COUNT(*) FROM (SELECT …) t`.
- **Scan executor class filter** — `visit_instance` lost its `class_matches`
  guard during an unrelated refactor, making every executor match every
  scanned object (a Thread-only inner subquery returned all reachable
  objects); guard restored.
- **Lexer: char literals lex as `Int` again** — the `HexInt` variant insertion
  for the `FROM OBJECTS` address/index split accidentally captured the char
  regex (logos attaches each regex to the following variant), so `'a'` lexed
  as `HexInt(97)`.
- **OQL: `replace()` and window functions on scan paths** — `replace()` was
  missing from the late-phase evaluator (null for every row); window columns
  (`ROW_NUMBER()`/`RANK()`/`DENSE_RANK()` OVER …) stayed null because the
  stage-runner paths never applied `apply_window_functions`.
- **OQL: `@name` attribute** — now walks the `name` instance field and decodes
  it (e.g. `SELECT @name FROM java.lang.Thread` returns thread names, not the
  class name); string-field comparison `WHERE t.name = "main"` works via
  RefPath promotion.
- **MCP: honest errors** — empty `oql` and unknown FROM classes return tool
  errors (previously `{"error": …}` inside a SUCCESS body);
  `get_oql_docs({topic})` validates the topic; `get_histogram` limits are
  server-capped; `get_report` defaults to the `triage` section.
- **Report truth** — `field_stats` dispatch used the wrong field; `limit` is
  honored for `waste`/`retainers`/`arrays`/`collections`/`indicators`/
  `alloc_sites`; `alloc_sites` carries an honest `_note` on its accounting;
  `indicators.anonymous_class_instances` counts instances (the old
  `anonymous_class_count` counted distinct class names); empty sections
  (`thread_locals`/`framework`/`waste_breakdown`) explain why they are empty.
- **Empty-collection signal excludes singleton sentinels** — JDK/Scala
  singletons (`Nil$`, `Collections.emptyList()`, Kotlin/Guava empties) are
  counted separately in `singleton_sentinels` and labelled as expected in the
  recommendation text.
- **Graph tools** — `find_incoming_references` deduplicates multi-edge sources
  (`edge_count` per row, unique total); `get_retained_set.class_filter` now
  also filters `class_summary`; `total_shallow_in_subtree` includes the root
  (explicit `root_shallow_bytes`); GC-root terminal nodes are marked
  `synthetic: true` so their out-of-range indices are never fed back into
  `inspect_object`.
- **CLI nits** — `heap browse/inspect --index` out-of-range errors explain the
  index space (objects AND classes/other entries); `browse` JSON emits the
  0-based `object_index` twin; `heap inspect` on `java.lang.Class` shows a
  `Fields:` note; histogram uses MiB math with MiB labels; `cache-clear`
  removes ALL entries for a dump (plain + graph + stale-mtime siblings);
  `cache-list` shows every entry.
- **Load banner honesty** — "Top Leak Suspects" in `heap load` and the MCP
  load summary come from the leak-suspect detector (the histogram's top
  classes are now labelled "Top classes by retained size (not suspects)"),
  and the banner states both index-space numbers.
- **Input validation** — friendly errors for empty/garbage/lz4 inputs; the MCP
  server rejects relative paths with a "use an absolute path" hint and
  not-found paths with a "the MCP server reads paths on ITS host" hint;
  negative `object_index` params produce an actionable message instead of a
  raw serde error.
- **Truncated `.hprof.tar.gz` exits 0** — a heavily-truncated tar.gz that
  could not decompress 262 bytes fell through to the plain-gz reader, which
  failed the HPROF magic check and exited 1. `.tar.gz`/`.tgz` files with gzip
  magic are now routed to the tar reader by extension, bypassing the ustar
  content sniff.
- **WASM browser: report opens inline** — the browser bundle opened the
  analysis report in a new browser tab while showing the OQL shell in the
  current tab; it now renders the report inline in the current tab with the OQL
  shell accessible via the report's nav bar.
- **`.mcp.json` fresh-checkout fix** — launches via
  `scripts/mcp-launcher.sh` (PATH → `target/release` → actionable error)
  instead of a hard `target/release/hprof-analyzer` ENOENT.

### Changed

- **`FROM OBJECTS` numeric forms** — hex literals (`0x…`) are heap addresses
  resolved via the address→index map; decimal literals are dense indices
  (the `@objectId` value), matching how query results feed back into
  `FROM OBJECTS`.
- **Complete-mode redaction warning** — `redact --complete` prints
  "⚠ complete-mode redaction alters dominator/retained structure — do NOT use
  this redacted dump for structural leak analysis; use lean mode for
  suspect-preserving redaction" (verified empirically: lean mode's leak
  suspects are byte-identical to the original, complete mode's differ).
- **`update` defers to Homebrew for brew-managed installs** — a binary whose
  real path lives under a Homebrew `Cellar` directory no longer self-replaces
  (the previous behavior failed with `No such file or directory` on
  brew-symlinked installs). `update latest`/`update nightly` refuse with the
  channel-mapped command (`brew upgrade hprof-analyzer` /
  `brew upgrade --cask hprof-analyzer@nightly`); plain `update` shows both
  channels and how to switch.
- **Homebrew nightly ships as a cask** — the rolling nightly is now the
  `hprof-analyzer@nightly` **cask** (macOS / Apple Silicon; `@` versioning is
  only valid on casks — formulae derive a Ruby class name from the filename,
  where `@` requires a numeric suffix). It uses `version :latest` +
  `sha256 :no_check`. The unversioned `hprof-analyzer` formula is the stable
  channel, pinned to tagged releases; CI writes the cask on every `main` push.

### Docs

- README restructured: Quick Start leads with `brew install` / `cargo
  install`, screenshots above the fold, AI assistant integration moved after
  MCP server section, shell completions and compressed-format reference moved
  out of Quick Start into Install and a collapsible block. Sample report link
  added to the capabilities table.
- OQL docs: `SUM(@retainedHeapSize)` double-counting caution (not comparable
  to histogram/report dominator-accounted totals); triage's Off-Heap
  (DirectByteBuffer) total notes the `--with-graph` requirement;
  `INSTANCEOF <interface>` documented as a data limitation with the
  concrete-class workaround. All `get_oql_docs` examples are validated in CI.

## [0.3.4] — 2026-11-13

### Added

- **MCP `get_gc_roots` tool** — lists all GC roots in the heap (objects whose
  immediate dominator is the virtual root). Returns index, class, shallow, and
  retained size per root, with an optional `limit` parameter. Available after
  any `load_dump` (no `with_graph` needed).

- **MCP `get_field_name` tool** — look up the Java field name for a specific
  reference edge by source object index and edge index within that object's
  forward-edge list. Requires `load_dump({with_graph: true})`. The field name
  pool is persisted in the cache (`field_name_pool.json.zst`) so it is
  available on repeat loads without re-analyzing the dump.

- **`heap field-name` CLI subcommand** — CLI counterpart of `get_field_name`:
  `heap field-name <dump> --src N --edge N`. Requires graph cache (`heap load
  --with-graph`).

- **Report: `pct_of_retained` on `Component`** — each component in the
  Components table now includes `pct_of_retained`: what percentage its retained
  heap is of the total retained heap (complements the existing `pct` which is
  percentage of shallow heap). Shown as a `% Retained` column in Markdown
  output.

### Fixed

- **Backward compatibility for `pct_of_retained`** — reports generated before
  this field was added (`#[serde(default)]`) now deserialize cleanly; old JSON
  files no longer cause a missing-field error.

### Tests

- **Parity test trimmed to two fixtures** — `parity_all_fixtures` previously
  ran against all 5 present dumps (10 binary invocations). Now runs only
  `dump_4_philosophers` and `dump_2_scala-doku`, which cover the two distinct
  class-loader layouts. Both `REGEN_FIXTURES=1` and `HPROF_UPDATE_SNAPSHOTS=1`
  trigger baseline regeneration.

- **MCP: three new graph-primitive tools for LLM-driven heap exploration** —
  these expose the cached dense arrays directly, enabling iterative graph
  traversal without OQL round-trips:

  - **`get_dominator_path`** — walk the immediate-dominator chain (`idom[]`)
    from any object up to the GC virtual root. Returns the full retention chain
    with class name, shallow, and retained sizes per node. Available after any
    `load_dump` (no `with_graph` needed). Use to answer "why is this object
    retained?"

  - **`get_outbound_references`** — list all objects a given object directly
    references (forward CSR edges). Returns target index, class, shallow, and
    retained for each reference. Requires `load_dump({with_graph: true})`.
    Complements `find_incoming_references` (backward direction).

  - **`get_retained_set`** — enumerate the dominator subtree of an object: all
    objects that would be freed if this one were collected. Priority-queue
    traversal returns the largest-retained objects first regardless of depth.
    Includes a `class_summary` (top 20 classes by total retained in the
    subtree). Optional `class_filter` (substring) focuses on specific classes.
    Safety caps: 100 K nodes visited, depth ≤ 100.

  Together with the existing `browse_dominators` (downward tree walk) and
  `find_incoming_references` (backward edges), these give an LLM complete
  graph traversal in all five directions: upward, downward, forward, backward,
  and subtree enumeration.

- **MCP `find_incoming_references` now uses the full inbound CSR** — previously
  read from `obj_graph_flat.inbound_edges`, a significance-filtered viz graph
  that silently omits objects below the retained-heap significance floor. The
  tool now reads the full `inb_off`/`inb_tgt` CSR (same source as
  `inspect_object`), so every referencing object is visible. Requires
  `with_graph=true` on `load_dump`; returns a clear error otherwise. `field_name`
  is removed from the output (not available in the CSR — use `inspect_object` for
  field-level detail).

- **`heap inspect` shows inbound references when graph cache is present** — the
  CLI now auto-detects whether the graph cache exists and, if so, loads
  `CacheMode::Graph` and appends an "Referenced by" section (up to 20 referrers
  with class, shallow, and retained sizes) to both text and `--json` output. When
  the graph cache is absent, a hint to re-run with `heap load --with-graph` is
  shown instead.

- **New `heap find-incoming` CLI subcommand** — lists all objects that directly
  reference a given object: `heap find-incoming <dump> --index N [--limit N]
  [--json]`. Reads from the full inbound CSR (requires graph cache). Fills the
  gap left by having `browse_dominators` (down) but no CLI equivalent of MCP
  `find_incoming_references` (up).

- **OQL: class names populated for `ObjRef` in dominator/refpath/list/map
  expansion** — `dominator_rows`, `refpath_rows`, `expand_list_array`, and
  `expand_map_table` all hardcoded `"?"` as the class string; now resolved via
  `ctx.class_name_of()`.

- **OQL: VALUES-only queries short-circuited in `run_oql_query`** — inline
  `VALUES (…)` tables (e.g. `SELECT * FROM VALUES (1,'a') AS t(id,s)`) no
  longer trigger a heap scan when executed through the MCP `query` tool or
  `heap query` CLI. The escalated path now calls
  `run_values_only_shortcircuit()` before the scan, matching the behaviour of
  `run_single_dump`.

- **P1 — Pool state snapshot in Leak Indicators** — scan-time detection of common
  Java thread/connection pool instances (HikariCP, Tomcat JDBC, DBCP2, C3P0,
  Spring `ThreadPoolTaskExecutor`, `ForkJoinPool`, `ExecutorService`). Each pool
  type renders a table showing class name, instance count, total retained, and
  per-instance pool-size / max-pool-size / queue-depth / active-count columns.
  Only emitted when at least one recognized pool class is present.

- **P2 — Finalizer referents by class** — `java.lang.ref.Finalizer.referent`
  is scanned at pass2 field-decode time and per-instance `(finalizer, referent)`
  pairs are stored in `Graph.finalizer_instances`. `build_finalizer_classes()`
  groups them by referent class name and sums retained bytes via `g.retained[]`.
  The result renders as a "Finalizer referents" table in Leak Indicators:
  referent class / count / retained. Cache VERSION → 15, SCHEMA_VERSION → 16.

- **B4 — DirectByteBuffer per-buffer owner table** — when `dbb_top_records` is
  populated (requires `--full-analysis`), a "Top DirectByteBuffer owners" table
  now appears in the Leak Indicators section showing each buffer's capacity, its
  retained size, and its dominator root-path chain.

- **OQL: `MEDIAN` / `PERCENTILE(n)` in `VALUES` queries and retained `GROUP BY`**
  — `SELECT MEDIAN(x.@retainedHeapSize) FROM java.lang.String x` and
  `SELECT PERCENTILE(90, x.@retainedHeapSize) FROM … GROUP BY …` now work
  correctly. Even-*n* `MEDIAN` averages the two middle values; `PERCENTILE`
  uses the nearest-rank formula. Previously fell through to `Null`.

- **OQL: array identity method dispatch** — `getObjectAddress()`,
  `getObjectId()`, `getUsedHeapSize()`, and `getRetainedHeapSize()` now work
  on array instances in the method-dispatch path (`execute.rs`), returning the
  same values as the equivalent `@` virtual attributes.

- **OQL: `VALUES (…)` inline table source**  — embed literal rows directly in a
  query: `SELECT * FROM VALUES (1, 'a'), (2, 'b') AS t(n, s)`. Column names
  from the `AS t(…)` alias are available as `@col0`, `@col1`, … or by the
  declared names. Supports `WHERE`, aggregates, `ORDER BY`, `LIMIT`, and
  `JOIN`.

- **OQL: `INNER JOIN` / `LEFT JOIN`** — join heap query results against
  `VALUES` tables or one of three built-in virtual tables:
  - `classes` — `(class_name, instance_count, shallow_total, retained_total)`
  - `gc_roots` — `(dense_idx, root_type, root_type_name)`
  - `threads` — `(serial, obj_idx, name, is_daemon, priority)`

  Bare `JOIN` is treated as `INNER JOIN`. Example: `SELECT x.@className,
  c.retained_total FROM java.lang.Object x JOIN classes c ON x.@className =
  c.class_name`.

- **OQL: `NOT IN (subquery)`** — `@objectAddress NOT IN (SELECT
  @objectAddress FROM SomeClass)` excludes objects whose address appears in
  the inner result. Desugars to `NOT (addr IN (…))` so no executor changes
  were needed.

- **OQL: `GROUP BY` over `RefPath` hops and `@valueArray`** — group-by
  expressions may now traverse reference paths (e.g. `GROUP BY x.field.key`)
  and use `@valueArray` as a grouping key. Previously only `SELECT` and
  `WHERE` expressions were lowered to RefPath carry mode; the planner now
  propagates `group_by_hops` into the carry plan and the stage runner
  evaluates multi-hop GROUP BY keys in `join_retained_group_by`.

- **OQL: `FROM ENTRIES <ClassName>` — full collection expansion** — expanded
  to support `HashMap`, `LinkedHashMap`, and `HashSet` in addition to
  `ArrayList`/`Vector`/`ArrayDeque`. Map entries yield `(key, value)` rows;
  list entries yield `(index, element)` rows. Unknown collection types return
  an informative note instead of silently producing no rows.

- **OQL: `@fillRatio` virtual attribute** — returns the backing-array fill ratio
  (`non_null_slots / backing_array_length`) for known collection types (e.g.
  `HashMap`, `ArrayList`) as a float 0.0–1.0. Returns `Null` for objects that are
  not recognized collections or lack a backing array field. Requires the forward
  reference graph (`--full-analysis` or when running in the late phase), which is
  activated automatically when `@fillRatio` appears in a query.

- **OQL: new virtual attributes** — `@category` (classifier bucket: `"jdk"` /
  `"framework"` / `"other"` / user-defined), `@superclass` (immediate superclass
  name), `@collectionSize` (logical element count from the collection's size
  field), `@dominatorClass`¹ (class name of the immediate dominator), and
  `@dominatorDepth`¹ (distance in dominator hops from GC roots).

- **OQL: `pathToRoot(alias)`¹** — walks `idom[]` upward from each matched object
  to the GC root, emitting one row per hop. Mirrors `dominators(alias)` but
  traverses up instead of down.

- **OQL: `FROM ENTRIES <ClassName>`¹** — iterates the logical entries of a Java
  collection. v1 supports `ArrayList`/`Vector` (yields `(index, element)` rows).
  Backed by the shared `CollDesc` registry in `src/collections.rs`.

- **OQL: SQL LIKE wildcards** — `LIKE "%foo%"` and `LIKE ".*foo.*"` are now
  equivalent. `%` auto-translates to `.*` and `_` to `.` before regex
  compilation, so both SQL-glob and regex styles work interchangeably.

- **Shared collection registry (`src/collections.rs`)** — `CollDesc`,
  `CollKind`, and `builtin_coll_descs()` moved from `pass2/fielddecode.rs` into
  a new shared module, making collection metadata available to both the pass2
  fill-ratio analysis and the OQL engine. User-defined entries via
  `[[collection]]` in `.hprof-analyzer.toml` are prepended ahead of built-ins.

- **`class_super_idx` on `Graph`** — O(1) superclass lookup for OQL. Populated
  during the pass1→pass2 bridge from `ClassInfo.super_id`. Cache VERSION bumped
  to 14.

- **⛓ Retention Chains tab** — a new tab in the Top Consumers section shows
  class-level aggregated retention chains for classes where the dominator Sankey
  misses the full picture (retained heap split across millions of per-instance
  pairs). Each card shows the upstream holder chain (e.g.
  `HashMap → HashMap$Node[] → HashMap$Node`) with instance counts, retained
  bytes, and a proportional retention bar. The tab only appears when multi-hop
  holders are present.

- **Multi-hop upstream holders in Biggest Classes** — the holder breakdown now
  surfaces upstream classes up to 3 hops away (previously 2). A third O(n) pass
  (`level3_accum`) over level-2 holder classes enables 3-hop bubble-up; the
  `via_class` field on `HolderRow` is now `Vec<String>` (the full intermediate
  path) instead of `Option<String>`. Cache VERSION bumped to 11.

- **`category` field on `ClassRow` and `UnreachableClassRow`** — every class in
  the Biggest Classes list and Unreachable Objects section now carries a
  `category` string (`"jdk"`, `"framework"`, `"other"`, or any user-defined name)
  populated by the classifier at report-build time. The UI uses this field for
  accurate filtering; older reports without the field fall back to a regex
  heuristic for backward compatibility.

- **Dynamic category filter buttons** — the category filter toolbar is now fully
  data-driven: it shows exactly the categories present in the loaded report, user-
  defined category names (from `--category`/`--category-config`) appear as
  additional buttons alongside the built-in Other / Framework / JDK. The bar hides
  itself when all classes belong to a single category (no filter would change
  anything).

- **Category filter on System Overview histogram and Unreachable Objects** — the
  dynamic filter bar now appears on the System Overview class histogram and the
  Unreachable Objects section in addition to the existing Top Consumers coverage,
  so all class-level views support category filtering.

- **`heap` subcommand `--category` / `--category-config` support** — the cached
  analysis (`heap report`, `heap query`, `heap summary`, `heap histogram`) now
  accepts the same `--category NAME=PREFIX` and `--category-config PATH` flags as
  the top-level command, so cache-rebuild runs use the user's custom categories.

- **`--obj-graph` hot-path speedup** — the `capture_type_ref_and_obj_graph`
  inner loop (O(n×edges)) now uses a packed `u64` key and a Fibonacci-multiply
  integer hasher instead of SipHash on `(u32,u32)` tuples. Expected measurable
  reduction in wall time for large dumps when `--obj-graph` is active.

- **Drop 2+ `.hprof` files to compare** — the browser app now accepts multiple
  heap dump files at once (via drag-and-drop or file picker); it analyzes each
  sequentially via WASM and renders the full diff automatically, no CLI step
  needed. Per-file status rows show parse / load / analyze / report progress.

- **Richer diff view** — the multi-dump comparison now includes:
  - **Δ instances column** in the Growth Leaders, New Classes, Removed Classes,
    Leak Suspects, and Spike tables — instance-count delta alongside retained-heap
    delta, so both allocation growth and retention growth are visible at once.
  - **Growth Leaders — Heap Footprint** section — side-by-side `FlatTreemap`
    tiles comparing the baseline (r1) vs. final (rN) retained-heap distribution
    of the top growth classes, giving an immediate visual of where memory moved.

- **🔥 Flame view in Dominator Analysis** — a fourth view toggle ("🔥 Flame")
  in the Dominator Analysis section renders the immediate-dominator class data
  as an interactive `ZoomableTreemap` (treemap + flamegraph). Tile area equals
  dominated shallow heap; clicking zooms into a class subtree.

### Performance

- **~5 GB RSS reduction in `heap report` / MCP `load_dump` slow path** — two
  fixes combined bring `heap report` peak RSS from ~24.6 GB to ~19.5 GB on the
  34 GB reference dump:

  1. The `analyze_with_cache` slow path previously captured `hprof_offsets` (a
     2.56 GB `Vec<u64>`) during the main pass1 run AND immediately cloned a
     `Pass1Snapshot` (1.28 GB `IdMap` offsets), leaving all three alive
     simultaneously. Fix: pass1 runs with `capture_hprof_offsets = false` for
     the main analysis; a separate short pass1 run writes `offsets.bin` after
     analysis completes. Net cost: ~20–40 s extra wall time for the offsets pass.

  2. `analyze_to_report_inner_with_cache` previously held the forward CSR
     (~7–8 GB) through `compress_parent_pre` and then called `build_from_fwd`
     unconditionally. Fix: when `total_inb > 1B` and object-graph/field-stats
     modes are inactive, the fwd CSR is dropped before `compress_parent_pre`
     and `build_mat_scan` rescans the file for inbound edges instead.

  Measured on 34 GB reference dump (commit b5306da): 24.59 GB → **19.52 GB**
  peak RSS, wall time 16:15.

- **~0.5 GB RSS reduction in direct-path basic analysis on large dumps** — the
  forward CSR (`fwd_targets` + `fwd_offsets`, ~7–8 GB on a 34 GB dump) was held
  alive through `compress_parent_pre` even though the rescan-inbound path drops it
  immediately at the inbound dispatch that follows. The overlap created a peak where
  fwd CSR + `parent_pre` (~1.3 GB) + `rpo.dfn` (~1.3 GB) all coexisted.

  Fix: when all of `--mat-caches`, `--obj-graph`, `--field-stats`, and the
  retain-forward/inbound flags are inactive AND `total_inb > 1B` (confirms the
  rescan path), the fwd CSR is dropped right after `unreachable_retained` — before
  `compress_parent_pre`. Measured on 34 GB reference dump: 14.57 GB → **14.12 GB**
  peak RSS, wall time 14:08.

### Fixed

- **OQL: `SELECT *` in grouped queries is now an error** — previously accepted
  silently and produced undefined column output. Now returns a clear message:
  _"SELECT * is not supported in a grouped query; list columns explicitly"_.

- **OQL: `MIN` / `MAX` use `total_cmp` for NaN consistency** — NaN now
  consistently sorts last regardless of row order, matching the SQL expectation
  that `MIN`/`MAX` over an all-NaN group returns NaN as the sole survivor.

- **OQL: `VALUES` queries apply `OFFSET` before `LIMIT`** — previously `LIMIT`
  was applied to the pre-offset rows (effectively ignoring `OFFSET`). Now rows
  are drained by `OFFSET` first, then truncated by `LIMIT`.

- **Dead `⬡` and `⬡≡` buttons in diff/compare tables** — the pivot-to-dominator
  (`⬡`) and list-instances (`⬡≡`) buttons appeared in diff table class-name
  cells but did nothing: `PivotBtn` renders null when `HasDomDataCtx` is false
  (always the case in the diff view, which has no loaded WASM session), and
  `ListObjectsBtn` fires a `CustomEvent("inspect")` that no listener handles.
  Both are now removed from `SeriesTable`, `SpikeTable`, and `TpfgDiffTable`.
  The copy (⎘) and OQL (⌗) buttons remain — they work everywhere.


  single-dump HTML report lets users drag-and-drop two or more report JSON files
  and see the full diff rendered instantly, no CLI required. The diff covers
  Growth Leaders, New/Removed Classes, Transient Spikes, Suspect changes,
  TPFG changes, Triage Signal changes (new/resolved rules between dumps), and
  Leak Indicator deltas (DirectByteBuffer, anon classes, ThreadLocal null keys).

- **`dominatorof(x)` OQL function** — `SELECT dominatorof(x) FROM java.lang.String x`
  returns the immediate dominator of each object. The planner sets
  `needs.dominator_children = true` which routes the query through the full
  retained+dominator pipeline, so `idom[]` is available in `LateCtx`. Usable
  in any `SELECT` projection or `WHERE` predicate; works in the REPL, MCP
  `query` tool, and `heap query` CLI.

- **`compare_dumps` MCP tool** — compare two heap dump reports side by side
  directly from an MCP session: returns growth leaders (by Δ retained),
  new classes, and grown suspects with delta figures. Complements the existing
  `compare reports --format html` CLI.

- **Soft-reference retained total in References section** — both the HTML report
  and Markdown/CLI output now show "**X MB** only softly retained — would be
  freed under OOM pressure" for `Soft` reference groups, making it immediately
  clear how much memory the GC could reclaim if it needed to.

- **ThreadLocal pool spread surfaced in Threads section** — the HTML report and
  Markdown output surface the `ThreadLocalPoolAccumulation` signal data:
  per-pool-thread retained heap and the "spread" count (how many threads each
  carry a copy of the same leaked value).

- **Collection Retained Heap and Resource Handles sections in HTML report** —
  the HTML report now renders the `static_collections` and `resources` sections
  from the report model, surfacing static-field-anchored collection sizes and
  unclosed resource handles (zip streams, file channels, etc.) alongside the
  existing collection waste analysis.

- **`find_incoming_references_by_class` MCP tool** — given a fully-qualified
  class name, returns all inbound references to instances of that class grouped
  by source class, with aggregate counts and retained-heap totals. The
  histogram-investigation workflow MAT users reach for constantly ("what holds
  all these `String` instances?"), now available in a single MCP call.

- **6 new `get_report` MCP sections** — `gc-roots`, `classloaders`, `strings`,
  `packages`, `culprits`, `self-referential` — expose existing `Report` data
  under friendlier section names without requiring the caller to parse the
  giant `overview` or `top` blob.

- **6 exploration OQL named views** — `xml-dom-documents`, `fjp-task-queue`,
  `classloader-instances`, `big-decimal-instances`, `http-sessions`,
  `thread-pool-waiters` — surfaced in `list_views` output and cross-linked from
  relevant triage signal hints.

- **Off-Heap NIO panel redesign** (HTML report) — 8-bucket capacity histogram
  (from `<1 KB` to `≥16 MB`) with a stacked distribution bar, fragmentation
  risk card, and a "Top Buffer Owners" table showing the largest
  `DirectByteBuffer` instances with their dominator root-path chain.
  `LeakIndicators.nio_buffer_owners` carries the new owner records.
  Schema v15; `cache::VERSION` bumped.

- **Thread state overview and pool-group analysis** (HTML report) — the Threads
  section now shows a thread-state pie (RUNNABLE / WAITING / TIMED_WAITING /
  BLOCKED / NEW / TERMINATED) and groups threads by pool prefix (e.g.
  `ForkJoinPool.commonPool-worker-*`) with per-group aggregate retained heap.

- **Dominant retained class on `ThreadInfo`** — `thread_info.dominant_retained_class`
  names the single class responsible for the most retained bytes within each
  thread's retention subgraph.

- **Triage follow-up hints** — `ThreadLocalSpreadLeak`, `UnclosedResourceLeak`,
  and `ConnectionLeak` signal texts now include concrete next-step OQL snippets
  pointing at the named investigation views.

- **Track 2 triage rules**: `XmlDomNodeAccumulation`, `ForkJoinBlobAccumulation`,
  `ClassLoaderProliferation`, `HttpSessionAccumulation`, `BigNumberAccumulation`,
  `ConnectionPoolExhaustion`, plus threshold fixes for `ParserOutputAccumulation`
  (floor 32 MB → 8 MB), `ScheduledTaskAccumulation` (also matches
  `ForkJoinTask`), `ClassloaderLeak` (Warning fires at ≥ 5 loaders, not ≥ 10
  duplicate classes), and `SessionScopeLeak` (retained-bytes path for "few fat
  sessions").

- **5 additional triage rules** from the victorrentea gap-coverage analysis:
  `ShutdownHookThreadCount`, `StaticCacheGrowth`, `ReflectionProxyLeaks`,
  `SoftReferenceOverRetention`, `WeakHashMapValueLeak`.

- **JDK/App/All filter toggle** on the Biggest Classes table in the HTML report
  — filter the histogram to application-owned classes only, isolating user-code
  retention from JDK/framework noise.

- **`Report.waste_breakdown`** — unified "Where Is My Memory Going?" breakdown,
  one row per fired waste-source rule with its `recoverable_bytes`. Exposed
  in `heap report --section waste`, the MCP `waste` section, and the Markdown
  report. Grows automatically with new waste-category rules; no second
  hand-maintained list.

- **`Report.primary_culprits`** — the "who's actually responsible" answer,
  resolved once from `leaks.suspects` and shared by `Headline
  Retainer`/`Concentration`/`Dominant GC-Root Type` instead of each
  independently (and sometimes inconsistently) re-deriving it. Fixes the
  "Thread retains 79%, three redundant headlines" pattern: a nearby GC-root
  holder (e.g. a `Thread` whose stack frame merely transits a deeper
  structure) no longer out-ranks the real, deeper culprit, and the
  redundant `Dominant GC-Root Type` bullet is suppressed once the other two
  already name the same object. Schema v12. — the "who's actually responsible" answer,
  resolved once from `leaks.suspects` and shared by `Headline
  Retainer`/`Concentration`/`Dominant GC-Root Type` instead of each
  independently (and sometimes inconsistently) re-deriving it. Fixes the
  "Thread retains 79%, three redundant headlines" pattern: a nearby GC-root
  holder (e.g. a `Thread` whose stack frame merely transits a deeper
  structure) no longer out-ranks the real, deeper culprit, and the
  redundant `Dominant GC-Root Type` bullet is suppressed once the other two
  already name the same object. Schema v12.

- **`SelfReferentialClassAccumulation` triage rule** — names the specific
  class forming a recursive tree/chain (e.g. a `Node` type whose instances
  nest inside each other) once a meaningful share of its own instances and
  retained bytes are involved; `Report.self_referential_classes` exposes
  the same data directly. Unlike the existing class-agnostic
  `DeepRetentionChain` rule (gated on a 10,000-hop floor tuned for
  pathological cases), this fires on moderate-depth recursive structures
  and names the class. Schema v13.

- **User-extensible class categories** (`src/classify.rs`) — an ordered,
  first-match-wins classifier generalizing "JDK vs. non-JDK" into an
  open-ended registry. Built-ins: `jdk`
  (`java./javax./jdk./sun./com.sun./scala./kotlin.`) and `framework`
  (Hibernate/Spring/Netty/HikariCP/...). Users add their own via
  `.hprof-analyzer.toml`'s new `[[category]]` section or the repeatable
  `--category NAME=PREFIX` CLI flag; both evaluate before the built-ins.
  New "Classes by Category" table in System Overview, a "Biggest Non-JDK
  Classes" view, and a standalone `heap report --section categories` / MCP
  `categories` section. Schema v14.

- **`ThreadLocalPoolAccumulation` triage rule** — detects a `ThreadLocal`
  leak spread evenly across a worker pool (N pooled threads each
  accumulating their own copy of a never-cleared value), a pattern
  `ThreadPinning` structurally cannot catch since it only ever inspects the
  single worst thread.

- **MCP `load_dump` gains `collections`/`find_duplicates`/`full_analysis`/
  `categories` parameters** — these opt-in analysis flags were previously
  CLI-only; an MCP-driven session could never enable collection-waste
  analysis, duplicate detection, or custom categories. Found via an
  MCP/CLI flag-parity audit.

- **Synthetic-HPROF scenario test suite** (`tests/scenarios.rs` +
  `tests/common/heap_builder.rs`) — fast, in-process, no-JVM regression
  tests asserting the report *correctly names the responsible class*
  (via `primary_culprits`/`self_referential_classes`/triage signal ids),
  not just "doesn't crash." Runs under plain `cargo test`; see the file's
  doc comment for how to add a new scenario.

- **`Report.waste_breakdown`** — a unified "Where Is My Memory Going?"
  breakdown derived automatically from the triage `Rule` registry, one row
  per fired waste-source rule with a nonzero `recoverable_bytes` figure.
  Unlike `waste_summary` (a fixed, hand-assembled list), `waste_breakdown`
  grows automatically as new waste-category rules are added; no second
  hand-maintained list to keep in sync. Each row carries a `category`
  (`"Collection Capacity"` / `"Duplication"` / `"Per-Object Overhead"`),
  `rule_id`, `title`, `bytes`, and optional `anchor`. Nine triage rules
  now implement `waste_category`/`recoverable_bytes`:
  `OverCapacityCollections`, `ConstantValueArrays`, `BoxedPrimitiveBloat`,
  `DuplicateStrings`, `CharArraySlack`, `SparseObjectArrays`,
  `FixedPerObjectOverhead`, `DuplicatePrimArrays`, `TinyCollectionOverhead`.
  Schema v15; `cache::VERSION` bumped to 3.

### Fixed

- **OQL: `LIMIT 0` incorrectly set `truncated = true`** — a query like
  `SELECT * FROM Foo LIMIT 0` produced a result with zero rows but
  `truncated: true`, misreporting that rows were capped. Fixed: `LIMIT 0`
  clears `truncated` and does not enter the scan-limit early-stop path.

- **OQL: dot-method syntax on string literals** — `"hello".length()` and
  similar string-method calls on literal values now parse and evaluate
  correctly. Previously the parser required a variable alias on the
  left-hand side; literals were silently rejected.

- **OQL: VALUES executor — WHERE predicates, aggregates, `@rowAddress`** —
  three evaluation bugs in the `VALUES (…)` source:
  - `WHERE` predicates were ignored (all rows passed unconditionally).
  - Aggregate functions (`COUNT(*)`, `SUM(…)`) over a VALUES source produced
    wrong results or panicked.
  - `@rowAddress` projected `Null` instead of the row's virtual address.

- **OQL: window `LIMIT` not applied without `ORDER BY`** — `SELECT
  ROW_NUMBER() … LIMIT 10` with no `ORDER BY` clause skipped the LIMIT cap,
  returning all rows. Fixed by applying LIMIT in the no-ORDER-BY window path.

- **OQL: `PARTITION BY` on an unselected key crashed window evaluation** —
  `PARTITION BY` keys not present in the `SELECT` list caused a bounds
  panic inside `apply_window_functions`. Fixed by passing the hidden
  trailing sort/window key count and names through the window evaluator.

- **OQL: `HAVING` on an unselected `GROUP BY` key returned wrong groups** —
  `GROUP BY a HAVING a > 5 SELECT COUNT(*)` (where `a` is not selected)
  evaluated the HAVING predicate with an empty key slice, letting all groups
  pass. Fixed by retaining the raw key vector alongside finalized rows in
  `join_retained_group_by`.

- **OQL: scan-path aggregate queries ignored `--reachable-only`** —
  queries with `WHERE`/`EXISTS`/expressions that force the `SingleScan` path
  (bypassing the fast `HistogramOnly` path) accumulated results over **all**
  objects, including GC-unreachable ones. `COUNT(*)` and `SUM(@usedHeapSize)`
  therefore disagreed with the histogram-backed equivalents on the same dump.
  Fixed: the scan now captures each visited object's dense index into a
  sidecar; after DFN computation, `recompute_agg_from_reachable` rebuilds the
  aggregate from only the reachable subset (supports `COUNT`, `SUM`, `AVG`,
  `MIN`, `MAX` over `@usedHeapSize` or constant expressions; unsupported
  expressions fall back to the all-objects result unchanged).

- **Gross retained churn displayed raw bytes with a doubled minus sign** —
  `gross_shrink_retained` is already negative in the data model; prepending the
  `−` sign produced `−-35583696 B` instead of `−33.9 MB`. Fixed with
  `Math.abs()` before formatting, in both the verdict sentence and the bullet
  list.

- **`compare_dumps` MCP tool ran both analyses sequentially** — both heap
  analyses now run concurrently via `tokio::try_join!`, cutting wall-clock time
  roughly in half when both dumps need a fresh analysis.

- **HTTP query server returned 400 for internal errors** — serialization
  failures and other server-side errors now return HTTP 500; only
  bad-request errors (invalid OQL, missing parameters) return 400.

- **HTTP query server re-parsed the plan on every cache hit** — `store_plan`
  was called even when the plan was already cached (returned as `prebuilt`),
  causing a redundant parse+plan pass. Fixed: `store_plan` is skipped when
  `prebuilt.is_some()`.

- **`ShutdownHookAccumulation` triage rule fired on every web-server JVM** —
  path 2 (detect `ApplicationShutdownHooks` class present) had no retained-heap
  guard, so any web server process that registers even one shutdown hook
  triggered the rule. Now requires at least 1 MB retained by the thread set
  before firing.

- **OQL: `FROM ENTRIES` failed in the full analysis pipeline** —
  `eliminate_dead_needs` was clearing `plan.needs.ref_walk` for
  `FROM ENTRIES` queries because `EntriesExpand` was not listed as a
  ref-walk consumer. Additionally, `arm_refwalk` did not collect backing-array
  field names from built-in collection descriptors for `FROM ENTRIES` sources.
  Both gaps fixed; `FROM ENTRIES` now works in `heap report` / `load_dump`
  as well as `heap query`.

- **Holder-computation window too narrow** — the `top_n * 2` window used when
  building holder breakdowns in `biggest_classes` was insufficient for classes
  where many instances are held by a single owner; widened to `top_n * 3`.

- **`Concentration` fired redundantly when `HeadlineRetainer` already named the
  same class** — suppressed when the concentration culprit matches the headline
  retainer to eliminate duplicate triage noise.

- **`static-field-anchor` headline didn't name the holding class** — the
  anchoring `Class#field` was present in the supplemental data but not included
  in the rule's headline text; now rendered as "held by `ClassName.fieldName`".

- **`Concentration` fired even without `--collections`** — concentration is
  computed from collection attribution data that requires `--collections`; the
  rule now silently skips when collection data is absent.

- **Back-button navigation broken in single-page app** — hash-based navigation
  pushed duplicate history entries; fixed with `replaceState` for same-hash
  transitions and a `Self-Referential Clusters` sub-section added to the nav.

- **Analysis (Quick) button description was misleading** — the button didn't
  note that collection detection (`--collections`) is disabled in Quick mode;
  now shows an explanatory note.

- **`Node`/`Simple`-style classes invisible in Biggest Classes and "Who
  Holds This Class?"** — six holder/dominator-visibility bugs (BUG-1
  through BUG-6) meant a class whose instances are always held by some
  other object (rather than directly by a GC root) was invisible in
  `biggest_classes` no matter how much heap it collectively retained, and
  had no holder breakdown. Regression-tested in `tests/bug_reproducers.rs`.

- **`jsonify`'s HPCA cache-file version check was hardcoded and drifted
  from `cache::VERSION`** — bumping the on-disk cache format version broke
  `offsets.bin` reads silently (empty result, not an error) against any
  freshly-written cache. Now references `cache::VERSION` directly.

- **`cache::VERSION` had never been bumped since the disk-cache mechanism
  was introduced**, despite multiple report-model/triage changes landing
  since — meant a correct code change could silently appear to have no
  effect when tested against an already-cached dump. Bumped to 2 to cover
  this session's cumulative changes; see the new "Disk cache gotcha" note
  in `CLAUDE.md`.

## [0.3.2] — 2026-10-19

Several items in this release were cherry-picked from
[Pigsy-Monk/hprof-analyzer](https://github.com/Pigsy-Monk/hprof-analyzer/)
and are marked *(PM)* below.

### Added

- **`jsonify(x [, depth])` OQL function** — expands any heap object into a
  JSON tree up to `depth` levels deep (default 3). Cycles, depth cuts, and
  budget cuts are annotated with `@notExpanded`. Available in the REPL, MCP
  `query` tool, and `heap query` CLI. Requires `offsets.bin`. Not available
  in the web version. Object-read infrastructure cherry-picked *(PM)*.

- **`s[n]` / `s[a:b]` array subscript and slice** — `SELECT s[0] FROM int[] s`
  returns element at index 0; `s[1:4]` returns a JSON array. Requires
  `offsets.bin`. Not available in the web version.

- **`heap load` / `load_dump` write `offsets.bin`** — byte offset of every
  object written to `<dump>.hprof-cache/<hash>/offsets.bin`; `.hprof.gz`
  files also get a seekable block index (`gz_index.bin`). Enables `jsonify`
  and array subscript without re-scanning.

- **`inspect_object` / `heap inspect` show field values** — actual field
  values from the dump file, not just sizes.

- **`heap query --all` / MCP `query` `all=true`** — bypass GC-reachability
  filtering; useful for dumps taken without `:live`. *(PM)*

- **`@index` / `@class` attribute aliases** — aliases for `@objectId` /
  `@displayName`, matching `jsonify` compact-ref output keys.

- **`hprof-analyzer check-redacted <INPUT>`** — exits 0 if the dump contains
  the redaction marker, 1 otherwise, 2 on I/O error.

- **`hprof-redact --check <INPUT>`** — same check in the standalone binary.

- **`detect-secrets` scans JVM symbol table strings** — `STRING_IN_UTF8`
  records (annotation values, `@RequestMapping` paths, JDBC URLs, etc.) are
  now scanned alongside heap strings. *(PM)*

### Fixed

- **`heap query` / MCP `query` reachability filter was broken** — opts
  mismatch caused `reachable_only=false` regardless of the flag.

- **Cross-phase queries dropped unreachable rows incorrectly** —
  `filter_result_by_src` was applied even when `reachable_only=false`.

- **`heap query` ignored `--reachable-only`** — flag was not threaded into
  `arm_row_capture`.

- **`LIMIT` not consumed by the scan** — `plan.scan_limit` was set but never
  read; `LIMIT N` only trimmed post-scan instead of stopping early.

- **`pass2` inbound-CSR rescan path dropped edges** — CSR rebuild bug caused
  silently omitted edges, producing incorrect retained-size and dominator results.

- **`cvec` ignored the requested deflate level** — always used level 6.

- **`redact --complete`: annotation literals and Spring EL expressions now
  zeroed** — non-structural `STRING_IN_UTF8` entries are zeroed; structural
  names (class, field, method, source file) are preserved. *(PM)*

- **`pass2::fill_heap` pegging one core on clustered heap addresses** —
  stagnation guard added to interpolation search; falls through to binary
  search when a probe fails to halve the range. *(PM)*

- **Unreachable-forest dominator pass auto-skipped above 500 000 unreachable
  objects** — shows shallow-by-class instead; `--full-analysis` forces the
  full pass. *(PM)*

- **MAT `.threads` file now matches Eclipse MAT exactly** — real addresses,
  complete locals list, correct empty-frame placeholder. *(PM)*

- **Unreachable class objects have their own shallow size** — previously
  bucketed incorrectly in the Unreachable Objects histogram. *(PM)*

- **Alias histogram rows folded into one `ClassImpl`** — duplicate entries
  and incorrect retained totals in the MAT class cache are fixed. *(PM)*

- **`FROM OBJECTS <array>` queries served from the resident cache.** *(PM)*

- **Server refuses dump re-reads by default; `--allow-rescan` opt-in.**
  `--no-rescan` kept as a deprecated no-op. *(PM)*

- **Six misleading report renderings corrected.** *(PM)*

- **`graph.bin` forward targets stored as a chunked container** — reduces
  peak RSS when building large MAT caches. *(PM)*

- **Inbound CSR read at point of use, not up front** — cuts resident memory
  for queries that never touch inbound edges. *(PM)*

- **From-cache path no longer materialises the whole graph cache.** *(PM)*

## [0.3.1] — 2026-10-02

### Added

- **Browser UI: `?file=<url>` query parameter.** Opening the browser UI with
  `?file=<url>` auto-loads without user interaction. A URL ending in `.hprof`,
  `.gz`, or `.zip` is fetched and loaded via WASM; any other URL is treated as
  a server base URL and auto-connected. Enables plugin-launched workflows such
  as `hprof-analyzer server dump.hprof` opening
  `https://parttimenerd.github.io/hprof-analyzer/?file=http://127.0.0.1:7070`.

### Changed

- **`hprof-redact` moved to its own workspace crate (`crates/hprof-redact`,
  `publish = false`).** The binary no longer appears in `cargo install
  hprof-analyzer`; it is built and distributed exclusively by CI.

- **MCP: `get_summary` tool removed.** It was redundant with the `load_dump`
  response, which now embeds a ready-to-run OQL query for the top leak suspect.
  Agents should call `get_report({section:"triage"})` or `get_report({section:"leaks"})`
  instead.

- **MCP: `get_report({section:"top-classes"})` default limit reduced from 20 to 10.**
  Each top-classes row carries holder breakdown data, making 20 rows
  disproportionately large. Pass `limit` explicitly for more rows.

- **MCP: dominator tree width capped at 20 children per node in leaks section.**
  Previously a single node with thousands of children could produce multi-MB
  responses. Truncated nodes carry `{"_truncated":true,"_omitted":<n>}`.

- **MCP: `get_report` section routing clarified.** Tool description now
  explicitly separates "simple question" sections (`top-classes`, `top-objects`,
  `overview`, `threads`) from "leak investigation" sections (`triage`, `leaks`,
  `retainers`, `dominators`), reducing unnecessary `triage` calls for histogram
  lookups.

## [0.3.0] — 2026-09-09

### Added

- **Lean redaction mode (new default for `hprof-redact`).** `RedactMode::Lean`
  is a single-pass redactor that zeroes all primitive array element data
  (`byte[]`, `char[]`, `int[]`, `long[]`, etc.) while copying `INSTANCE_DUMP`
  and `CLASS_DUMP` bodies verbatim. No class-field map is built; no HashMap is
  allocated. Use when throughput matters and leaking scalar fields (e.g.
  `String.hash`) is acceptable.

- **Complete redaction mode (opt-in via `--complete`).** `RedactMode::Complete`
  is the original two-pass mode, renamed and made opt-in. It zeroes all
  primitive values everywhere: array elements, scalar instance fields, and
  CLASS_DUMP static values. Use when the strongest privacy guarantee is needed.

- **`redact-bin` Cargo feature.** Minimal dependency set for the standalone
  `hprof-redact` binary (`dep:zip` + `dep:tar` only). Excludes clap, tokio,
  reedline, rmcp, scraper, ureq, self-replace, crossterm, anyhow, and bincode.
  Keeps the binary under 1 MB on all platforms.

- **`hprof-redact` binary now defaults to lean mode.** Pass `--complete` for
  full two-pass redaction. Progress output is suppressed when writing to stdout
  (piping-friendly).

- **MCP `redact` tool: optional `complete` parameter.** `complete: false`
  (default) uses lean mode; `complete: true` uses complete mode. The result
  message describes what was zeroed vs. preserved.

- **WASM: `redact_with_progress(data, name, mode, cb)`.** The `mode` parameter
  accepts `"lean"` or `"complete"`. Previous callers without the parameter must
  be updated.

- **Browser: Redact modal.** The Redact button opens a dialog to choose lean
  vs. complete mode before downloading the redacted dump.

- **ZIP streaming in `open_zip` / `open_zip_bytes`.** ZIP input now streams
  the decompressed HPROF content on-the-fly instead of buffering the entire
  decompressed file in memory (same `Box::leak + transmute` pattern as the
  existing tar path).

### Fixed

- **`copy_bytes` heap allocation eliminated.** The inner copy loop previously
  allocated a `vec![0u8; 65536]` per call. Now delegates to `copy_exact` which
  uses a stack `[u8; 4096]` buffer.

## [0.2.2] — 2026-09-04

### Added

- **`redact` subcommand and `hprof-redact` standalone binary.** Zeroes all
  primitive field values and array element data (char[], byte[], int fields,
  etc.) while preserving the complete object graph (class/field names, object
  IDs, reference links). Output is readable by hprof-analyzer, Eclipse MAT,
  and jhat. Accepts `.hprof`, `.hprof.gz`, `.hprof.zip`, `.tgz` input; output
  format is inferred from extension.

- **Redaction marker record (tag `0xDE`).** Redacted dumps carry a
  `REDACTED\x01` top-level record so hprof-analyzer can detect them and show
  a "Redacted dump" info banner in reports. Old tools skip the record cleanly.

- **`redacted_input: true` in JSON reports.** When a redacted dump is loaded,
  the report JSON includes `redacted_input: true` (mirrors `truncated_input`).
  Duplicate-string and collections analyses are skipped (they return
  meaningless all-zero results on zeroed data).

- **In-memory ZIP support for `HprofSource::Bytes`.** WASM and test code can
  now pass `.hprof.zip` bytes directly; the ZIP is decompressed in-memory
  without a temporary file.

### Fixed

- **Redactor handles `HEAP_DUMP_INFO` sub-records (tag `0xFE`).** The
  sub-record was previously unhandled, causing the heap-segment loop to
  desynchronize and corrupt or truncate output for dumps containing multiple
  heap segments with info records (Android, some HotSpot dumps).

- **Unknown sub-tag drains remaining segment bytes.** Previously an unknown
  sub-tag caused a silent early exit from the segment loop, leaving the
  outer stream desynchronized. Now remaining bytes in the segment are consumed
  before breaking, so subsequent top-level records parse correctly.

- **Conservative zeroing for unknown-class instances.** Instance blobs whose
  class is not in the field-type map (e.g. class was in a skipped segment) are
  now zeroed entirely rather than copied verbatim, preventing data leakage.

- **Redactor no longer over-reads instance blobs.** Added a `written >=
  data_len` guard that stops field processing if accumulated field sizes
  exceed the reported blob size; tail bytes are zeroed rather than copied.

## [0.2.1] — 2026-09-03

### Added

- **Setup & Usage modal in the browser UI.** Clicking "Setup & Usage" in the
  footer opens a modal with install instructions (Homebrew, Cargo, prebuilt
  binary), CLI quick reference, and MCP setup for Claude Code, Cline, and
  Claude Desktop. All code blocks are syntax-highlighted (shell and JSON).

- **Collapsible install panel on the browser landing page.** "— or install it
  locally (and with coding agents) —" expands to show CLI install tabs and AI
  integration cards inline, without leaving the page.

- **OQL syntax highlighting in the browser shell.** Both the sidebar query
  preview (HTML spans) and the xterm.js terminal input (ANSI codes) now
  highlight keywords, strings, numbers, identifiers, and `--` comments.

- **Shell and JSON syntax highlighting in setup guide code blocks.** Shell
  commands are tokenised into command/subcommand/flag/string/path/comment
  classes; JSON config blocks highlight keys, string values, keywords, and
  numbers. Both follow the page's light/dark theme.

- **Sample dump cards always visible on the landing page.** Sample dumps
  (mnemonics, scala-doku, philosophers, gauss-mix) are shown at all times;
  cards are grayed out when the server does not serve the files (e.g. local
  `file://` open) and become clickable once probed as available.

- **`mat caches` in CLI usage guides.** The setup modal, install panel,
  and README quick reference now include `hprof-analyzer mat caches dump.hprof`
  as a key command.

### Fixed

- **MCP: OQL alias `AS RETAINED` conflicted with reserved keyword.** All
  generated queries (examples, `get_summary`) now use `AS ret` / `AS ret_bytes`
  instead of `AS retained` / `AS RETAINED`.

- **MCP: `browse_dominators` / `query` responses had a trailing `/* HINT */`
  comment** that broke `json.loads()` for every model calling the tool. The
  hint is now in a `_hint` JSON field.

- **MCP: `get_report` now exposes all 17 report sections** with documentation
  updated to match actual JSON field names.

- **MCP: named queries use `@objectId AS idx`** instead of `@objectAddress`,
  so results plug directly into `browse_dominators` / `inspect_object` without
  address conversion.

- **CLI: `heap cache-list` now accepts a `.hprof` file path** (previously
  failed when passed a file rather than a directory).

- **MCP: leak detection fixed for small/medium heaps.** `load_dump` now embeds
  the top-5 suspect list in its response; `NEXT STEPS` now point to
  `get_report({section:"leaks"})` as the first action rather than the OQL
  `leak-suspects` view, which has a >10 MB threshold and returns 0 rows on
  small/medium heaps.

### Changed

- **OQL footguns documented:** glob patterns do not match inner classes
  (`ZipFile*` misses `ZipFile$Source` — use exact name or `INSTANCEOF`);
  `retained` / `RETAINED` column alias conflicts with `AS RETAINED SET`;
  `@objectId` is 0-based while `obj_index_1based` from `get_report` is 1-based.

- **MCP `get_report` description** updated: calls it "BEST TOOL for finding the
  leak / why OOM", explains single vs. group suspect JSON structures, and
  clarifies that the `leak-suspects` OQL view has a >10 MB threshold.

- **README "Browser mode" section removed.** Content was stale and duplicated
  the "Try it in the browser" section above it.

## [0.2.0] — 2026-08-10

### Added

- **MCP server.** Exposes heap analysis via the Model Context
  Protocol so Claude Code, Cline, Claude Desktop, and any other MCP-compatible
  AI assistant can load and analyze heap dumps interactively. Tools: `get_session_info`,
  `get_oql_docs`, `load_dump`, `get_summary`, `get_histogram`, `get_report`, `query`,
  `browse_dominators`, `inspect_object`. The server is stateful — `load_dump` must be
  called first, after which all other tools use the same session. Optionally pre-load
  a dump with `hprof-analyzer mcp --dump heap.hprof`.

- **`heap` subcommand group.** Every MCP tool is also a CLI command for scripting
  and LLM-driven workflows:
  ```
  hprof-analyzer heap summary <dump>
  hprof-analyzer heap histogram <dump> [--limit N] [--json]
  hprof-analyzer heap report <dump> [--section leaks|top|threads|overview|all] [--json]
  hprof-analyzer heap query <dump> --oql "..." [--json]
  hprof-analyzer heap browse <dump> [--index N] [--depth D] [--width W] [--json]
  hprof-analyzer heap inspect <dump> --index N [--json]
  hprof-analyzer heap docs [--topic syntax|attributes|examples|workflow|all]
  hprof-analyzer heap load <dump> [--with-graph]
  hprof-analyzer heap cache-list [<dump>]
  hprof-analyzer heap cache-clear <dump>
  ```
  Output is human-readable text by default; `--json` for machine-parseable output.

- **Disk cache.** The first analysis of a dump writes a cache to
  `<dump>.hprof-cache/<hash>/` (5–15 min, 70–400 MB). Every subsequent call for
  the same dump loads in ~1 s. Cache is content-addressed (first 64 bytes + file
  size + mtime) and busts automatically on dump changes. Add `--with-graph` on the
  first load to cache the reference graph for OQL `@inbounds`/`@outbounds` traversal
  (adds 200–600 MB).

- **Homebrew tap.** Install via:
  ```sh
  brew tap parttimenerd/hprof-analyzer
  brew trust parttimenerd/hprof-analyzer
  brew install hprof-analyzer
  ```
  A rolling nightly formula tracks every push to `main`; a stable versioned formula
  is published on each tagged release.

- **Holder breakdown in HTML report.** The Biggest Classes section now shows
  a collapsible "Held by (immediate dominators)" widget. For each top class,
  it lists the immediate-dominator classes (with instance count and retained
  size) and their own immediate dominators (level 2), making it easy to
  answer "which classes are keeping all these HashMaps alive?" without
  leaving the Top Consumers section. Computed via two O(n) passes over all
  objects after the class ranking is built; capped at 10 holders per class
  and 10 level-2 entries per holder.

- **`holder_chain` on biggest objects.** `ObjRow` now carries up to 2
  immediate-dominator class names toward the GC root, available in the JSON
  model for tooling that consumes the report programmatically.

- **Truncation resilience.** Truncated dumps, corrupt gzip streams, and
  malformed heap records all produce a partial report with a `truncated_input`
  warning rather than a crash or error exit. Corrupt length fields are capped
  before allocation to prevent OOM. Validated with a proptest fuzzing suite
  (8 suites × 500 cases) and a 10 000-iteration prefix-fuzz campaign.

- **`.tar.gz` / `.tgz` input support.** Heap dumps packaged as gzip-compressed
  tar archives are accepted everywhere a plain `.hprof` or `.hprof.gz` is —
  CLI, `diff`, `server`, `query`, and `mat` subcommands. Streamed on-the-fly;
  no decompression to disk required.

- **Android ART and IBM J9 support.** All HPROF sub-tags from Android ART
  (`ROOT_INTERNED_STRING`, `ROOT_DEBUGGER`, `ROOT_VM_INTERNAL`, `ROOT_JNI_MONITOR`,
  `PRIM_ARRAY_NODATA_DUMP`) and IBM J9 (`ROOT_SYSTEM_CLASS`) are now parsed
  correctly. Previously these produced `unknown heap sub tag` errors and aborted.

- **Interactive Object Graph Explorer.** Force-directed graph view for leak
  suspects and dominator tree nodes, powered by d3-force. Includes Inspector
  integration, neighbor dimming, and edge labels.

- **Heap Inspector panel.** Click-through from any object to see its fields,
  inbound references, retained size, and per-field value scan (top instances by
  retained size).

- **ThreadLocal Analysis section** in Markdown reports, plus Collection Waste
  Budget section with TOC.

- **`--field-stats` flag** for per-class reference-field null/non-null/retained
  breakdown.

- **WASM memory optimizations.** Compressed `shallow`/`retained`/`fwd_targets`
  arrays and a `run_fast_analysis_with_progress()` path that skips the retained
  pass — enables large dumps to load in-browser without OOM.

### Changed

- Holder breakdown is omitted from the plain Markdown renderer (it is
  present in the JSON model and HTML report only).

### Fixed

- `inspect_object` no longer panics when called with `with_graph=true` if
  the inbound CSR was not cached (the graph cache stores forward edges only;
  a bounds-check now guards the inbound lookup).

- All scan loops in pass 1, pass 2, and the field-decode layer now treat
  `InvalidData` (corrupt sub-tag, segment overrun, oversized array) identically
  to `UnexpectedEof` — stop scanning and emit a partial report instead of
  propagating a hard error.
- Saturating arithmetic throughout shallow-size helpers, collection-waste
  calculations, and array byte-length computations prevents integer overflow on
  file-derived values.
- Numerous HTML report display fixes: number formatting, percentage rendering,
  exact-byte tooltips, table overflow, column truncation.
