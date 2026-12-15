#!/usr/bin/env bash
# Regenerate the README performance tables (plain .hprof and .hprof.gz).
#
# Must run on the benchmark machine (Linux, GNU /usr/bin/time -v, enough RAM),
# one run at a time on an otherwise idle machine.
#
# Usage:
#   scripts/update-bench.sh [options]
#
# Options:
#   --skip-hprof        Reuse cached hprof-analyzer numbers (no runs).
#   --skip-34g          Skip the 34 GiB real-world dump (plain + gz, ~1 h).
#   --skip-heapothesys  Skip the HeapothesYs 16g/28g dumps.
#   --skip-gz           Skip the .hprof.gz table.
#   --gz-all            Also benchmark .gz copies of the HeapothesYs dumps
#                       (needs ~10 GB extra disk for the compressed copies).
#   --run-mat           Re-run Eclipse MAT (otherwise its README columns stay).
#   --work-dir DIR      Logs, cache, outputs, .gz copies (default ~/hprof-bench).
#
# Environment:
#   BIN        hprof-analyzer binary (default target/release/hprof-analyzer)
#   COMMIT     commit shown in the README (default: git rev-parse HEAD)
#   DUMPS_DIR  fixture directory (default /home/i560383/test-heapdumps)
#   MAT        MAT ParseHeapDump.sh (default /home/i560383/mat/mat/ParseHeapDump.sh)
#   README     README to rewrite (default <repo>/README.md)
#
# Dumps under 5 GiB are measured best of 3 (fastest wall time); larger ones
# once. .gz copies are made once with `gzip -6` and reused; an existing
# `<dump>.gz` next to a dump (default gzip level) is used as is. Results are
# cached per (workload, format, mode) in the work dir, so an interrupted run
# resumes with --skip-hprof for what was already measured. The README tables are
# replaced between the `<!-- bench:... -->` markers; review the diff and
# commit it yourself.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${BIN:-$REPO_ROOT/target/release/hprof-analyzer}"
MAT="${MAT:-/home/i560383/mat/mat/ParseHeapDump.sh}"
DUMPS_DIR="${DUMPS_DIR:-/home/i560383/test-heapdumps}"
README="${README:-$REPO_ROOT/README.md}"
WORK="${HOME}/hprof-bench"

SKIP_HPROF=0 SKIP_34G=0 SKIP_HEAPO=0 SKIP_GZ=0 GZ_ALL=0 RUN_MAT=0
while (($#)); do
  case $1 in
    --skip-hprof) SKIP_HPROF=1 ;;
    --skip-34g) SKIP_34G=1 ;;
    --skip-heapothesys) SKIP_HEAPO=1 ;;
    --skip-gz) SKIP_GZ=1 ;;
    --gz-all) GZ_ALL=1 ;;
    --run-mat) RUN_MAT=1 ;;
    --work-dir) WORK="$2"; shift ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

if [[ ! -x "$BIN" ]]; then
  echo "error: binary not found: $BIN (cargo build --release --features native)" >&2
  exit 1
fi
COMMIT="${COMMIT:-$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)}"
mkdir -p "$WORK/logs" "$WORK/out" "$WORK/gz"
CACHE="$WORK/results.tsv" # tag<TAB>wall_seconds<TAB>rss_kb
touch "$CACHE"

# ── Helpers ─────────────────────────────────────────────────────────────────

# GNU time -v log → "WALL_SECONDS RSS_KB"
parse_time_log() {
  local wall rss
  wall=$(grep "Elapsed (wall clock)" "$1" | sed 's/.*: //' | tr -d '[:space:]')
  rss=$(grep "Maximum resident set size" "$1" | sed 's/.*: //' | tr -d '[:space:]')
  awk -v t="$wall" -v r="$rss" 'BEGIN {
    n = split(t, a, ":");
    s = (n == 3) ? a[1]*3600 + a[2]*60 + a[3] : (n == 2) ? a[1]*60 + a[2] : a[1];
    print s, r
  }'
}

