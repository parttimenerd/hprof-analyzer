# Getting Started

## Installation

### Prebuilt binary (recommended)

No Rust, no Node.js required.

```bash
# macOS (Apple Silicon)
curl -L https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-aarch64-apple-darwin.tar.gz | tar xz
sudo mv hprof-analyzer-*/hprof-analyzer /usr/local/bin/

# Linux (x86_64, glibc)
curl -L https://github.com/parttimenerd/hprof-analyzer/releases/download/nightly/hprof-analyzer-x86_64-unknown-linux-gnu.tar.gz | tar xz
sudo mv hprof-analyzer-*/hprof-analyzer /usr/local/bin/
```

See the [nightly release page](https://github.com/parttimenerd/hprof-analyzer/releases/tag/nightly) for all platforms (Linux aarch64, Linux musl, Windows x86_64).

### Homebrew (macOS / Linux)

```bash
brew tap parttimenerd/hprof-analyzer
brew trust parttimenerd/hprof-analyzer   # required once for third-party taps
brew install hprof-analyzer
```

### Build from source (Rust ≥ 1.85)

```bash
git clone https://github.com/parttimenerd/hprof-analyzer
cd hprof-analyzer
cargo build --release
# binary at target/release/hprof-analyzer
```

## Taking a heap dump

From a running JVM:

```bash
# jmap (any JDK)
jmap -dump:live,format=b,file=/tmp/app.hprof <pid>

# jcmd (JDK 9+)
jcmd <pid> GC.heap_dump /tmp/app.hprof

# Via JVM flag at startup (triggers on OutOfMemoryError)
java -XX:+HeapDumpOnOutOfMemoryError -XX:HeapDumpPath=/tmp/dumps ...
```

The `:live` qualifier triggers a GC before the dump — use it to exclude unreachable objects.

**Tip:** write compressed dumps directly. On demand, on any JDK from 11: `jcmd <pid> GC.heap_dump -gz=1 heap.hprof.gz`. On OutOfMemoryError: add `-XX:HeapDumpGzipLevel=1` next to `-XX:+HeapDumpOnOutOfMemoryError` (the JVM writes `java_pid<pid>.hprof.gz`); that flag needs a newer JDK (verified on 21, 25, 26) — **JDK 11 refuses to start with it**. Gzip dumps are typically 5–10× smaller, making them faster to copy off the production machine.

## Your first report

```bash
hprof-analyzer app.hprof report.html
```

Open `report.html` in any browser. No server required — the file is fully self-contained.

The tool reads `.hprof`, `.hprof.gz`, `.hprof.zip`, `.hprof.tar.gz`, `.tar.gz`, and `.tgz` directly — no manual decompression needed.

**Truncated dumps are detected.** If the JVM was killed mid-dump or the file was copied incompletely, the dump still analyzes: the default command emits a partial report covering the records that were fully written, with no warning on stderr — the only trace is `truncated_input: true` in the JSON output. `heap summary`, `heap report`, and `heap load` additionally refuse a truncated plain `.hprof` unless you pass `--force`; `heap summary --force` proceeds with a loud warning on stderr. The gate applies to plain `.hprof` only — gzip/zip/tar inputs are always lenient.

## What the report shows

| Section | What it answers |
|---------|----------------|
| System Overview | Heap size, GC roots, class/classloader breakdown |
| Leak Suspects | Objects with unexpectedly high retained heap; path to GC root |
| Top Consumers | By class, by package (zoomable treemap), biggest individual objects |
| Threads | Live threads and their local references |
| Collections | Fill ratios, collision rates, wasted capacity (opt-in: `--collections`) |
| Duplicate Strings | Content-identical `String` objects (opt-in: `--find-duplicates`) |
| OQL Results | Results of embedded queries (opt-in: `--query`) |

## Common workflows

### Find the leak suspect

```bash
hprof-analyzer app.hprof report.html
```

Open **Leak Suspects** in the report. The top entry usually names the class and shows its path to a GC root.

### Drill into the biggest objects

```bash
hprof-analyzer app.hprof report.html --obj-graph
```

Open **Top Consumers → Biggest Objects**. Click any row to open the Object Graph Explorer — outbound refs, inbound refs, dominator chain, and path to GC root. See [Object Graph Explorer](obj-graph.md) for details.

### Ad-hoc query

```bash
hprof-analyzer query app.hprof --query 'SELECT * FROM java.lang.Thread'
```

### Interactive REPL

```bash
hprof-analyzer query app.hprof --repl
```

Starts a readline-equipped shell with tab completion, result history, and inline chart directives. See [OQL](OQL.md).

### Repeated exploration with fast cached access

```bash
# First run: full analysis, writes cache alongside the dump
hprof-analyzer heap summary app.hprof

# All subsequent runs load from cache in ~1 s
hprof-analyzer heap histogram app.hprof
hprof-analyzer heap report app.hprof --section leaks
hprof-analyzer heap query app.hprof --oql "SELECT COUNT(*) FROM java.lang.String"
hprof-analyzer heap browse app.hprof      # dominator tree
```

The cache lives at `<dump>.hprof-cache/` alongside the file.

### Compare two snapshots for memory growth

```bash
hprof-analyzer before.hprof before.json
hprof-analyzer after.hprof after.json
hprof-analyzer compare reports before.json after.json
```

### Everything at once

```bash
hprof-analyzer app.hprof report.html --full-analysis
```

Equivalent to `--obj-graph --collections --find-duplicates`. Adds ~330 MB peak RSS.

## Output formats

| Extension / flag | Format |
|-----------------|--------|
| `.html` / `-f html` | Self-contained HTML (default for most users) |
| `.json` / `-f json` | Canonical machine-readable JSON |
| `.md` / `-f md` | Plain Markdown |
| `-f md-graphs` | Markdown with ASCII charts |

## MCP server (AI-assisted analysis)

```bash
claude mcp add hprof -- hprof-analyzer mcp
```

Once registered, Claude can load dumps, run OQL queries, browse the dominator tree, traverse inbound references, and redact dumps directly. See the [README MCP section](../README.md#mcp-server) for full setup instructions for Claude Desktop and Cline.

Key traversal tools:
- `browse_dominators` — navigate the dominator tree downward from the GC root
- `get_dominator_path` — walk the retention chain upward from an object to the GC root
- `get_outbound_references` — what does this object reference? (requires `with_graph: true`)
- `get_retained_set` — what would be freed if this object were collected? Optional `class_filter`
- `inspect_object` — class, sizes, and up to 20 inbound referrers
- `find_incoming_references` — full inbound referrer list (requires `load_dump` with `with_graph: true`)
- `find_incoming_references_by_class` — who holds all instances of a given class?

## Redacting a dump before sharing

```bash
# Lean mode (default): zeroes all primitive array elements
hprof-analyzer redact app.hprof safe.hprof

# Complete mode: also zeroes scalar instance fields
hprof-analyzer redact --complete app.hprof safe.hprof
```

The output stays a valid HPROF file that every tool can open: the redaction is marked with a sentinel `STRING` record (payload `hprof-analyzer:redacted:v1:<mode>`) appended after the `HPROF_HEAP_DUMP_END` record — a standard record type, so Eclipse MAT (strict mode), jhat, and hprof-slurp all parse it.

## Updating

```bash
hprof-analyzer update nightly   # replace the running binary with the latest nightly
hprof-analyzer update           # show current version + latest nightly, no changes
```

## Shell completions

```bash
# zsh
hprof-analyzer completions zsh > "${fpath[1]}/_hprof-analyzer"

# bash
hprof-analyzer completions bash >> ~/.bash_completion

# fish
hprof-analyzer completions fish > ~/.config/fish/completions/hprof-analyzer.fish
```

## Next steps

Now that you're up and running, explore the deeper capabilities:

- **[OQL Reference](OQL.md)** — the full query language: grammar, aggregates, joins, GROUP BY, visualization directives, and 20+ worked examples.
- **[Object Graph Explorer](obj-graph.md)** — interactive MAT-style navigation of the heap directly inside the HTML report.
- **[Speeding up Eclipse MAT](mat-cache.md)** — generate MAT cache files at a fraction of MAT's memory cost.
- **[AI-assisted analysis](../README.md#mcp-server)** — register the MCP server and let Claude, Cline, or another AI assistant help investigate.
- **[Troubleshooting](troubleshooting.md)** — solutions for common issues (macOS Gatekeeper, OQL gotchas, performance tips).
- **[Sample reports](https://parttimenerd.github.io/hprof-analyzer/reports/)** — see what each output format looks like on a real dump.
