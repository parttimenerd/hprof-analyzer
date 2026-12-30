# hprof-analyzer

Rust CLI + MCP server for Java heap dump analysis. Investigates OutOfMemoryErrors and memory leaks in JVM applications by parsing `.hprof` files.

## MCP Server

The `hprof-analyzer` MCP server is the primary tool for heap dump analysis. Register it with:

```bash
claude mcp add hprof -- hprof-analyzer mcp
```

**Use the hprof-analyzer MCP whenever:**
- The user mentions a `.hprof`, `.hprof.gz`, or `.hprof.zip` file
- The user asks about a Java OutOfMemoryError or memory leak
- The user wants to analyze JVM heap memory, object retention, or GC roots
- The user mentions Eclipse MAT, jmap, heap histogram, or dominator tree
- The user wants to find what is retaining memory or causing OOM in a Java app
- The user wants to redact a heap dump before sharing it

**Standard workflow:**
1. `get_session_info` — check if a dump is already loaded
2. `load_dump({path: "/absolute/path/to/dump.hprof"})` — first load takes 5–15 min, repeat loads ~1 s
3. `get_report({section: "triage"})` — severity-tagged signals, fastest diagnosis
4. `get_report({section: "leaks"})` — root paths + dominator tree per suspect. When a suspect carries `owner_static_class`/`owner_static_field`, that static field is the real leak root (report it, not a transient `Thread` dominator).
5. `query({oql: "top-retained-by-class"})` — confirm which class dominates memory

**Graph traversal primitives (iterative exploration):**
- `get_dominator_path({object_index: N})` — walk `idom[]` from object to GC root (retention chain). Always available.
- `get_outbound_references({object_index: N})` — forward edges: what does this object reference? Requires `with_graph: true`.
- `get_retained_set({object_index: N})` — dominator subtree: what would be freed if this object were collected? Optional `class_filter`.
- `inspect_object({object_index: N})` — shows class + up to 20 inbound referrers (always works)
- `find_incoming_references({object_index: N})` — **full** inbound list from the CSR; requires `load_dump({with_graph: true})`. No significance floor — all referrers visible.
- `find_incoming_references_by_class({class_name: "..."})` — aggregate inbound refs to all instances of a class grouped by source class.
- `browse_dominators({object_index: N})` — walk the dominator tree downward from a node.

**Stale-index guard:** every response carries a `session_epoch` (bumped on
each `load_dump`). Indices (`object_index` etc.) from a previously loaded dump
are invalid after a reload — pass `expected_epoch` on index-taking tools to
fail fast instead of silently reading the wrong object.

**Truncated dumps:** a plain `.hprof` that ended mid-record is REFUSED with a
⚠ DUMP IS TRUNCATED error; use `load_dump({force: true})` / `heap <cmd> --force`
to accept the partial data (gzip/zip inputs stay lenient).

**For sharing a dump:** `redact({input: "...", output: "...-redacted.hprof"})`
zeros primitive values while preserving the object graph — use lean mode for
suspect-preserving redaction (lean's leak suspects match the original dump
byte-for-byte; complete mode alters dominator/retained structure and is
marked as unsafe for structural analysis).

## Build

Build/test locally (`cargo build --release --features native`); builds are incremental and fast.

**Disk cache gotcha:** `heap report`/`heap summary`/MCP `load_dump` all read from a per-dump on-disk cache (`<dump>.hprof-cache/`), and `Report.triage` is computed ONCE and cached as part of the serialized report — it is NOT re-evaluated on every read. If you change triage-rule logic, a new report-model field's population, or anything else that alters what `build_model`/`evaluate_triage` produce WITHOUT changing the raw array format, you must bump `VERSION` in `src/cache.rs` (it's the only thing that invalidates a stale cached report under these circumstances — `report.json.zst`'s own staleness check is just `.exists()`, never content-based). Forgetting this makes a correct code change silently appear to do nothing when tested against an already-cached dump. When in doubt, `hprof-analyzer heap cache-clear <dump>` or delete `<dump>.hprof-cache/` before testing.

**Query tables in the cache:** `heap report --cache` / `heap load --cache` (or `HPROF_QUERY_CACHE=1`) also persist the per-object `kind` and `class_ids` tables as extra entries of `arrays.bin`; `ReplCache::from_disk` (`src/query/run.rs`) assembles a warm OQL session from `pass1.bin.zst` + `arrays.bin` + `offsets.bin` + `class_names.json.zst`, and `query`/MCP `query` use it via `run_oql::run_oql_warm`. Reachability comes from the cached `idom` (`u32::MAX` = unreachable). If you add another table the warm path needs, add it to `arrays.bin` and bump `VERSION`. See `docs/QUERY-CACHE.md`.

**Synthetic scenario tests (`tests/scenarios.rs`):** fast, in-process, no-JVM regression tests for "does the report correctly name the culprit" (not just "doesn't crash"), built on a minimal synthetic-HPROF builder (`tests/common/heap_builder.rs`). Add a new leak/waste scenario by appending one `Scenario` table row — see the doc comment at the top of `tests/scenarios.rs` for the exact steps. These run as part of plain `cargo test` (no opt-in flag, no dump files needed); the JVM-captured `leak-demos/`/`test-projects/` suites remain the slower, opt-in "realism" check.

## Conventions

- No `git push` or `gh pr create` without explicit instruction
- Commit per logical change; don't batch unrelated changes
