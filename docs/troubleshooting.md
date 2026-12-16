# Troubleshooting

Common issues and their solutions when using hprof-analyzer.

## Installation

### "command not found" after downloading

The downloaded archive unpacks into a directory (e.g. `hprof-analyzer-aarch64-apple-darwin/`). Move the binary onto your `PATH`:

```sh
sudo mv hprof-analyzer-*/hprof-analyzer /usr/local/bin/
```

Verify with `hprof-analyzer --version`.

### macOS: "hprof-analyzer cannot be opened because the developer cannot be verified"

macOS Gatekeeper blocks unsigned binaries. Remove the quarantine attribute:

```sh
xattr -d com.apple.quarantine /usr/local/bin/hprof-analyzer
```

### Linux: "No such file or directory" (despite the file existing)

This usually means the binary was built for glibc but you're on a musl-based distro (Alpine, etc.). Use the musl build instead:

```sh
curl -L https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-unknown-linux-musl.tar.gz | tar xz
```

## Analysis

### Out of memory during analysis

hprof-analyzer's peak RSS scales with the number of objects in the dump, not the dump file size. For very large dumps (20+ GiB), you may need 15–20 GiB of available RAM.

**Mitigations:**
- Close other memory-intensive applications during analysis.
- Use the streaming `query` subcommand for simple queries — it does not build the full dominator tree:
  ```sh
  hprof-analyzer query heap.hprof --query "SELECT COUNT(*) FROM java.lang.String"
  ```
- Generate a JSON report on a machine with enough RAM, then re-render locally:
  ```sh
  # On a big machine:
  hprof-analyzer heap.hprof report.json.gz
  # Locally (no heap dump needed):
  hprof-analyzer report.json.gz report.html
  ```

### Analysis is slow

First-time analysis builds the full dominator tree and computes retained sizes. This is inherently compute-intensive for large dumps:

| Dump size | Typical wall time |
|-----------|------------------|
| < 100 MiB | 1–3 seconds |
| 1 GiB | 3–30 seconds |
| 10 GiB | 1–2 minutes |
| 34 GiB | 10–15 minutes |

**Tips:**
- Use the `heap` subcommand group — it caches results, so subsequent queries take ~1 second:
  ```sh
  hprof-analyzer heap summary heap.hprof    # slow first time, cached after
  hprof-analyzer heap query heap.hprof --oql "..."   # ~1 s from cache
  ```
- For quick triage without retained sizes, use the `query` subcommand (streaming, no cache, no dominator tree).
- Use `--detail minimal` to reduce report size on huge dumps.

### "Truncated input" warning

This means the heap dump file is incomplete — the JVM was likely killed mid-dump, or the file was copied before the dump finished. hprof-analyzer recovers whatever objects were parsed and produces a partial report. The warning is informational, not an error.

To get a complete dump, ensure the JVM finishes writing before you copy the file. Use `jcmd <pid> GC.heap_dump /tmp/app.hprof` and wait for completion.

### "Heap dump changed while it was being analyzed"

The analyzer reads a dump several times, once per pass. A large dump takes minutes to write (`jcmd GC.heap_dump`, `-XX:+HeapDumpOnOutOfMemoryError`), and the JVM writes it under its final file name from the start. A script or watcher that picks up `*.hprof` / `*.hprof.gz` files as soon as they appear can therefore start on a file that is still growing. Each later pass then sees more data than the one before, and the results don't add up. In v0.3.5 and earlier this showed up as a crash (`index out of bounds: the len is N but the index is N` in `chunkvec.rs`) or as a hang at 100% CPU.

The analyzer now detects this. It records the file's size, modification time and identity (device + inode) when it first opens the dump, compares them on every later pass and once more at the end, and if they changed:

1. it prints a warning (`[warn] heap dump changed while it was being analyzed …`);
2. it waits until the file has not changed for 10 seconds;
3. it restarts the analysis from scratch on the finished file. With the disk cache (`heap …`, MCP `load_dump`), the partial cache of the discarded attempt is deleted first.

It also waits, instead of failing or reporting a partial dump, when the file was modified moments ago (within the 10-second quiet period) and

- it is still **empty** or has no HPROF header yet (the JVM creates the file, then flushes the first block seconds later), or
- it **ends early**: no end-of-dump record. A JDK writes `.hprof.gz` as many independent gzip members, so a dump cut between two members is a valid, shorter gzip stream; only the missing end record shows it is unfinished.

A file **replaced** by a rename while it is being read (same size and time, different inode) counts as a change too.

**Limit:** a dump that is incomplete and has not changed for longer than the quiet period (e.g. a writer that stalled) can't be told apart from a genuinely truncated dump. Such a report is flagged `truncated_input: true`; it is never presented as complete.

A dump that never changes takes none of these steps; the only cost is one file-metadata read per pass. The analyzer keeps waiting and restarting until the file settles, for at most 60 minutes (`HPROF_DUMP_STABLE_MAX_MS`); if it is still changing then, it gives up with the error above and **exit code 75** (`EX_TEMPFAIL`, "try again later"). Other errors exit with 1, so a watcher script can retry on 75 and report anything else.