cached() { awk -F'\t' -v t="$1" '$1 == t { w = $2 "\t" $3 } END { if (w) print w }' "$CACHE"; }
store() { grep -v -P "^\Q$1\E\t" "$CACHE" > "$CACHE.new" || true; printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$CACHE.new"; mv "$CACHE.new" "$CACHE"; }

# run_hprof TAG DUMP REPEATS [FLAGS...]: best (fastest) of REPEATS runs.
run_hprof() {
  local tag=$1 dump=$2 reps=$3; shift 3
  local best_w="" best_r="" i w r
  for ((i = 1; i <= reps; i++)); do
    /usr/bin/time -v "$BIN" "$dump" "$WORK/out/$tag.json" --format json "$@" \
      > /dev/null 2> "$WORK/logs/$tag.$i.log" || { echo "  FAILED: see $WORK/logs/$tag.$i.log" >&2; return 1; }
    read -r w r <<< "$(parse_time_log "$WORK/logs/$tag.$i.log")"
    if [[ -z $best_w ]] || awk -v a="$w" -v b="$best_w" 'BEGIN { exit !(a < b) }'; then
      best_w=$w best_r=$r
    fi
  done
  store "$tag" "$best_w" "$best_r"
  printf '  %-28s %8.1f s  %8d KB\n' "$tag" "$best_w" "$best_r"
}

run_mat() {
  local tag=$1 dump=$2 dir base
  dir=$(dirname "$dump"); base=$(basename "$dump" .hprof)
  find "$dir" -maxdepth 1 -name "${base}*.index" -delete 2>/dev/null || true # cold parse
  /usr/bin/time -v bash "$MAT" -Xmx60g "$dump" > "$WORK/logs/$tag.log" 2>&1 || true
  read -r w r <<< "$(parse_time_log "$WORK/logs/$tag.log")"
  store "$tag" "$w" "$r"
}

# gz copy of DUMP (made once, `gzip -6` = the CLI default level).
gz_of() {
  if [[ -s "$1.gz" ]]; then echo "$1.gz"; return; fi # an existing copy next to the dump
  local gz="$WORK/gz/$(basename "$1").gz"
  [[ -s $gz ]] || { echo "  compressing $(basename "$1")…" >&2; gzip -6 -c "$1" > "$gz.part" && mv "$gz.part" "$gz"; }
  echo "$gz"
}

human_size() {
  awk -v b="$(stat -c %s "$1")" 'BEGIN {
    if (b >= 1073741824) printf "%.1f GiB", b / 1073741824; else printf "%.0f MiB", b / 1048576 }'
}

# ── Workloads: tag | label | dump | big (single run) | heapothesys ─────────

R34="$DUMPS_DIR/pc52bs2job-triage-c475689d4-brk4b-20260617_145230.hprof"
WORKLOADS=(
  "scala-doku|Renaissance scala-doku|$DUMPS_DIR/dump_2_scala-doku.hprof|0|0"
  "gauss-mix|gauss-mix|$DUMPS_DIR/dump_7_gauss-mix.hprof|0|0"
  "naive-bayes|naive-bayes|$DUMPS_DIR/dump_5_naive-bayes.hprof|0|0"
  "vscode|VS Code JVM|$DUMPS_DIR/dump_vscode.hprof|0|0"
  "h16g|HeapothesYs 16g|$DUMPS_DIR/heapothesys/hyperalloc_16g.hprof|1|1"
  "h28g|HeapothesYs 28g|$DUMPS_DIR/heapothesys/hyperalloc_28g.hprof|1|1"
  "r34g|Real-world 34g|$R34|1|0"
)

included() { # tag big heapo
  [[ $1 == r34g && $SKIP_34G == 1 ]] && return 1
  [[ $3 == 1 && $SKIP_HEAPO == 1 ]] && return 1
  return 0
}

# ── Runs ────────────────────────────────────────────────────────────────────

if ((SKIP_HPROF == 0)); then
  for w in "${WORKLOADS[@]}"; do
    IFS='|' read -r tag label dump big heapo <<< "$w"
    included "$tag" "$big" "$heapo" || continue
    reps=$((big ? 1 : 3))
    echo "=== $label (.hprof) ==="
    run_hprof "${tag}.plain.basic" "$dump" "$reps"
    run_hprof "${tag}.plain.full" "$dump" "$reps" --full-analysis
    if ((SKIP_GZ == 0)) && { ((heapo == 0)) || ((GZ_ALL == 1)); }; then
      echo "=== $label (.hprof.gz) ==="
      gz=$(gz_of "$dump")
      run_hprof "${tag}.gz.basic" "$gz" "$reps"
      run_hprof "${tag}.gz.full" "$gz" "$reps" --full-analysis
    fi
  done
fi
if ((RUN_MAT == 1)); then
  for w in "${WORKLOADS[@]}"; do
    IFS='|' read -r tag label dump big heapo <<< "$w"
    included "$tag" "$big" "$heapo" || continue
    echo "=== MAT $label ==="
    run_mat "${tag}.mat" "$dump"
  done
