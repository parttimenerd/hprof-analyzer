# Report and OQL in one run: the query-ready cache (`--cache`)

Without a query-ready cache, every OQL query **parses the whole dump** before
it answers anything: pass 1 (index every object), pass 2 (build the reference
graph) and, with the default reachable-only mode, a reachability walk. That is
tens of seconds on a 5 GB dump and many minutes on a 30+ GB dump, and it is
paid again for every query, on top of the parse the report itself needed.
Eclipse MAT answers in seconds because it parses once and reuses its index.

`heap report --cache` (or `heap load --cache`) makes the one parse that
produces the report also leave a **query-ready cache** next to the dump
(`<dump>.hprof-cache/`). From then on `query`, the REPL, `query --server`, the
MCP `query` tool and `heap query` start from that cache and do not parse the
dump again.

## Commands

| Command | Report | Cache | Queries |
|---|---|---|---|
| `heap report dump.hprof` | yes | as before (no query tables) | no |
| `heap report dump.hprof --cache` | yes | query-ready | no |
| `heap report dump.hprof --cache --query "SELECT ..."` | yes | query-ready | yes, from that cache |
| `heap report dump.hprof --query "SELECT ..."` | yes | query-ready (`--query` implies `--cache`) | yes, from that cache |
| `heap load dump.hprof --cache` | none printed | query-ready | no |
| `query dump.hprof --query "SELECT ..."` | no | read if query-ready | yes |

`--query` is repeatable; `--query-file <path>` reads one query per line
(`#` comments; a `-- @viz` line attaches to the next query). `--cache` works
on its own. `HPROF_QUERY_CACHE=1` in the environment turns it on for every
cached analysis, which is how to enable it for the MCP server:

```bash
HPROF_QUERY_CACHE=1 hprof-analyzer mcp --dump big.hprof
```

On an existing cache that was written without `--cache`, the flag adds the
missing tables with **one extra pass 1** over the dump (no new analysis).

## What is in the cache

`heap report`/`heap load` always wrote `report.json.zst`, `pass1.bin.zst`
(class table, strings, object-address index), `arrays.bin` (shallow sizes,
class index, dominator tree, retained sizes), `class_names.json.zst` and
`offsets.bin` (HPROF record offset of each object). `--cache` adds two entries
to `arrays.bin`, no new file:

* `kind`: one byte per object (instance / object array / primitive array /
  class object);
* `class_ids`: the object's class (index into the class-address table).

Together with the files above these let a query know every object's class,
size and position without reading the dump. Inspect with `heap cache-list`,
remove with `heap cache-clear <dump>`.

## What it costs

| | |
|---|---|
| Disk | `kind` + `class_ids` are zstd-compressed: about 0.4 MB per million objects (a 1.3 GB dump: +0.5 MB on top of 20 MB of cache). |
| Time on a fresh analysis | A few seconds of compression, no extra pass over the dump. |
| Time to add to an existing cache | One pass 1 over the dump. |
| RAM while querying | The session keeps the object index, per-object class and size arrays and the file offsets in memory: roughly 20-30 bytes per object. A one-shot `query` pays that for a few seconds; a long-lived process (MCP server, REPL, `--server`) keeps it for its lifetime and reuses it, so only its first query pays the load. |

Leave `--cache` off if disk or RAM is tight; nothing else depends on it.

## When is the cache used (and when not)

`query` and the MCP `query` tool use it automatically when it is **valid**:
the dump's size, modification time and header, and the cache format version
(`VERSION` in `src/cache.rs`) all match. Otherwise they scan the dump exactly
as before, and print one line on stderr saying why (for example "cache lacks
the query tables ... run `heap report --cache <dump>`", or "no disk cache for
this dump (or the dump changed since it was written)"). A changed dump never
reads stale data.

| Query shape | With a query-ready cache |
|---|---|
| `COUNT(*)` / `SUM(@usedHeapSize)` per class, class metadata (`@displayName`, `@objectAddress`, `@usedHeapSize`) | answered from the cache, the dump is not read |
| the same plus `@retainedHeapSize` (no field reads) | answered from the cached retained sizes, no dominator build |
| `SELECT <fields> FROM <class> WHERE ...` (also `INSTANCEOF`, globs, regex) on a plain `.hprof` | cache plus a seek to each instance of the matching classes: only those records are read |
| the same, when the matching classes hold more than a quarter of all objects | full parse (a sequential scan is cheaper than that many seeks) |
| `toString(x.f)` / `toString(x)`, N-hop reference paths (`n.val.cache.store.size`, `... .@retainedHeapSize`, `toString(n.key.value)`), `@retainedHeapSize` next to field reads, in `WHERE` and `SELECT`, also under `UNION`, on a plain `.hprof` | cache plus seeks: the FROM-class instances, then only the objects each hop reaches, the Strings and `value` arrays `toString` renders, and the cached retained sizes. Same quarter-of-all-objects guard on the FROM class; also a full parse when a hop frontier exceeds 2 million objects |
| dominators, `@inbounds`/`@outbounds`/`path()`, `@superclass`/`@category`/`@collectionSize`, `JOIN __classes__`/`__gc_roots__`/`__threads__`, subqueries, array `FROM`, `INSTANCEOF java.lang.Object`, `@length`/`@objectAddress` path tails, `toString` landing on a bare `char[]`/`byte[]`, `FROM ENTRIES`, `.gz`/`.zip` dumps for field reads | full parse (prints a note) |

Results are the same rows in the same order as a full parse (the cached walk visits objects in HPROF record order, as the scan does, so an unordered `LIMIT n`, tie winners and the `truncated` flag agree), with one
deliberate difference: in the default reachable-only mode, aggregates with a
`WHERE`/`GROUP BY` over instance fields now skip unreachable objects, as
`COUNT(*)` by class already did and as `--all` leaves them in. A full parse
counted unreachable objects in those aggregates despite the flag.

## Troubleshooting

* **Queries are still slow.** Look at stderr for the "query parsed the whole
  dump: ..." note; it names the reason. The usual one is a cache written
  without `--cache`: run `heap report --cache <dump>` once.
* **"cache invalid or stale".** The dump was modified or replaced, or the
  analyzer was upgraded to a version with a different cache format. Rebuild
  with `heap cache-clear <dump>` and `heap report --cache <dump>`.
* **Disk full while writing.** The cache is written to temporary names and
  renamed into place, so a failed run leaves no half-written file, but the
  report must be re-run after freeing space.
