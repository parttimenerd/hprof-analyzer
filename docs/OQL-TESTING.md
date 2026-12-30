# OQL testing: corpus, oracles, SQLite reference

Layers 1-4 of `bug-hunt/adversarial/REGIMEN.md`, cheapest first. Everything runs on synthetic
dumps built from JSON specs (`tests/common/llm_dump.rs`), no JVM needed. Build and run on the
ThinkStation (see CLAUDE.md), e.g.

```
cargo test --profile fast --features native --test oql_oracles
cargo test --profile fast --features native --test oql_sqlite_diff
cargo test --profile fast --features native --test oql_exportdb_diff
cargo test --profile fast --features native --test oql_spec_cases      # layer 1 (hand-computed rows)
```

| Test file | What it checks | Specs |
|-----------|----------------|-------|
| `tests/oql_spec_cases.rs` | hand-computed rows, 5 strategies (`tests/fixtures/oql_cases/*.json`) | many |
| `tests/oql_oracles.rs` | ~1.2k generated queries per spec judged by expectation-free oracles + spec ground truth | `items`, `reachability`, `rich`, `rich8` (jdk8 strings) |
| `tests/oql_sqlite_diff.rs` | the same query in OQL and in SQLite over a table built from the spec | `rich` (reachable / all) |
| `tests/oql_exportdb_diff.rs` | OQL vs hand-translated SQL on the file `heap export-db` writes | `rich` |

## The generator (`tests/common/oracle_model.rs`)

A small AST (`IntE`, `StrE`, `Pred`) over class `app.Item` (`name:str, qty:int, price:long,
next:ref`; `price` is unique, so it is a row key and a tie-breaker that does not depend on heap
order). Each node renders to OQL, renders to SQL and **evaluates over the spec with SQL NULL
semantics** (`Model::from_spec`), so every generated predicate / expression has a ground-truth
answer. Paths of 0-3 hops through `next` give NULLs (null links) and cycles. The generator is
seeded (`Rng`, xorshift; no external crate), so the query set is stable between runs.

Specs: `tests/fixtures/oql_cases/{items,reachability}.json` (reused) and
`tests/fixtures/oql_oracles/rich.json` (21 items: null names / links, duplicate Strings, shared
`byte[]`, Latin-1 / BMP / non-BMP text, cycles incl. a self loop, 5 unreachable items; the `rich8`
variant is the same data with jdk8 `char[]` Strings).

## Oracles (`tests/common/oracle_checks.rs`, orchestration in `tests/oql_oracles.rs`)

Every query is run under the five strategies (scan, cached, batched/escalated, scan `--all`,
cached `--all`), many `--query` flags per process (a failing batch is bisected to find the
guilty query; a failure that vanishes when split is reported as `batch_interaction`). The
oracle names below are what the allowlist groups by.

| Oracle | Property |
|--------|----------|
| `diff` | all strategies agree (default vs `--all` only differ when the spec has unreachable objects); crashes / hangs count |
| `batch_inv`, `shuffle_det` | same result in another batch composition / alone / with retained-size mates; same result when the heap objects are emitted in another order |
| `gt_count`, `gt_proj`, `gt_expr`, `gt_agg`, `gt_filter_agg`, `gt_group`, `gt_distinct`, `gt_order_limit`, `gt_setops`, `gt_union3`, `gt_union_limit`, `gt_window`, `gt_in_subquery`, `gt_join_*`, `gt_paths`, `gt_text` | absolute: the engine matches the answer computed from the JSON spec (3-valued logic, NULL ordering accepted either way) |
| `norec_*`, `tlp` | `COUNT WHERE p` = `SUM(CASE WHEN p ..)` = `COUNT(CASE ..)` = `COUNT(*) FILTER`; `p` + `NOT p` + unknown = all (via a `CASE` partition) |
| `mono` | AND never increases, OR never decreases, inclusion-exclusion |
| `predalg_*` | De Morgan, double negation, commutativity, distributivity, absorption, identities, `IN` / `BETWEEN` / `IS NULL` / `LIKE` rewrites select the same rows |
| `agg_*`, `group_alias`, `distinct_groupby` | aggregates decompose over groups, AVG = SUM/COUNT, MIN/MAX = `ORDER BY .. LIMIT 1`, `COUNT(DISTINCT)`, GROUP BY alias, DISTINCT = GROUP BY |
| `page_concat`, `order_reverse`, `limit_prefix` | pagination reassembles the ordered result, reversed ORDER BY reverses, `LIMIT n` is a prefix |
| `set_*`, `distinct_is_set` | UNION = DISTINCT(UNION ALL), EXCEPT + INTERSECT = DISTINCT A, commutativity |
| `win_stable` | window columns do not change with extra columns / ORDER BY / LIMIT |
| `proj_*`, `extra_col_*` | projecting / permuting / renaming select items, an extra `@usedHeapSize` / `@retainedHeapSize` column |
| `sub_*` | FROM-subquery, CTE (also with an unused second CTE), `IN (SELECT @objectAddress ..)`, EXISTS rewrites equal the plain query |
| `path_vs_manual`, `reachability`, `retained_ge_used`, `text_substring` | paths = manual lookups; reachable + only-unreachable = `--all`; retained >= shallow; substring / concat identities |