fi

# ── Tables ──────────────────────────────────────────────────────────────────

fmt_cell() { # tag → "wall | rss" (or "— | —" when not measured)
  local v; v=$(cached "$1")
  if [[ -z $v ]]; then echo "— | —"; return; fi
  awk -F'\t' -v v="$v" 'BEGIN {
    split(v, a, "\t"); s = a[1]; kb = a[2];
    if (s < 60) w = sprintf("%.1f s", s); else w = sprintf("%d:%02d", int(s / 60), int(s % 60));
    if (kb < 1048576) r = sprintf("%d MiB", kb / 1024); else r = sprintf("%.2f GiB", kb / 1048576);
    print w " | " r }'
}

PLAIN="| Workload | Dump size | Wall basic | RSS basic | Wall full | RSS full |
|----------|-----------|------------|-----------|-----------|----------|"
GZ="| Workload | .gz size | Wall basic | RSS basic | Wall full | RSS full |
|----------|----------|------------|-----------|-----------|----------|"
MATROWS=""
for w in "${WORKLOADS[@]}"; do
  IFS='|' read -r tag label dump big heapo <<< "$w"
  [[ -f $dump ]] || continue
  basic=$(fmt_cell "$tag.plain.basic")
  [[ $basic == "— | —" ]] && continue
  PLAIN+=$'\n'"| $label | $(human_size "$dump") | $basic | $(fmt_cell "$tag.plain.full") |"
  gz="$WORK/gz/$(basename "$dump").gz"
  [[ -s "$dump.gz" ]] && gz="$dump.gz"
  if [[ -s $gz && $(fmt_cell "$tag.gz.basic") != "— | —" ]]; then
    GZ+=$'\n'"| $label | $(human_size "$gz") | $(fmt_cell "$tag.gz.basic") | $(fmt_cell "$tag.gz.full") |"
  fi
  MATROWS+="$label"$'\t'"$basic"$'\t'"$(fmt_cell "$tag.mat")"$'\n'
done

python3 - "$README" "$COMMIT" "$(date +%Y-%m-%d)" "$PLAIN" "$GZ" "$MATROWS" "$RUN_MAT" <<'PYEOF'
import re, sys
path, commit, date, plain, gz, matrows, run_mat = sys.argv[1:8]
text = open(path).read()

def put(name, body, block=True):
    """Replace the text between <!-- bench:NAME --> and <!-- /bench:NAME -->
    (on their own lines for tables, inline for the commit reference)."""
    global text
    pat = re.compile(rf"(<!-- bench:{name} -->).*?(<!-- /bench:{name} -->)", re.S)
    if not pat.search(text):
        sys.exit(f"README has no <!-- bench:{name} --> … <!-- /bench:{name} --> markers")
    inner = f"\n{body}\n" if block else body
    text = pat.sub(lambda m: m.group(1) + inner + m.group(2), text)

link = f"[`{commit}`](https://github.com/parttimenerd/hprof-analyzer/commit/{commit})"
put("commit", f"commit {link}, {date}", block=False)
put("plain", plain)
put("gz", gz)

# MAT comparison: refresh our columns; keep MAT's unless --run-mat.
def mat_table(old):
    rows = {}
    for line in old.splitlines()[2:]:
        cells = [c.strip() for c in line.strip("|").split("|")]
        if len(cells) == 6:
            rows[cells[0]] = cells
    out = old.splitlines()[:2]
    for line in matrows.strip("\n").splitlines():
        label, ours, mat = line.split("\t")
        prev = rows.get(label)
        size = prev[1] if prev else "—"
        mat_cells = mat if (run_mat == "1" and mat != "— | —") else (
            " | ".join(prev[4:6]) if prev else "— | —")
        out.append(f"| {label} | {size} | {ours} | {mat_cells} |")
    return "\n".join(out)

m = re.search(r"(<!-- bench:mat -->\n)(.*?)(\n<!-- /bench:mat -->)", text, re.S)  # block
if m:
    text = text[:m.start(2)] + mat_table(m.group(2)) + text[m.end(2):]
open(path, "w").write(text)
print(f"{path} updated.")
PYEOF

echo
echo "Results: $CACHE   Logs: $WORK/logs"
git -C "$REPO_ROOT" diff --stat -- "$README" 2>/dev/null || true