| Environment variable | Default | Meaning |
|---|---|---|
| `HPROF_DUMP_STABLE_QUIET_MS` | `10000` | How long the file must stay unchanged before the analysis (re)starts; also how recent a modification counts as "still being written" |
| `HPROF_DUMP_STABLE_MAX_MS` | `3600000` | Give up (exit code 75) if the file is still changing after this long |

**Better:** start the analysis only after the dump is complete, for example after the JVM logs `Heap dump file created [... bytes in ... secs]` or after `jcmd` returns. Or write the dump to a temporary name and rename it when it's done; a rename is atomic, so a watcher never sees a half-written file.

An analyzer crash is a bug in the analyzer, not proof that the dump is invalid. If your wrapper script treats every non-zero exit as "not a valid HPROF file", have it pass on the analyzer's error message instead.

### Stale results after code changes (developers)

The `heap` subcommand group and MCP server cache analysis results in `<dump>.hprof-cache/`. If you modify triage rules or report logic, the cache may serve stale data.

**Fix:** clear the cache:
```sh
hprof-analyzer heap cache-clear <dump>
# or: rm -rf <dump>.hprof-cache/
```

If you're a contributor, also bump `VERSION` in `src/cache.rs` — see [CONTRIBUTING.md](../CONTRIBUTING.md#cache-invalidation-important).

## OQL queries

### "Sort key not in SELECT list" note

OQL requires the `ORDER BY` column to be in the `SELECT` list. This query silently ignores the sort:

```sql
SELECT @displayName FROM java.lang.Thread ORDER BY @usedHeapSize DESC
```

Fix: include the sort key in `SELECT`:

```sql
SELECT @displayName, @usedHeapSize FROM java.lang.Thread ORDER BY @usedHeapSize DESC
```

### @retainedHeapSize returns NULL

Retained sizes require the full analysis pipeline (dominator tree computation). They are **not** available in:
- The streaming `query` subcommand
- The REPL started via `hprof-analyzer query ... --repl`

Use one of these instead:
- `hprof-analyzer heap query heap.hprof --oql "..."` (cached, full pipeline)
- `--query` flag on the main command: `hprof-analyzer heap.hprof report.html --query "..."`
- The HTTP server: `hprof-analyzer server heap.hprof`, then `POST` queries to `http://127.0.0.1:7070/`
- The MCP server's `query` tool

### Query hangs or is very slow

Queries without a `LIMIT` clause scan all matching objects. On large dumps with millions of instances, a `SELECT * FROM java.lang.Object` can take a long time.

**Fix:** add `LIMIT` or use a more specific class:

```sql
SELECT @displayName, @usedHeapSize FROM java.lang.String
ORDER BY @usedHeapSize DESC LIMIT 20
```

## MCP server

### Claude/Cline can't find the MCP server

Make sure `hprof-analyzer` is on your `PATH`. Test with:

```sh
which hprof-analyzer
hprof-analyzer mcp --help
```

If you installed to a non-standard location, use the full path in the MCP config:

```json
{
  "mcpServers": {
    "hprof": {
      "command": "/full/path/to/hprof-analyzer",
      "args": ["mcp"]
    }
  }
}
```

### "load_dump" takes a long time

The first `load_dump` runs the full analysis pipeline. This is expected — it can take 5–15 minutes for large dumps. Subsequent loads of the same dump use the cache and return in ~1 second.

You can also pre-populate the cache:

```sh
hprof-analyzer heap load /path/to/heap.hprof
```

## Browser UI

### "File too large" error in the browser

The WebAssembly browser UI supports dumps up to approximately 3 GiB. For larger dumps, use the local server mode:

```sh
hprof-analyzer server heap.hprof
# Then open http://127.0.0.1:7070 in your browser
```

### Charts don't render

This can happen if the browser blocks WebAssembly or inline scripts. Try:
- A different browser (Chrome, Firefox, Safari all work)
- Opening the HTML file from a local server instead of `file://`
- Checking the browser console for errors

## MAT compatibility

### MAT shows "Index file is older than heap dump"

MAT compares timestamps. If you regenerated cache files after the `.hprof` was modified, MAT may reject them. Re-run:

```sh
hprof-analyzer mat caches heap.hprof
```

### Slight differences in root paths vs. MAT

The synthetic GC-root model differs slightly between hprof-analyzer and MAT. Some root-path queries may return slightly different paths. The retained sizes and dominator tree structure are validated against MAT and match.

See [docs/mat-cache.md](mat-cache.md) for a full list of known differences.

## Getting help

- **GitHub issues:** [github.com/parttimenerd/hprof-analyzer/issues](https://github.com/parttimenerd/hprof-analyzer/issues) — bug reports, feature requests, questions
- **OQL reference:** `hprof-analyzer heap docs` or [docs/OQL.md](OQL.md)
- **AI-assisted analysis:** register the MCP server and ask your AI assistant to help investigate the dump
