# hprof-analyzer

[![CI](https://github.com/parttimenerd/hprof-analyzer/actions/workflows/ci.yml/badge.svg)](https://github.com/parttimenerd/hprof-analyzer/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/hprof-analyzer.svg)](https://crates.io/crates/hprof-analyzer)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

Analyze Java heap dumps and find memory leaks. One binary, no JVM required — generates self-contained HTML reports you can email, diff in CI, or open offline. Peak RSS stays well below the dump size (about 13 GiB on a 34 GiB dump), so you can analyze on the same machine that took the dump.

*By the [SapMachine](https://sapmachine.io) team.*

| | |
|-----------|------------|
| **[Analysis reports](#analysis-reports)** — leak suspects, retained-size breakdown, top consumers, threads ([sample](https://parttimenerd.github.io/hprof-analyzer/reports/)) | `hprof-analyzer heap.hprof report.html` |
| **[OQL queries](#oql-queries)** — GROUP BY, aggregates, viz directives, Eclipse MAT-compatible | `hprof-analyzer query heap.hprof --query "..."` |
| **[Interactive REPL](#interactive-repl)** — Tab completion, named views, result shaping, persistent history | `hprof-analyzer query heap.hprof --repl` |
| **[Interactive analysis](#cached-interactive-analysis)** — histogram, dominator tree, inspect objects (cached, sub-second after first run) | `hprof-analyzer heap summary heap.hprof` |
| **[SQLite export](#sqlite-export)** — export to SQLite for SQL queries, window functions, recursive CTEs, and external tools (12–55× faster than OQL) | `hprof-analyzer heap export-db heap.hprof dump.sqlite` |
| **[MCP server](#mcp-server)** — AI-assisted triage in Claude, Cline, and other agents | `hprof-analyzer mcp` |
| **[Browser UI](https://parttimenerd.github.io/hprof-analyzer/)** — WebAssembly, works offline, up to 3 GB | [Open in browser](https://parttimenerd.github.io/hprof-analyzer/) |
| **[Secret detection](#secret-detection)** — find credentials and tokens in heap strings ([betterleaks](https://github.com/betterleaks/betterleaks) patterns) | `hprof-analyzer detect-secrets heap.hprof` |

Also: [heap redaction](#heap-redaction), [HTTP API](#http-api-server-subcommand) for large dumps, [Eclipse MAT cache generation](#speeding-up-eclipse-mat), and re-rendering saved JSON reports to HTML/Markdown.

| Leak suspects | OQL shell |
|:---:|:---:|
| ![Leak suspects report](docs/screenshots/screenshot-report-leaks.png) | ![OQL shell](docs/screenshots/screenshot-shell.png) |

> **AI agents:** a machine-readable project summary is in [`llms.txt`](llms.txt).

<details>
<summary>Table of contents</summary>

- [Quick start](#quick-start)
- [Try it in the browser](#try-it-in-the-browser)
- [Analysis reports](#analysis-reports)
  - [Common tasks](#common-tasks)
  - [Flag reference](#flag-reference)
  - [Class categories](#class-categories)
  - [Tune the report size with `--detail`](#tune-the-report-size-with---detail)
- [OQL queries](#oql-queries)
  - [Interactive REPL](#interactive-repl)
- [SQLite export](#sqlite-export)
- [Cached interactive analysis](#cached-interactive-analysis)
- [MCP server](#mcp-server)
- [AI assistant integration](#ai-assistant-integration)
- [HTTP API (`server` subcommand)](#http-api-server-subcommand)
- [Heap redaction](#heap-redaction)
- [Secret detection](#secret-detection)
- [Install](#install)
- [Command reference](#command-reference)
- [Other tools](#other-tools)
- [Speeding up Eclipse MAT](#speeding-up-eclipse-mat)
- [Performance](#performance)
- [How it works](#how-it-works)
- [Contributing](#contributing)
- [Documentation](#documentation)
- [License](#license)

</details>

## Quick start

```sh
brew install parttimenerd/hprof-analyzer/hprof-analyzer   # macOS / Linux
# or: cargo install hprof-analyzer
```

No Homebrew or Cargo? Grab a prebuilt binary:

```sh
# macOS (Apple Silicon)
curl -L https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-aarch64-apple-darwin.tar.gz | tar xz

# Linux (x86_64, glibc)
curl -L https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-unknown-linux-gnu.tar.gz | tar xz
sudo mv hprof-analyzer-*/hprof-analyzer /usr/local/bin/
```

Run it on your dump:

```sh
hprof-analyzer heap.hprof report.html
```

Open `report.html` in any browser. See the [Install](#install) section for all platforms, shell completions, and upgrade instructions.

<details>
<summary>Compressed dumps, tips, and resilience</summary>

Compressed dumps are read transparently — no manual decompression needed:

| Format | Notes |
|--------|-------|
| `.hprof` | Raw dump |
| `.hprof.gz` | Gzip-compressed dump |
| `.hprof.zip` | ZIP archive containing the dump |
| `.hprof.tar.gz`, `.tar.gz`, `.tgz` | Gzip-compressed tar archive; the first `.hprof` entry is used |

**Tip: write compressed dumps directly.** On demand, on any JDK from 11: `jcmd <pid> GC.heap_dump -gz=1 heap.hprof.gz`. On OutOfMemoryError: add `-XX:HeapDumpGzipLevel=1` next to `-XX:+HeapDumpOnOutOfMemoryError`; the JVM then writes `java_pid<pid>.hprof.gz`. That flag needs a newer JDK (verified on 21, 25, 26): **JDK 11 refuses to start with it** (`Unrecognized VM option`). Gzip-compressed dumps are typically 5–10× smaller than raw `.hprof` files, making them much faster to copy off the production machine before analysis.

**Tip: store a JSON report instead of the dump.** Run the analysis on the production machine and keep only the report — the original dump can then be discarded. The JSON report can be re-rendered into any other format later without the `.hprof` file:

```sh
# On the production machine — fast, low memory, small output:
hprof-analyzer heap.hprof.gz report.json.gz

# Later, anywhere — re-render to HTML without the original dump:
hprof-analyzer report.json.gz --format html report.html
```

**Truncated and corrupt files are detected, not fatal.** If the JVM was killed mid-dump, the file was copied incompletely, the gzip stream ends early, or random bytes follow a valid HPROF header, the analyzer recovers whatever objects were successfully parsed and produces a partial report rather than aborting; `truncated_input: true` is set in the JSON output (for a cut-off gzip stream a one-line warning is also printed to stderr). `heap summary`, `heap report`, and `heap load` refuse a truncated plain `.hprof` unless you pass `--force`; `heap summary --force` then proceeds with a loud warning on stderr. The gate applies to plain `.hprof` only — gzip/zip/tar inputs are always lenient, and the remaining `heap` subcommands (histogram, query, …) run on partial data without a gate.

**Dumps that are still being written are detected.** If the file changes while it is being analyzed (e.g. a watcher started on a dump the JVM is still writing), or it was modified moments ago and is still empty or ends early, the analyzer waits until the file has not changed for 10 s and starts again, rather than producing wrong results or crashing; a report is never written from a dump that changed underneath it. If the dump is still changing after 60 minutes, the CLI exits with **code 75** (`EX_TEMPFAIL`), so watcher scripts can retry later (other errors exit with 1). Tune with `HPROF_DUMP_STABLE_QUIET_MS` / `HPROF_DUMP_STABLE_MAX_MS`; see [Troubleshooting](docs/troubleshooting.md#heap-dump-changed-while-it-was-being-analyzed).

</details>

## Try it in the browser

**➡ [Open the browser UI](https://parttimenerd.github.io/hprof-analyzer/)**

Drop a `.hprof` file onto the page and the analysis runs in your browser via WebAssembly, no install required. Heap dumps up to 3 GB are supported.

**➡ [Heap Dump Secret Finder](https://parttimenerd.github.io/hprof-analyzer/find-leaks/)** — scan a heap dump for credentials, tokens, and API keys (powered by [betterleaks](https://github.com/betterleaks/betterleaks) patterns), all in-browser. Heap dumps contain everything the JVM had in memory — treat them with care.

| Landing page | OQL shell | Leak suspects report |
|:---:|:---:|:---:|
| ![Landing page](docs/screenshots/screenshot-landing.png) | ![OQL shell](docs/screenshots/screenshot-shell.png) | ![Leak suspects](docs/screenshots/screenshot-report-leaks.png) |

Three modes are available after dropping a file:

- **Analysis**: histogram, leak suspects, dominator tree, GC roots, retained sizes
- **Full Analysis**: adds duplicate-string/array detection and collection fill-ratio
- **OQL Shell**: interactive query shell; named-query sidebar and tab-completion work offline

You can also connect to a locally running server for larger dumps:

```sh
hprof-analyzer server heap.hprof   # prints http://127.0.0.1:7070
```

All REPL commands (`!top`, `!sort`, `!stats`, `!obj`, …) and the full OQL engine work the same way in the browser and in the CLI. Useful shell commands:

```
/help oql        — full OQL language reference (works offline via WASM)
/examples        — guided tour of OQL examples by category
/examples group  — examples for GROUP BY / HAVING queries
```

## Analysis reports

Run one command and get a report covering leak suspects, retained-size breakdown, thread analysis, and more. Peak RSS stays well below the dump size for dumps ≥ 1 GiB (see [Performance](#performance)). The report is a single file you can email, attach to a ticket, or diff in CI.

Report sections:

- **System Overview**: heap size, class/classloader breakdown, duplicate class definitions, GC roots, and a per-class histogram with a largest-instance column.
- **Leak Suspects**: objects retaining the most memory, traced back to their GC root via the full reference chain.
- **Top Consumers**: classes, classloaders, and packages ranked by retained size (not just shallow), so allocations hidden inside containers show up under the right owner.
- **Threads**: stack frames and the local variables each thread keeps alive.
- **Duplicate strings** (opt-in, `--find-duplicates`): wasted bytes from identical `String` values, top offenders, and which classes hold the most string references.
- **Collections analysis** (opt-in, `--collections`): fill ratios, size distributions, collision rates, and per-`Class#field` attribution for every Map, List, Set, and array. Covers standard JDK, Kotlin, and Eclipse Collections; custom types via TOML config.

Pick the format that fits: plain **Markdown**, **Markdown with ASCII graphs** (bars, sparklines, dominator trees), a self-contained **HTML** page, or machine-readable **JSON**.

A live viewer shows all four output formats side by side, built from the public [Renaissance benchmark](https://renaissance.dev/) `scala-doku` dump:

**➡ [Open the sample report viewer](https://parttimenerd.github.io/hprof-analyzer/reports/)**

| Format | Default options | All optional features |
|--------|-----------------|-----------------------|
| Plain Markdown | [`scala-doku.md`](docs/samples/scala-doku.md) | [`scala-doku-full.md`](docs/samples/scala-doku-full.md) |
| Markdown with ASCII graphs | [`scala-doku.graphs.md`](docs/samples/scala-doku.graphs.md) | [`scala-doku-full.graphs.md`](docs/samples/scala-doku-full.graphs.md) |
| Self-contained HTML (opens live) | [`scala-doku.html`](https://parttimenerd.github.io/hprof-analyzer/samples/scala-doku.html) | [`scala-doku-full.html`](https://parttimenerd.github.io/hprof-analyzer/samples/scala-doku-full.html) |
| Machine-readable JSON | [`scala-doku.json`](docs/samples/scala-doku.json) | [`scala-doku-full.json`](docs/samples/scala-doku-full.json) |

### Common tasks

#### Find what is consuming the most memory

The `top-consumers` view ranks object types by retained heap. Retained heap is the memory that would be freed if all instances of that class were collected:

```bash
hprof-analyzer heap.hprof report.html
# Open report.html → "Top Consumers" tab

# Fast command-line answer (cached after first run):
hprof-analyzer heap report heap.hprof --section top
```

#### Find the likely cause of an OutOfMemoryError

The `leak-suspects` view groups objects into accumulation points: classes where many instances share a common path from a GC root:

```bash
hprof-analyzer heap.hprof report.html
# Open report.html → "Leak Suspects" tab

# Text summary (cached after first run):
hprof-analyzer heap summary heap.hprof
# or the full leaks section:
hprof-analyzer heap report heap.hprof --section leaks
```

### Flag reference

| Flag | Description |
|------|-------------|
| `--find-duplicates` | Detect content-identical `String` values and primitive arrays; reports wasted bytes and top offenders. |
| `--collections` | Container attribution by holder `Class#field`: fill ratios, size distributions, collision rates. Adds ~300 MB peak RSS on large dumps. |
| `--obj-graph[=small\|medium\|large]` | Capture the outbound-reference graph for the top retained objects. Enables the interactive Object Graph Explorer in HTML reports. Implied by `--full-analysis`. |
| `--full-analysis` | Shorthand for `--obj-graph --collections --find-duplicates`. Adds peak RSS on top of a basic run: ~190 MiB on a 1 GiB dump, ~3.8 GiB on the 34 GiB reference dump (see [Performance](#performance)). Also forces the unreachable-forest dominator pass regardless of unreachable object count (see note below). **Note:** on dumps with a large unreachable object set the `unreachable-retained` phase (iterative dominator over the garbage subgraph) can dominate wall time; use `heap report` / `heap query` (disk-cached) for repeated analysis instead. |
| `--field-stats` | Per-class reference-field null/non-null/retained stats for the top-50 classes by instance count. |
| `--ref-paths` | Capture field-name labels on reference edges (~2 bytes/edge). Enables named field breakdowns in `--field-stats` and richer root paths. |
| `--reachable-only` | Restrict OQL results to GC-reachable objects (excludes garbage). Off by default for `heap report`; the `heap query` subcommand defaults to reachable-only and uses `--all` to include unreachable objects instead. |
| `--detail minimal\|default\|max` | Adjust output-size caps. See [detail preset table](#tune-the-report-size-with---detail) below. |
| `--mat <DIR>` | Emit Eclipse MAT-compatible binary index files into `DIR` alongside the normal analysis. |
| `--query <OQL>` | Run an OQL query and embed results in the report. May be repeated. |
| `--query-file <PATH>` | Read one OQL query per non-empty line from a file. |
| `--category <NAME=PREFIX>` | Label classes whose package starts with PREFIX as NAME. Evaluated before the built-in `framework`/`jdk` categories. Repeatable; order matters (first match wins). See [Class categories](#class-categories). |
| `--category-config <PATH>` | Path to a TOML file with `[[category]]` entries. Same format as `.hprof-analyzer.toml`. See [Class categories](#class-categories). |
| `--perf-report <PATH>` | Write a performance profile (JSON) and print a summary: wall time, CPU share, bytes read and peak-RSS contribution per sub-phase. Free when off. |
| `--progress auto\|always\|never` | Control the live progress line on stderr. Default: `auto` (terminal only). |

> **Unreachable-forest dominator pass:** When more than 500 000 objects are unreachable (common on dumps taken mid-GC or post-collection), the iterative dominator pass over the garbage subgraph is skipped automatically. The Unreachable Objects report section then shows shallow heap by class instead of retained heap, and a note explains the skip. Use `--full-analysis` to force the full dominator pass regardless of object count.

### Class categories

Classes in the report are classified into named categories. The two built-in categories are `jdk` (standard library and JVM internals) and `framework` (common library namespaces). Any class that matches none of the configured categories falls into `other`. Your own application code sits in `other` by default — define a named category to label it:

```sh
# Label classes by package prefix (ad hoc, repeatable)
hprof-analyzer heap.hprof report.html \
    --category "app=com.example." \
    --category "vendors=org.apache."
```

Or put the same configuration in `.hprof-analyzer.toml` (auto-discovered in the current directory or `$HOME/.config/hprof-analyzer/`) so you don't repeat it on every run:

```toml
# .hprof-analyzer.toml

[[category]]
name = "app"
prefix = ["com.example.", "com.mycompany."]

[[category]]
name = "vendors"
prefix = ["org.apache.", "com.google.guava."]

# Regex matching is also supported
[[category]]
name = "generated"
regex = ["\\$\\$EnhancerBy"]
```

Pass a standalone config file with `--category-config path/to/file.toml` if you prefer not to use auto-discovery.

**Matching rules:**
- Categories are checked in file order, before the built-in `framework` and `jdk` entries. First match wins.
- List more-specific prefixes before broader ones: `com.example.thirdparty.` before `com.example.` or the broader entry always claims the class first.
- A user-defined category can "steal" classes that would otherwise fall into a built-in — for example, putting `com.example.` before `jdk` lets you claim a vendored copy of a JDK class.

Categories surface in four places in the HTML report:
- **Heap by Category** table (System Overview) — shallow heap % split across all categories.
- **System Overview class histogram** filter toolbar — buttons filter by category.
- **Top Consumers** filter toolbar — buttons filter the Biggest Classes tables, treemap, and Retention Chains tab.
- **Unreachable Objects** filter toolbar — filter unreachable classes by category.
- **`ClassRow.category`** / **`UnreachableClassRow.category`** fields in the JSON output — available for programmatic post-processing.

The filter toolbar shows only the categories actually present in the data, so user-defined category names appear automatically. When all classes share the same category (e.g. a single-team codebase with no frameworks), the toolbar hides itself.

The built-in `framework` category covers: `org.hibernate.`, `org.springframework.`, `io.netty.`, `com.zaxxer.hikari.`, `java.util.concurrent.ThreadPoolExecutor`. The built-in `jdk` category covers: `java.`, `javax.`, `jdk.`, `sun.`, `com.sun.`, `scala.`, `kotlin.`.

### Tune the report size with `--detail`

| `--detail`  | root depth | alloc top | thread locals | dom nodes | dom depth | leak children | top consumers |
| ----------- | ---------: | --------: | ------------: | --------: | --------: | ------------: | ------------: |
| `minimal`   |         10 |        15 |             5 |       500 |        10 |            15 |            10 |
| `default`   |         30 |        50 |            20 |     5,000 |        20 |            50 |            20 |
| `max`       |        200 |       500 |           100 |   100,000 |        50 |           500 |           100 |

## OQL queries

Run SQL-flavoured queries against a heap dump. The OQL engine supports `GROUP BY` / `HAVING`, aggregate functions (`COUNT`, `SUM`, `AVG`, `MEDIAN`, `PERCENTILE`), visualization directives, an interactive REPL with tab-completion, and a built-in named-query library. Compatible with Eclipse MAT's OQL dialect and extends it significantly.

### `query` subcommand

The `query` subcommand does a streaming parse and answers queries without building a full report:

```sh
# Count all String instances
hprof-analyzer query heap.hprof --query "SELECT COUNT(*) FROM java.lang.String"

# Top 10 threads by shallow size
hprof-analyzer query heap.hprof \
    --query "SELECT @displayName, @usedHeapSize FROM java.lang.Thread ORDER BY @usedHeapSize DESC LIMIT 10"

# Multiple queries in one pass
hprof-analyzer query heap.hprof \
    --query "SELECT COUNT(*) FROM java.lang.String" \
    --query "SELECT COUNT(*) FROM java.lang.Thread"

# Interactive REPL with tab-completion
hprof-analyzer query heap.hprof --repl   # or: hprof-analyzer repl heap.hprof
```

### Interactive REPL

`--repl` opens a full-featured interactive shell for exploratory analysis:

- **Tab completion** — class names, field names, OQL keywords, attributes, `!`-commands, and view names.
- **Persistent history** — `↑`/`↓` to navigate, `Ctrl-R` to reverse-search, `~/.hprof_oql_history`.
- **Named views** — 40+ built-in views (`/views` to list, `!run <name>` or just the bare name to run). Prefix matching works: type `thr` instead of `threads`.
- **User-defined views** — `!define big-strings SELECT * FROM java.lang.String s WHERE s.value.length > 1000 LIMIT 50` saves a view that persists across sessions. Remove with `!undefine`.
- **Result shaping** — after a query returns, reshape without re-querying: `!filter`, `!sort`, `!select`, `!drop`, `!distinct`, `!top`, `!unique`, `!pivot`, `!undo`.
- **Inspection** — `!cols` (column types + fill rate), `!stats` (min/max/mean/p50/p90/p99), `!row N` (detail view).
- **Export** — `!save results.csv` (CSV/TSV/JSON by extension).
- **Heap exploration** — `!classes Map` (find classes), `!describe java.util.HashMap` (show fields), `!count Thread` (instance count).
- **Help** — `!help` for an overview, `!help <topic>` for deep-dives (`oql`, `views`, `filter`, `sort`, `export`, `set`, `explore`, `inspect`, `shape`, `history`, `keys`, `tips`).

See [docs/OQL.md § Interactive REPL](docs/OQL.md#interactive-repl) for the full command reference.

Retained sizes (`@retainedHeapSize`), dominators, and reference-graph attributes require the full analysis pipeline. Pass `--query` / `--query-file` to the main command to embed queries in a full report, or use the `server` or `heap query` subcommands which unlock retained-size queries.

### Embed queries in reports

```sh
hprof-analyzer heap.hprof report.html \
    --query "SELECT @displayName, @retainedHeapSize FROM java.lang.Thread ORDER BY @retainedHeapSize DESC LIMIT 20"
```

### Visualization directives (`-- @viz`)

Prefix any query with a `-- @viz` comment to request a chart in the report:

```sh
hprof-analyzer heap.hprof report.html --query="-- @viz histogram label=@displayName value=@retainedHeapSize cap=10
SELECT @displayName, @retainedHeapSize FROM java.lang.Thread ORDER BY @retainedHeapSize DESC"
```

Kinds: `table` (default), `histogram`, `piechart`, `treemap`. HTML renders interactive charts; Markdown renders ASCII bars.

Use `--query=` (with `=`) to avoid `clap` misinterpreting the leading `--` in the directive as a flag.

### Compatibility with Eclipse MAT OQL

**Extensions (not in MAT):** `MEDIAN`/`PERCENTILE` aggregates, `GROUP BY` / `HAVING`, `path()` reachability, `-- @viz` directives, arithmetic in `SELECT` and `WHERE`, system-properties snapshot (`@systemProperties`), interactive REPL with tab-completion and result shaping, named queries library (`!run <name>`), user-defined views (`!define`), report embedding (`--query` / `--query-file`).

**Behavioural differences:** unreachable objects are *included* (MAT discards them); `s.count`/`s.offset` are absent (modern JDK layout; use `s.value`, `s.coder`); integer division by zero returns `NULL`; `toString()` on non-String returns `NULL` (no live JVM reflection).

**Not yet supported:** `FROM OBJECTS <decimal-id>` (hex works), array indexing (`s[0]`), `${snapshot}.getClasses()`. Some object-ref field navigations (where the declared type is `Object`) silently return `NULL`. See [docs/OQL.md § Eclipse MAT OQL compatibility](docs/OQL.md#eclipse-mat-oql-compatibility) for details and workarounds.

The full OQL language reference (grammar, attributes, aggregates, visualization directives, worked examples) is in [docs/OQL.md](docs/OQL.md).

## SQLite export

Export a fully-analysed heap dump to a SQLite database for fast SQL queries, recursive CTEs, window functions, and external tooling (Jupyter, DBeaver, DataGrip).

```sh
# Export (builds analysis cache on first run, reuses on second)
hprof-analyzer heap export-db heap.hprof dump.sqlite

# Query with sqlite3
sqlite3 dump.sqlite "SELECT * FROM v_class_histogram ORDER BY total_retained DESC LIMIT 20"

# Or use Python / pandas
python3 -c "import sqlite3, pandas as pd; \
  df = pd.read_sql('SELECT * FROM v_class_histogram ORDER BY total_retained DESC LIMIT 50', \
  sqlite3.connect('dump.sqlite')); print(df)"
```

**Why bother?** OQL (`heap query`) is the fastest path for one-off queries because it needs no setup. SQLite shines when:
- You run the same dump repeatedly — build once, query in <5 ms
- You need recursive CTEs (dominator path as a string, full class hierarchy)
- You need window functions (Lorenz curve, running totals, percentiles)
- You want an external tool (Jupyter, DBeaver, DataGrip) to browse the heap

**Speed:** benchmarked against 45 heap-analysis queries across five dumps — SQL wins every query on every dump, by 12–55×:

| Dump | Objects | OQL total | SQL total | Speedup |
|------|---------|-----------|-----------|---------|
| `01_StaticCacheLeak` | 103 K | 16 432 ms | 296 ms | **55×** |
| `04_UnboundedCollectionLeak` | 295 K | 26 461 ms | 906 ms | **29×** |
| `18_OversizedHashMapWaste` | 362 K | 38 148 ms | 1 216 ms | **31×** |
| `java_pid4244` | 10 555 K | 619 834 ms | 37 130 ms | **17×** |
| `java_pid6975` | 6 642 K | 361 620 ms | 29 422 ms | **12×** |

The database ships with 7 tables and 21 pre-built views covering class histograms, dominator tree, GC roots, duplicate strings, class hierarchy (recursive CTE), and more. Skip edge export with `--no-edges` for a 20–40% smaller database when you don't need graph-traversal queries.

See [docs/sqlite-export.md](docs/sqlite-export.md) for the full schema, OQL→SQL mapping, sample queries (including SQL-only queries OQL cannot express), and performance notes.

### Report and OQL in one run (`--cache`)

Without a query-ready disk cache every OQL query parses the whole dump again, on top of the parse the report needed. Add `--cache` to the run that produces the report and the same single parse also leaves a cache next to the dump (`<dump>.hprof-cache/`); later `query`, REPL, server and MCP queries start from it in seconds:

```sh
# one parse: report + query-ready cache (+ results of any --query embedded in the report)
hprof-analyzer heap.hprof report.html --cache --query "SELECT COUNT(*) FROM java.lang.String"
hprof-analyzer heap report heap.hprof --cache            # same cache, printed report section
hprof-analyzer heap report heap.hprof --query "SELECT ..."   # --query implies --cache

# later, no re-parse (the cache is used automatically when it is valid)
hprof-analyzer query heap.hprof --query "SELECT t.name FROM java.lang.Thread t"
```

On a 5 GB dump the cache adds under 4% to the cache size and no measurable report time, and a query drops from 27 s to 1.5 s. Class-metadata queries, `@retainedHeapSize` queries, `SELECT ... FROM <class> WHERE ...` field queries, `toString(...)`, 2–3 hop reference paths and `@retainedHeapSize` next to field reads are served from the cache by seeking only the objects they touch (on the 34 GB reference dump a `UNION` of a path and a plain-field branch takes 1:05 instead of 12:31, same rows); dominators, edges, unscoped paths, subqueries and queries over most of the heap still parse the dump. See [docs/QUERY-CACHE.md](docs/QUERY-CACHE.md) for the trade-offs, validity rules and troubleshooting.

## Cached interactive analysis

The `heap` subcommand group runs the full analysis once, writes a cache alongside the dump, and serves report sections and summaries in ~1 s on every subsequent call. No flags or setup needed. `heap query` and `query` read the cache too when it was written with `--cache` (see above); otherwise they parse the dump. This is the fastest interface for repeated exploration of the same dump.

```sh
# First run: full analysis (5–15 min on large dumps), writes cache
hprof-analyzer heap summary heap.hprof

# All subsequent runs load from cache in ~1 s — any subcommand:
hprof-analyzer heap histogram heap.hprof
hprof-analyzer heap query heap.hprof --oql "SELECT @displayName, COUNT(*) AS n FROM INSTANCEOF java.lang.Object GROUP BY @displayName ORDER BY n DESC LIMIT 20"
```

The `heap` subcommand group accepts the same `--category` / `--category-config` flags as the top-level command. Pass them on any call; the cache is (re-)built with the supplied categories on first use:

```sh
# Analyse with a user-defined category; cache is keyed with the categories
hprof-analyzer heap report heap.hprof --section categories \
    --category app=com.example.
hprof-analyzer heap query heap.hprof --oql "SELECT * FROM java.lang.String" \
    --category app=com.example.
```

Available subcommands:

| Subcommand | Description |
|------------|-------------|
| `heap summary <dump>` | Top leak suspects + top classes by retained size |
| `heap report <dump> [--section S]` | Full or section report. Sections: `leaks`, `top`, `threads`, `overview`, `triage`, `waste`, `indicators`, `retainers`, `collections`, `references`, `dominators`, `components`, `alloc_sites`, `thread_locals`, `framework`, `field_stats`, `all`. The legacy `arrays` section is still accepted but superseded by `collections` (emitted with a `_superseded` note). With `--limit N` (MCP `limit` param), list-bearing sections (`threads`, `top-objects`, `top-classes`, `waste`, `retainers`, `arrays`, `collections`, `indicators`, `alloc_sites`, `thread_locals`) cap their rows/lists; scalar and summary fields are never truncated. |
| `heap histogram <dump> [--limit N]` | Class histogram with instance + retained counts |
| `heap query <dump> --oql "..."` | Run an OQL query (add `--json` for machine-readable output) |
| `heap browse <dump> [--index N] [--depth D] [--width W]` | Browse dominator tree (omit `--index` to start at root) |
| `heap inspect <dump> --index N` | Inspect a specific object by dense index. Shows inbound referrers when graph cache is present (see `heap load --with-graph`). |
| `heap find-incoming <dump> --index N [--limit N]` | List all objects that directly reference a given object. Requires graph cache (`heap load --with-graph`). |
| `heap docs [--topic syntax\|attributes\|examples\|workflow]` | Full OQL reference (no dump needed) |
| `heap load <dump> [--with-graph]` | Pre-populate cache; `--with-graph` enables `heap find-incoming` and inbound refs in `heap inspect` |
| `heap export-db <dump> <output.sqlite> [--no-edges] [--no-strings]` | Export to SQLite: 7 tables, 21 views. `--no-edges` skips the reference table (20–40% smaller). See [SQLite export](#sqlite-export). |
| `heap cache-list [<dump>]` | Show cache entries and sizes |
| `heap cache-clear <dump>` | Delete cache for a dump |

Add `--json` to any subcommand for machine-readable output. Object indices come from the `@objectId` column in query results or `heap browse` output.

## MCP server

`hprof-analyzer` ships a built-in **Model Context Protocol (MCP) server** that lets Claude, Cline, and other MCP-compatible AI assistants analyze heap dumps interactively. The first `load_dump` call runs the full analysis and writes a cache; subsequent calls load in ~1 s.

### Setup

**Claude Code** (one command):
```sh
claude mcp add hprof -- hprof-analyzer mcp
```

**Cline (VS Code)**: open the Cline panel, click **MCP Servers → Add Server**, then paste:
```json
{
  "hprof": {
    "command": "hprof-analyzer",
    "args": ["mcp"]
  }
}
```

Alternatively, add it directly to `.vscode/mcp.json` (workspace-scoped) or Cline's global MCP settings file at `~/.config/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json` (Linux/macOS) / `%APPDATA%\Code\User\globalStorage\saoudrizwan.claude-dev\settings\cline_mcp_settings.json` (Windows).

**Fresh checkouts:** the repo's `.mcp.json` does not point at
`target/release/hprof-analyzer` (which does not exist until you build).
It launches `scripts/mcp-launcher.sh`, which resolves the binary in this
order: (1) `hprof-analyzer` on `PATH`, (2) the repo-local release build,
(3) a one-time `cargo build --release`. If your MCP client cannot execute
repo-relative scripts, either install the binary (`cargo install --path .`)
so it is on `PATH`, or replace the `command` with the absolute path to the
built binary.

**Claude Desktop**: add to `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) or `%APPDATA%\Claude\claude_desktop_config.json` (Windows):
```json
{
  "mcpServers": {
    "hprof": {
      "command": "hprof-analyzer",
      "args": ["mcp"]
    }
  }
}
```

**With a dump pre-loaded** (skips the `load_dump` step):
```sh
claude mcp add hprof -- hprof-analyzer mcp --dump /path/to/heap.hprof
```

### MCP tools

| Tool | Description |
|------|-------------|
| `get_session_info` | Check if a dump is loaded and see basic stats. Skip this if you already know the path. |
| `get_oql_docs` | OQL language reference + workflow guide. No dump needed. |
| `explain_query` | Show the optimized OQL plan (scan vs index, predicate pushdown, stages) without running the query. |
| `load_dump` | Load a `.hprof`, `.hprof.gz`, or `.hprof.zip` file. Fast after first run. Pass `with_graph: true` to enable inbound-reference traversal. |
| `get_histogram` | Class histogram with instance + retained counts. |
| `get_report` | Full report or a named section as JSON. Simple questions: `top-classes`, `top-objects`, `overview`, `threads`. Leak investigation: `triage` ⭐, `leaks`, `retainers`, `dominators`, `indicators`. Default: `all`. |
| `list_views` | List all named query views (usable directly in `query()`). |
| `query` | Run an OQL query or a built-in view by name; returns `{columns, rows, row_count, truncated}`. |
| `browse_dominators` | Navigate dominator tree. Omit `object_index` to start at the GC root. |
| `inspect_object` | Class, shallow/retained sizes, and up to 20 inbound referrers for a specific object. |
| `find_incoming_references` | List **all** objects that directly reference a given object by dense index. Reads the full inbound CSR — no significance floor. Requires `with_graph: true` on `load_dump`. |
| `find_incoming_references_by_class` | Aggregate inbound references to all instances of a class, grouped by source class with counts and retained totals. |
| `get_dominator_path` | Walk the immediate-dominator chain from an object up to the GC root. Returns the retention chain — every object that must be collected before this one can be freed. |
| `get_outbound_references` | List all objects a given object directly references (forward edges). Requires `with_graph: true`. Complements `find_incoming_references`. |
| `get_gc_roots` | Object indices and class names of the GC roots — entry points for `browse_dominators` / `inspect_object`. No `with_graph` needed. |
| `get_field_name` | Java field name of one outbound reference edge. Requires `with_graph: true` and field-name capture (`--ref-paths`). |
| `get_retained_set` | Enumerate all objects exclusively retained by a given object (its dominator subtree). Returns objects sorted by retained size with a class-level summary. Optional `class_filter` to focus on specific classes. |
| `compare_dumps` | Compare two dump reports side-by-side: growth leaders, new classes, grown suspects. |
| `redact` | Zero primitive values in a dump while preserving the object graph. |

### Typical investigation

```
1. get_session_info                         — check if a dump is already loaded (skip if you know the path)
2. load_dump({path})                        — load the dump (fast from cache after first run)
3. get_report({section:"triage"})  ⭐      — automated severity signals; fastest orientation
4. get_report({section:"leaks"})            — root paths, accumulation points, dominated objects
5. get_histogram                            — class-level breakdown by retained size
6. query({oql:"..."})                       — drill in with OQL (or use a view name)
7. browse_dominators                        — navigate the dominator tree from root or a suspect
8. inspect_object                           — details on a specific object
9. find_incoming_references({object_index}) — who holds this object? (needs with_graph:true)
10. get_dominator_path({object_index})      — retention chain from object to GC root
11. get_outbound_references({object_index}) — what does this object reference? (needs with_graph:true)
12. get_retained_set({object_index})        — what would be freed if this object were collected?
```

**Tip:** call `get_oql_docs({topic:"examples"})` for 20 worked queries covering common patterns: string waste, leak detection, dominator walk, thread locals, etc.

**No MCP available?** Use the `heap` subcommand group as a drop-in alternative — same cached analysis, same sections, accessible from the shell:
```sh
hprof-analyzer heap summary heap.hprof
hprof-analyzer heap report heap.hprof --section triage
hprof-analyzer heap query heap.hprof --oql "..."
```

**Cache:** writes to `<dump>.hprof-cache/` alongside the dump. Delete to force re-analysis.

### Claude Code skills

Ready-made skills teach Claude the full API and common heap-triage workflows. Copy them into `~/.claude/skills/` or load them inline:

```
# Server-backed skill (full API, recommended for large dumps)
@skills/hprof-analyzer.md
"Identify the top memory consumers in http://127.0.0.1:7070"

# CLI-only skill (uses the cached heap subcommand group, no server needed)
cp skills/hprof-analyzer-cli.md ~/.claude/skills/hprof-analyzer-cli/SKILL.md
```

## AI assistant integration

> **AI agents:** a compact machine-readable summary of this project and all integration options is in [`llms.txt`](llms.txt).

If you are an AI assistant reading this README to understand what tools are available:

- **MCP server (recommended):** `hprof-analyzer` ships a built-in [Model Context Protocol](https://modelcontextprotocol.io) server. Register it with one command and use it to load dumps, run OQL queries, browse the dominator tree, and get structured reports — all without leaving your conversation.
  ```sh
  # Claude Code
  claude mcp add hprof -- hprof-analyzer mcp
  ```
  Full setup for Claude Desktop, Cline, and other agents is in the [MCP server](#mcp-server) section above.

- **CLI fallback (no MCP needed):** If you cannot register an MCP server, use the `heap` subcommand group instead. It caches results on first run and answers all subsequent calls in ~1 s:
  ```sh
  hprof-analyzer heap summary heap.hprof        # top leak suspects + top classes
  hprof-analyzer heap report heap.hprof --section triage   # severity-tagged signals
  hprof-analyzer heap query heap.hprof --oql "SELECT COUNT(*) FROM java.lang.String"
  ```
  See the [Cached interactive analysis](#cached-interactive-analysis) section for the full subcommand list.

## HTTP API (`server` subcommand)

`server` starts a lightweight HTTP server on `127.0.0.1` (loopback only). The primary use cases are: connecting the browser UI to a local server for dumps larger than 3 GB, and giving LLM agents a persistent endpoint for OQL queries and report sections. For scripting and CI, the individual CLI commands (`hprof-analyzer heap query`, `hprof-analyzer heap report`, etc.) are simpler.

```sh
hprof-analyzer server heap.hprof           # default port 7070
hprof-analyzer server heap.hprof --port 8080
```

**Key endpoints:**

| Method | Path | Description |
|--------|------|-------------|
| GET | `/status` | `{"status":"ready"\|"analyzing"\|"not_started"}` |
| POST | `/analyze` | Trigger full analysis (retained sizes, dominators) |
| POST | `/` | Run OQL query → JSON |
| POST | `/stream` | Run OQL query → NDJSON (streaming) |
| GET | `/report` | Full report JSON (or `?format=md`) |
| GET | `/report/overview` | System overview section |
| GET | `/report/leaks` | Leak suspects section |
| GET | `/report/top` | Top consumers section |
| GET | `/report/threads` | Thread overview section |

**Lazy analysis:** the first `GET /report/…` triggers analysis automatically. Report endpoints return `202 Accepted` while analysis is running; poll `GET /status` until `"ready"`.

```sh
# Start server, trigger analysis, wait, then query
hprof-analyzer server heap.hprof &
curl -s -X POST http://127.0.0.1:7070/analyze
until curl -sf http://127.0.0.1:7070/status | grep -q '"ready"'; do sleep 1; done

# Report sections
curl -s 'http://127.0.0.1:7070/report/leaks?limit=5' | jq .
curl -s 'http://127.0.0.1:7070/report/overview?format=md'

# OQL query
curl -s http://127.0.0.1:7070/ -d 'SELECT COUNT(*) FROM java.lang.String'
```

See [docs/OQL.md, server subcommand](docs/OQL.md#server-subcommand) for the full endpoint reference, body format, NDJSON streaming, and error response shapes.

## Heap redaction

Before sharing a heap dump with colleagues, in a bug report, or with a vendor, you may want to zero out the data values while keeping the object graph intact. The `redact` subcommand does this in a single pass:

```sh
# Default: lean mode — zeroes all primitive array elements (byte[], char[], int[], …)
hprof-analyzer redact heap.hprof safe.hprof

# Complete mode — also zeroes scalar instance fields, static values, and annotation literals
hprof-analyzer redact --complete heap.hprof safe.hprof
```

Redacted dumps are readable by hprof-analyzer, Eclipse MAT (strict mode), jhat, and hprof-slurp. A sentinel `STRING` record with the fixed payload `hprof-analyzer:redacted:v1:<mode>` is appended after the `HPROF_HEAP_DUMP_END` record — a standard record type every parser accepts — so hprof-analyzer shows a "Redacted dump" banner in reports.

**Object graph preserved in both modes:**

Both lean and complete mode preserve every object reference field, so the heap reference graph — and therefore dominator tree, retained sizes, and leak suspects — is identical between the original and the redacted dump. If a class's field layout is unknown (rare in valid HROFs) or the instance data is longer than the known layout (subclass fields from an incomplete super chain), those bytes are also copied verbatim rather than zeroed, ensuring no reference edges are silently severed.

**Lean vs. complete mode:**

| Mode | What is zeroed | What survives |
|------|---------------|---------------|
| **Lean** (default, single-pass) | All primitive array elements (`byte[]`, `char[]`, `int[]`, `long[]`, etc.) — covers `String` values via their backing arrays | Scalar instance fields (`int`, `long`, etc. directly on objects); **JVM symbol table strings** (annotation literals, Spring EL expressions, `@RequestMapping` paths) |
| **Complete** (`--complete`, two-pass) | Everything lean zeros + scalar instance/static fields + non-structural JVM symbol table strings | Class names, field names, method names (preserved for browsability) |

**What survives lean mode that complete mode removes:**

The JVM symbol table (`STRING_IN_UTF8` records) holds class-file constant pool strings that are loaded at class load time. These include annotation attribute values and other string literals — separate from the heap `java.lang.String` instances whose backing arrays lean mode already zeros.

For example, a Spring Boot application dump will contain these as symbol table strings that survive lean mode:

```
${spring.info.build.location:classpath:META-INF/build-info.properties}
${error.path:/error}
${CONSOLE_LOG_THRESHOLD:-TRACE}
/owners/find
/owners/new
/vets
```

These are `@Value`/`@RequestMapping` literals baked into class files. They are not `String` heap objects, so lean mode's array-zeroing does not touch them. Use `--complete` when annotation strings or config-key patterns must not appear in the shared file.

**Coverage summary — redaction vs. secret detection:**

| Data source | `redact` lean | `redact --complete` | `detect-secrets` |
|-------------|:---:|:---:|:---:|
| `java.lang.String` values (field, map, list) | ✅ backing `byte[]`/`char[]` zeroed | ✅ | ✅ scanned |
| JVM symbol table — class/field/method names | ✅ | ✅ preserved for browsability | — (structural, not secrets) |
| JVM symbol table — annotation literals (`@Value`, `@RequestMapping`, Spring EL) | ✗ | ✅ zeroed | ✅ scanned |
| Raw `byte[]`/`char[]` not backing a String (crypto keys, password byte buffers) | ✅ zeroed | ✅ | ✗ not decoded |
| `StringBuilder` / `StringBuffer` / `CharBuffer` | ✅ backing `char[]` zeroed | ✅ | ✗ not scanned |
| Scalar instance fields (`int`, `long`, enum ordinals) | ✗ | ✅ | ✗ |
| CLASS_DUMP static primitive values | ✗ | ✅ | ✗ |

A standalone `hprof-redact` binary is also available for environments where a small dependency footprint matters (under 1 MB). The MCP server exposes redaction via the `redact` tool.

**Detecting a redacted dump (for tool authors):**

The redaction marker is a standard `STRING_IN_UTF8` record (tag `0x01`) appended *after* the final `HPROF_HEAP_DUMP_END` record — never inline in the heap-dump segment — so any conforming HPROF parser reads straight past it. Its layout:

```
u8   tag            = 0x01            (STRING_IN_UTF8)
u32  time           = 0               (zeroed)
u32  length         = id_size + N     (N = payload byte length)
id   string_id      = "REDACTED"      (ASCII, truncated to id_size, e.g. "REDA" for 4-byte ids)
u8[N] payload       = "hprof-analyzer:redacted:v1:<mode>"   (mode = "lean" | "complete")
```

Detection keys on the **payload prefix** `hprof-analyzer:redacted:v1:` (constant `REDACTED_SENTINEL_PREFIX`), not the string ID. There is no hashing or custom record type: the sentinel sits at the very end of the file where no genuine string record is written, and an accidental occurrence of the exact literal is negligible. Re-redacting a dump drops any pre-existing sentinel and writes a fresh one. (A legacy custom marker record, tag `0xDE`, from older hprof-analyzer versions is still *recognized* on read but never written — prefer the `STRING_IN_UTF8` sentinel above.)

## Secret detection

Heap dumps contain everything the JVM held in memory at the time of capture: database passwords, API keys, session tokens, bearer tokens, connection strings, and the personal data of whoever used the service. The `detect-secrets` subcommand scans **every** `String` value (in bounded batches of 250,000, so memory stays flat on huge dumps) and the JVM symbol table strings, and reports two groups:

- **Credentials** — [betterleaks](https://github.com/betterleaks/betterleaks) v1.10.1 patterns (about 415 of its 467 rules, MIT License) plus heap-dump-specific extras (JDBC URLs, JWT tokens, Spring Security encoded passwords, ...), `name=value` password assignments in system properties, environment variables, `-D` arguments and config text (`-Ddb.password=...`, `spring.datasource.password=...`), and any value held under a map key or field named like a password / secret / token / API key (placeholders such as `${...}`, `changeme` or `****` are ignored).
- **Personal data** — e-mail addresses, IBANs (ISO 13616 country length + mod-97 checksum, with or without spaces) and payment-card numbers (Luhn plus a known issuer prefix, with or without separators). Precision over recall: `@Override`, `git@github.com`, `icon@2x.png`, non-checksummed IBAN look-alikes and digits inside longer numbers are not reported. There is deliberately no "person name" rule. Where an object holds the value, the holder is shown (e.g. `shop.Customer.email`). Pass `--no-personal-data` to report credentials only.

```sh
# Human-readable output: one section per group, then per category (default)
hprof-analyzer detect-secrets heap.hprof

# Machine-readable TSV: CATEGORY<tab>CLASS.FIELD,...<tab>VALUE<tab>GROUP (credentials | personal-data)
hprof-analyzer detect-secrets --format tsv heap.hprof

# One JSON document: per-category counts plus every finding with its group
hprof-analyzer detect-secrets --format json heap.hprof

# Credentials only
hprof-analyzer detect-secrets --no-personal-data heap.hprof

# Print actual secret values instead of masking them
hprof-analyzer detect-secrets --verbatim heap.hprof
```

Values are masked by default (`sk-an****...****t-AA`; e-mails keep the first character and the domain, cards the last four digits). Pass `--verbatim` only in a secure context — the output will contain live credentials. After `redact` (lean), String contents are zeroed, so neither group reports anything from the heap; only literals in the JVM symbol table (class-file constants such as a default e-mail address in the source) remain, and `redact --complete` removes those too.

Skipped betterleaks rules: low-confidence rules and `skipReport` component rules (their entropy filters and word blocklists aren't implemented here, so they flood heap dumps with false positives), and the Alibaba Cloud rules, which match any 30–64-character alphanumeric value under a field or map key named `key` or `secret` — such as Spring bean names in `ConcurrentHashMap` keys. The key/value rule above is narrower on purpose: the key must END in password / passwd / passphrase / secret / token / api key / access key / private key / credential(s), and the value must look like a credential (at least 6 characters, no placeholder, not a number or boolean).

Attribution is included where possible: for each finding, the class and field name that held the string is shown (e.g. `com.example.Config.apiKey`), including `Map` entries where the key string names the credential (`Map["password"] → "s3cr3t"`, also for `System.getenv()` whose keys and values are wrapped in `ProcessEnvironment` objects). Symbol table findings are attributed as `JVM symbol table / STRING_IN_UTF8`.

**[Try it in the browser →](https://parttimenerd.github.io/hprof-analyzer/find-leaks/)** — runs entirely in WebAssembly, nothing is uploaded.

## Install

### Prebuilt binary (recommended)

No Rust, no Node.js. Download for your platform from the rolling [`nightly`](https://github.com/parttimenerd/hprof-analyzer/releases/tag/nightly) release (always tracks `main`):

| Platform | Archive |
| --- | --- |
| Linux x86_64 (glibc) | [`hprof-analyzer-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-unknown-linux-gnu.tar.gz) |
| Linux x86_64 (static musl) | [`hprof-analyzer-x86_64-unknown-linux-musl.tar.gz`](https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-unknown-linux-musl.tar.gz) |
| Linux aarch64 (glibc) | [`hprof-analyzer-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-aarch64-unknown-linux-gnu.tar.gz) |
| Linux aarch64 (static musl) | [`hprof-analyzer-aarch64-unknown-linux-musl.tar.gz`](https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-aarch64-unknown-linux-musl.tar.gz) |
| macOS (Apple Silicon) | [`hprof-analyzer-aarch64-apple-darwin.tar.gz`](https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-aarch64-apple-darwin.tar.gz) |
| Windows x86_64 | [`hprof-analyzer-x86_64-pc-windows-msvc.zip`](https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-pc-windows-msvc.zip) |

Use the musl build on minimal containers or older distros (no libc dependency).

```sh
curl -L https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-unknown-linux-gnu.tar.gz | tar xz
sudo mv hprof-analyzer-*/hprof-analyzer /usr/local/bin/
```

**Already installed?** Update to the latest nightly in one command:

```sh
hprof-analyzer update nightly
```

### With Homebrew (macOS / Linux)

```sh
brew tap parttimenerd/hprof-analyzer
brew trust parttimenerd/hprof-analyzer   # required once for third-party taps (Homebrew 6+)
brew install hprof-analyzer
```

Homebrew prints MCP setup instructions after install. To follow the rolling nightly build (macOS / Apple Silicon):

```sh
brew install --cask parttimenerd/hprof-analyzer/hprof-analyzer@nightly
```

### With Cargo

Requires Rust 1.85+. If you don't have it, install [rustup](https://rustup.rs/) first:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
cargo install hprof-analyzer
```

### From source

```sh
git clone https://github.com/parttimenerd/hprof-analyzer
cd hprof-analyzer
cargo build --release
# binary at target/release/hprof-analyzer
```

Node.js/npm is only needed if you modify the web sources under `web/src/`.

### Shell completions

`hprof-analyzer` ships tab-completion for **zsh**, **bash**, and **fish**. Completions filter file arguments by extension — only `.hprof` and related files are shown for dump inputs, and only `.json` files for report inputs.

**zsh**

```sh
hprof-analyzer completions zsh > "${fpath[1]}/_hprof-analyzer"
exec zsh   # reload the shell to activate completions
```

If you see a permission error, pick any directory on your `$fpath`:

```sh
echo $fpath
hprof-analyzer completions zsh > /usr/local/share/zsh/site-functions/_hprof-analyzer
exec zsh
```

**bash**

```sh
hprof-analyzer completions bash > ~/.local/share/bash-completion/completions/hprof-analyzer
# Or, for system-wide completions:
sudo hprof-analyzer completions bash > /etc/bash_completion.d/hprof-analyzer
```

Then open a new shell (or run `source ~/.local/share/bash-completion/completions/hprof-analyzer`) to activate.

## Upgrading

Three ways, depending on how you installed it.

**In-place (non-Homebrew installs)** — the binary replaces itself from GitHub
releases:

```sh
hprof-analyzer update latest    # latest stable release
hprof-analyzer update nightly   # rolling nightly build (tracks main)
hprof-analyzer update           # show versions + changelog, no changes
```

`update` downloads the archive for your platform, verifies the extracted
binary is a real executable, smoke-tests it, keeps a `.bak` backup, and swaps
it in atomically. On failure it cleans up and leaves the current binary
untouched. Homebrew-managed installs are detected and told to use
`brew upgrade` instead (self-replacing a brew symlink breaks the Cellar
layout).

**Homebrew** — the stable channel is the `hprof-analyzer` formula; the rolling
nightly build is the `hprof-analyzer@nightly` **cask** (macOS / Apple Silicon):

```sh
brew upgrade hprof-analyzer                # stable channel (latest tagged release)
brew upgrade --cask hprof-analyzer@nightly # nightly channel (rolling build from main)
```

To switch channels:

```sh
brew uninstall hprof-analyzer && brew install --cask hprof-analyzer@nightly      # stable → nightly
brew uninstall --cask hprof-analyzer@nightly && brew install hprof-analyzer      # nightly → stable
```

> The nightly cask tracks a rolling artifact and uses `version :latest` +
> `sha256 :no_check` (its bytes change on every push); the stable formula pins
> a checksum per release. If you see a checksum-mismatch error on the stable
> formula, run `brew update` to refresh the tap.

**Cargo**:

```sh
cargo install hprof-analyzer --force
```

**Shell completion** — generate a script for your shell and install it (e.g.
for zsh into a `$fpath` directory):

```sh
hprof-analyzer completions zsh
hprof-analyzer completions bash
hprof-analyzer completions fish
```

## Command reference

### Subcommand overview

```
hprof-analyzer <INPUT> [OUTPUT] [OPTIONS]

  <INPUT>   a .hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .tar.gz, or .tgz heap dump
              → analyze it and write a report
            a saved report .json[.gz] → re-render it to another format

Named subcommands:
  compare         Compare reports (MAT export vs ours, or two of ours across time)
  check-redacted  Check whether a dump was already redacted (exit 0 = redacted, 1 = not)
  completions     Generate a shell completion script
  detect-secrets  Scan a dump for credentials (keys, tokens, passwords) and personal data (e-mail, IBAN, cards)
  heap            Cached interactive analysis: query, browse, inspect, export-db (see above)
  mat             Generate Eclipse MAT index cache files
  mcp             Start the MCP server for AI assistant integration (Claude, Cline, etc.)
  query           Run OQL queries against a heap dump (no full report needed)
  redact          Zero primitive values in a dump while preserving the object graph
  repl            Interactive OQL shell (alias for `query <dump> --repl`)
  server          Serve OQL + report sections over HTTP
  update          Show available versions; `update latest|nightly` replaces this binary
  dev             Developer / diagnostic commands
```

### Analyze a dump

Output format is inferred from the extension; `-f` always wins. Stdout defaults to plain Markdown.

```sh
hprof-analyzer heap.hprof                    # plain Markdown to stdout
hprof-analyzer heap.hprof report.html        # HTML
hprof-analyzer heap.hprof report.json        # JSON
hprof-analyzer heap.hprof report.json.gz     # gzip-compressed JSON (~20× smaller)
hprof-analyzer heap.hprof -f md-graphs       # Markdown with ASCII graphs
```

Add `--find-duplicates` or `--collections` to enable the opt-in sections.

### Compare against a MAT export

```sh
hprof-analyzer heap.hprof report.json
hprof-analyzer compare mat mat_System_Overview.zip report.json
```

### Track growth across two dumps

```sh
hprof-analyzer early.hprof a.json
hprof-analyzer later.hprof b.json
hprof-analyzer compare reports a.json b.json
```

### Re-render a saved report

```sh
hprof-analyzer report.json                    # Markdown to stdout
hprof-analyzer report.json report.html        # HTML
hprof-analyzer report.json -f md-graphs       # Markdown with ASCII graphs
hprof-analyzer report.json.gz -f md-graphs    # reads .gz transparently
```

### Shell completions

```sh
hprof-analyzer completions zsh  > ~/.zsh/completions/_hprof-analyzer
hprof-analyzer completions bash > /etc/bash_completion.d/hprof-analyzer
```

### JSON schema

The JSON report format is described by [`docs/schema.json`](docs/schema.json) (JSON Schema draft-2020-12). To regenerate it after model changes:

```sh
hprof-analyzer dev emit-schema > schema/report.schema.json
cp schema/report.schema.json docs/schema.json
```

## Other tools

hprof-analyzer covers automated reports, OQL scripting, CI integration, AI-assisted triage, and low-memory environments. For hands-on GUI exploration — walking the object graph field by field, using analysis plugins — **[Eclipse MAT](https://eclipse.dev/mat/)** is a good complement. The two tools work well together: hprof-analyzer can [pre-generate MAT's cache files](#speeding-up-eclipse-mat) so MAT opens large dumps faster and at lower RSS.

If all you need is a class histogram, [`hprof-slurp`](https://github.com/agourlay/hprof-slurp) is faster and lighter because it never builds the dominator tree. That also means it cannot report retained sizes, leak suspects, root paths, or Top Consumers.

## Speeding up Eclipse MAT

If you use Eclipse MAT for interactive heap exploration, hprof-analyzer can reduce the time and memory needed for MAT's first open of a large dump.

MAT's first open of a 34 GB heap dump peaks at **~76 GB RSS** inside the JVM. hprof-analyzer generates the same cache files in a single pass at **~19 GB RSS**:

```sh
# Generate MAT cache files (low RSS, no JVM tuning needed)
hprof-analyzer mat caches heap.hprof

# Now open heap.hprof in MAT as usual — it detects the cache and skips parsing
```

MAT auto-detects the cache: if the index files are present and newer than the `.hprof`, it prints "Reopening parsed heap dump file" and skips its own parser.

If you also want hprof-analyzer's own report, generate both in one pass (single hprof read, shared pipeline):

```sh
hprof-analyzer heap.hprof --mat /path/to/heap-dir/ report.html
```

See [`docs/mat-cache.md`](docs/mat-cache.md) for the full list of generated files, known divergences from MAT's output, and the RSS budget details.

## Performance

Measured on an AMD Ryzen Threadripper PRO 3995WX (64 cores / 128 threads) with 123 GiB RAM, Linux, <!-- bench:commit -->commit [`63634840`](https://github.com/parttimenerd/hprof-analyzer/commit/63634840), 2026-12-16<!-- /bench:commit -->, one run at a time on an otherwise idle machine (dumps under 5 GiB: best of 3). "Basic" = default analysis; "Full" = `--full-analysis` (`--obj-graph --collections --find-duplicates`). Wall-clock in `m:ss` or `s`. RSS is peak. The analysis is single-threaded. Regenerate with [`scripts/update-bench.sh`](scripts/update-bench.sh). The `heap report` / MCP `load_dump` cached path adds ~5–6 GiB peak RSS on large dumps (e.g. 19.5 GiB on the 34 GiB dump) due to cache management overhead; wall time is comparable.

<!-- bench:plain -->
| Workload | Dump size | Wall basic | RSS basic | Wall full | RSS full |
|----------|-----------|------------|-----------|-----------|----------|
| Renaissance scala-doku | 51 MiB | 1.1 s | 135 MiB | 2.1 s | 214 MiB |
| gauss-mix | 70 MiB | 1.0 s | 121 MiB | 1.7 s | 186 MiB |
| naive-bayes | 1.2 GiB | 2.2 s | 197 MiB | 3.8 s | 303 MiB |
| VS Code JVM | 1.0 GiB | 15.9 s | 530 MiB | 22.2 s | 716 MiB |
| HeapothesYs 16g | 10.3 GiB | 58.4 s | 1.03 GiB | 1:21 | 1.93 GiB |
| HeapothesYs 28g | 19.5 GiB | 1:58 | 1.86 GiB | 2:37 | 3.52 GiB |
| Real-world 34g | 33.4 GiB | 10:48 | 13.16 GiB | 12:28 | 16.98 GiB |
<!-- /bench:plain -->

### Compressed dumps (`.hprof.gz`)

hprof-analyzer reads gzip, zip and tar(.gz) dumps directly, without unpacking them to disk. Each pass decompresses the stream again (pure-Rust `zlib-rs`, ~800 MB/s single-threaded), so compressed dumps take longer than plain ones; peak RSS is the same. Same machine and method as above; `.gz` files made with `gzip -6`.

<!-- bench:gz -->
| Workload | .gz size | Wall basic | RSS basic | Wall full | RSS full |
|----------|----------|------------|-----------|-----------|----------|
| Renaissance scala-doku | 9 MiB | 1.3 s | 135 MiB | 2.3 s | 215 MiB |
| gauss-mix | 17 MiB | 1.3 s | 119 MiB | 2.1 s | 187 MiB |
| naive-bayes | 198 MiB | 6.6 s | 196 MiB | 9.7 s | 301 MiB |
| VS Code JVM | 231 MiB | 20.7 s | 523 MiB | 28.4 s | 711 MiB |
| Real-world 34g | 5.7 GiB | 12:55 | 13.16 GiB | 14:56 | 16.97 GiB |
<!-- /bench:gz -->

For dumps ≥ 1 GiB, peak RSS is well below the dump size and needs no heap-size tuning. The standard `hprof-analyzer <dump>` command writes no files to disk. The `heap` subcommands and MCP server write a `<dump>.hprof-cache/` directory alongside the dump on first use; subsequent calls reuse it for sub-second load times. Delete it to force re-analysis or free disk space.

<details>
<summary>Comparison with Eclipse MAT 1.17.0</summary>

Eclipse MAT was run with `ParseHeapDump.sh -Xmx60g` (default parse, no extra report IDs); MAT figures from 2026-11-02, hprof-analyzer figures basic mode as in the table above.

<!-- bench:mat -->
| Workload | Dump size | Wall (hprof-analyzer) | RSS (hprof-analyzer) | Wall (MAT) | RSS (MAT) |
|----------|-----------|----------------------|---------------------|------------|-----------|
| Renaissance scala-doku | 51 MiB | 1.1 s | 135 MiB | 4.8 s | 1.32 GiB |
| gauss-mix | 70 MiB | 1.0 s | 121 MiB | 4.0 s | 1.31 GiB |
| naive-bayes | 1.3 GiB | 2.2 s | 197 MiB | 5.3 s | 1.44 GiB |
| VS Code JVM | 1.1 GiB | 15.9 s | 530 MiB | 27.5 s | 4.39 GiB |
| HeapothesYs 16g | 11 GiB | 58.4 s | 1.03 GiB | 1:02 | 5.83 GiB |
| HeapothesYs 28g | 20 GiB | 1:58 | 1.86 GiB | 1:55 | 7.39 GiB |
| Real-world 34g | 34 GiB | 10:48 | 13.16 GiB | 19:18 | 79.73 GiB |
<!-- /bench:mat -->

Correctness is validated against MAT 1.17.0: the `compare mat` subcommand diffs a MAT System Overview export against our JSON, and the parity fixtures gate on it.

**Disk footprint.** MAT writes a persistent binary index alongside the dump on first open (typically ~15–20% of the dump size for large dumps, up to 1× for small dumps). Measured sizes: 51 MiB dump → ~50 MiB index; 11 GiB dump → ~1.6 GiB index; 20 GiB dump → ~3.2 GiB index; a 34 GiB dump is projected at 15–25 GiB (index files total).

</details>

## How it works

A first pass ([`src/pass1.rs`](src/pass1.rs)) indexes classes and object addresses; a second pass ([`src/pass2/`](src/pass2/)) decodes fields and builds the reference graph; [`src/dominator.rs`](src/dominator.rs) computes the dominator tree and retained sizes; [`src/report/`](src/report/) turns the result into the triage, leak suspects and report sections. Each module's doc comment describes its data structures.

## Contributing

Contributions are welcome — bug fixes, features, documentation, and test coverage. See **[CONTRIBUTING.md](CONTRIBUTING.md)** for the full guide: project structure, build instructions, testing strategy, cache invalidation gotchas, and the web frontend development cycle.

Quick start for contributors:

```sh
git clone https://github.com/parttimenerd/hprof-analyzer
cd hprof-analyzer
cargo build --release
cargo test --release
cargo fmt --all -- --check
cargo clippy --release --all-targets -- -D warnings
```

CI runs the same `fmt`, `clippy`, and `test` steps on stable Rust (1.85+). Node.js is only needed if you modify the web frontend (`web/src/`).

## Documentation

Full guides and reference documentation are in the [`docs/`](docs/) directory:

- **[Getting Started](docs/getting-started.md)** — installation, first report, common workflows
- **[OQL Reference](docs/OQL.md)** — full query language specification with worked examples
- **[Object Graph Explorer](docs/obj-graph.md)** — interactive object navigation in HTML reports
- **[Troubleshooting](docs/troubleshooting.md)** — common issues and solutions
- **[MAT Cache Generation](docs/mat-cache.md)** — speeding up Eclipse MAT's first open
- **[Documentation Index](docs/README.md)** — complete list of all docs

## Support & Feedback

Bug reports, feature requests, and contributions are welcome via [GitHub issues](https://github.com/parttimenerd/hprof-analyzer/issues).

## License

MIT. See [LICENSE](LICENSE).

Copyright 2026 SAP SE or an SAP affiliate company, Johannes Bechberger and contributors.