A query rejected cleanly (parse / plan error) is skipped and counted; a crash ("internal
error") or a timeout is a `diff` failure.

## Baseline allowlists (known bugs)

`tests/fixtures/oql_oracles_known.txt`, `oql_sqlite_known.txt`, `oql_exportdb_known.txt` hold one
`<spec>::<oracle>::<query>` per line (`#` comments). The test passes while exactly those keys fail;
it FAILS when a new key fails (a new bug) or an allowlisted key now passes (a fix landed: delete
the line). Keep the lines grouped under a comment naming the suspected bug: that list is the
work-list for the next fixer round.

Regenerate after changing the generator or after a fix round:

```
ORACLE_REGEN=1 cargo test --profile fast --features native --test oql_oracles -- --nocapture \
  | grep '^ALLOW|' | sed 's/^ALLOW|//' | sort
```

`ORACLE_SCALE=n` multiplies the number of generated checks (default 1; failures are keyed by the
generated text, so changing the scale changes the keys).

## SQLite reference (`tests/oql_sqlite_diff.rs`)

The spec's objects are loaded into `item(id, qty, price, name, next_id)` (NULL for null links /
names); paths become correlated sub-selects. Templates (projection, aggregates, GROUP BY / HAVING,
DISTINCT, ORDER BY .. LIMIT .. OFFSET, UNION / INTERSECT / EXCEPT, windows, CTE, FROM-subquery,
`IN` / `EXISTS`, `CASE`, `JOIN (VALUES ..)`) are instantiated in both dialects and compared as
multisets (or ordered when the ORDER BY is total). Documented dialect differences are skipped
in `dialect_skip`: SQLite `upper()` / `lower()` fold ASCII only. Other known differences
(`/` is float division in OQL and is therefore not generated; `LIKE` is made case-sensitive with
`PRAGMA case_sensitive_like`) are handled in the generator.

## `heap export-db` reference (`tests/oql_exportdb_diff.rs`)

`tests/fixtures/oql_exportdb_pairs.txt` holds `name ||| ordered|unordered ||| OQL ||| SQL` lines. The
SQL is a translation (written by an LLM from `docs/sqlite-export.md`) that runs on the SQLite
file produced by the real `heap export-db` for the same dump; OQL runs with `--all`. A mismatch is
an OQL bug, an export bug (a column populated wrongly) or a bad translation. To add a pair, append
a line and run the test.

## Adding cases

* A **hand-computed case**: append to a `tests/fixtures/oql_cases/*.json` file (see the header of
  `tests/common/spec_cases.rs`); mark `xfail` when it is a known bug.
* A **new oracle**: write a `fam_*` function in `tests/common/oracle_checks.rs` that registers
  queries with `reg.q(text, ordered)` and a check with `reg.add("oracle_name", key_query, queries,
  |env| ...)`; the closure reads results with `env.t(Mode::Def | Mode::All, query)?` (a rejected
  query yields `Stop::Skip`) and returns `fail("...")` with the data. Call it from `build`.
* A **new spec**: add a JSON file and a `#[test]` calling `run_spec` in `tests/oql_oracles.rs`.
