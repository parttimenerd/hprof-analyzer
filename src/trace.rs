//! Lightweight RSS tracing. Reads /proc/self/statm and prints resident MB at
//! labeled points. Gated behind a process-global flag set from `--trace-rss`
//! so production runs stay silent and pay no cost beyond an atomic load.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, Ordering};

static TRACE: AtomicBool = AtomicBool::new(false);

/// Enable or disable RSS tracing process-wide (set once from `--trace-rss`).
pub fn set_enabled(on: bool) {
    TRACE.store(on, Ordering::Relaxed);
}

/// Whether RSS tracing is currently on (cheap atomic load on the hot path).
pub fn enabled() -> bool {
    TRACE.load(Ordering::Relaxed)
}

/// Resident set size in MB. Linux reads /proc/self/statm; macOS uses getrusage.
fn rss_mb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string("/proc/self/statm") {
            Ok(s) => {
                let resident_pages: u64 = s
                    .split_whitespace()
                    .nth(1)
                    .and_then(|f| f.parse().ok())
                    .unwrap_or(0);
                resident_pages * 4096 / (1024 * 1024)
            }
            Err(_) => 0,
        }
    }
    #[cfg(all(not(target_os = "linux"), unix))]
    {
        // getrusage RUSAGE_SELF: ru_maxrss is bytes on macOS, KB on Linux.
        let mut ru = unsafe { std::mem::zeroed::<libc::rusage>() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } == 0 {
            // macOS ru_maxrss is bytes
            ru.ru_maxrss as u64 / (1024 * 1024)
        } else {
            0
        }
    }
    #[cfg(not(any(target_os = "linux", unix)))]
    {
        0
    }
}

/// Peak resident set in MB. On Linux uses VmHWM from /proc/self/status.
/// On macOS getrusage already returns the high-water mark (ru_maxrss).
fn peak_mb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string("/proc/self/status") {
            Ok(s) => s
                .lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|kb| kb.parse::<u64>().ok())
                .map(|kb| kb / 1024)
                .unwrap_or(0),
            Err(_) => 0,
        }
    }
    #[cfg(all(not(target_os = "linux"), unix))]
    {
        rss_mb() // on macOS ru_maxrss is already the peak HWM
    }
    #[cfg(not(any(target_os = "linux", unix)))]
    {
        0
    }
}

/// Print `label RSS=NNNN MB (peak NNNN)` to stderr if tracing is enabled, and
/// record the point for `--perf-report`.
pub fn probe(label: &str) {
    mark(label);
    if enabled() {
        eprintln!(
            "[trace-rss] {label} RSS={} MB (peak {} MB)",
            rss_mb(),
            peak_mb()
        );
    }
}

// glibc malloc_trim: return free memory from the top of the heap to the OS.
// Declared directly (no libc crate). glibc-only: absent on macOS/BSD libc AND
// on musl (static-musl builds link against musl, which has no malloc_trim), so
// the guard is target_env = "gnu", not just target_os = "linux".
#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

/// Ask the allocator to return freed pages to the OS. Called after large Vecs
/// are dropped at stage boundaries so freed arenas do not inflate peak RSS
/// (glibc otherwise retains freed pages, pushing the high-water mark ~3-4 GB
/// above the genuinely-live set). Safe: malloc_trim only releases already-free
/// memory. Gated to run always (cheap: one syscall-ish call per stage).
/// No-op where glibc malloc_trim is unavailable (macOS dev builds, musl).
pub fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        malloc_trim(0);
    }
}

/// Drop a large `Vec` and hint the OS to reclaim its pages via MADV_FREE.
/// MADV_FREE (Linux 4.5+) marks the pages as reclaimable under memory pressure
/// without immediately decommitting them, so glibc's allocator can still read
/// its own free-list metadata written during drop(v). MADV_DONTNEED was used
/// previously but it forces an immediate zero-fill on next access, which
/// corrupts glibc's heap bookkeeping (double-free / corruption crash). No-op on
/// non-Linux and on kernels predating MADV_FREE.
pub fn drop_vec<T>(v: Vec<T>) {
    #[cfg(target_os = "linux")]
    {
        let ptr = v.as_ptr() as *mut libc::c_void;
        let bytes = v.capacity() * std::mem::size_of::<T>();
        drop(v);
        if bytes >= 1 << 20 {
            unsafe {
                // MADV_FREE = 8. Use the raw constant to avoid a libc version
                // dependency; it has been stable since Linux 4.5 (2016).
                libc::madvise(ptr, bytes, 8 /* MADV_FREE */);
            }
        }
        return;
    }
    #[allow(unreachable_code)]
    drop(v);
}

// ── --perf-report: one timeline of phase markers ─────────────────────────────
//
// Every RSS probe (`probe`) and every HPROF_TIMING phase marker (`t_phase!`,
// `t_pipe!`, `t_dark!`, `t_bm!`) also calls `mark`. With `--perf-report <path>`
// each mark records wall time since process start, RSS, peak RSS (VmHWM), CPU
// time (user+sys) and bytes read so far, so a step's duration, CPU share, I/O
// and peak growth are the deltas between consecutive marks. Off: one atomic
// load per mark.

static PERF: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_family = "wasm"))]
struct PerfMark {
    label: String,
    t_s: f64,
    rss_mb: u64,
    peak_mb: u64,
    cpu_s: f64,
    read_mb: Option<u64>,
}

#[cfg(not(target_family = "wasm"))]
static PERF_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
#[cfg(not(target_family = "wasm"))]
static PERF_MARKS: std::sync::Mutex<Vec<PerfMark>> = std::sync::Mutex::new(Vec::new());

/// Turn the `--perf-report` recorder on (before the analysis starts).
pub fn perf_enable() {
    #[cfg(not(target_family = "wasm"))]
    {
        PERF_START.get_or_init(std::time::Instant::now);
        PERF.store(true, Ordering::Relaxed);
        mark("start");
    }
}

/// Whether `--perf-report` recording is on.
pub fn perf_enabled() -> bool {
    PERF.load(Ordering::Relaxed)
}

/// CPU time (user + system) of this process so far, in seconds.
#[cfg(not(target_family = "wasm"))]
fn cpu_s() -> f64 {
    #[cfg(unix)]
    {
        let mut ru = unsafe { std::mem::zeroed::<libc::rusage>() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } == 0 {
            let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
            return tv(ru.ru_utime) + tv(ru.ru_stime);
        }
        0.0
    }
    #[cfg(not(unix))]
    {
        0.0
    }
}

/// Bytes read through read(2) so far (`rchar` in /proc/self/io), in MB. Counts
/// page-cache hits too, so a full re-scan of the dump shows even when cached.
#[cfg(not(target_family = "wasm"))]
fn read_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/io").ok()?;
        let b: u64 = s
            .lines()
            .find_map(|l| l.strip_prefix("rchar:"))?
            .trim()
            .parse()
            .ok()?;
        Some(b / (1024 * 1024))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Record a timeline point for `--perf-report` (no-op unless enabled).
pub fn mark(label: &str) {
    if !perf_enabled() {
        return;
    }
    #[cfg(target_family = "wasm")]
    let _ = label;
    #[cfg(not(target_family = "wasm"))]
    {
        let t_s = PERF_START.get().map_or(0.0, |s| s.elapsed().as_secs_f64());
        let m = PerfMark {
            label: label.to_string(),
            t_s,
            rss_mb: rss_mb(),
            peak_mb: peak_mb(),
            cpu_s: cpu_s(),
            read_mb: read_mb(),
        };
        if let Ok(mut v) = PERF_MARKS.lock() {
            v.push(m);
        }
    }
}

/// Write the `--perf-report` JSON to `path` and print a summary table to
/// stderr: the slowest steps, the step that set the peak, and per-group totals
/// (group = label prefix before `/`, or the first word).
#[cfg(not(target_family = "wasm"))]
pub fn write_perf_report(path: &std::path::Path) -> std::io::Result<()> {
    mark("end");
    let marks = PERF_MARKS
        .lock()
        .map(|v| {
            v.iter()
                .map(|m| {
                    (
                        m.label.clone(),
                        m.t_s,
                        m.rss_mb,
                        m.peak_mb,
                        m.cpu_s,
                        m.read_mb,
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    #[derive(serde::Serialize)]
    struct Step {
        label: String,
        group: String,
        end_s: f64,
        dur_s: f64,
        cpu_s: f64,
        /// CPU time / wall time of the step: ~1 = CPU-bound (single thread), low = waiting on I/O.
        cpu_share: f64,
        read_mb: Option<u64>,
        rss_mb: u64,
        peak_mb: u64,
        /// How much this step raised the process peak RSS.
        peak_growth_mb: u64,
    }
    // "pass2/2b scan done" (timing marker) and "pass2: after 2a scan" (RSS
    // probe) are the same phase: group on the first `/`- or space-separated
    // token, without a trailing colon.
    let group_of = |l: &str| -> String {
        let head = l.split(['/', ' ']).next().unwrap_or("");
        head.trim_end_matches(':').to_string()
    };
    let mut steps = Vec::with_capacity(marks.len());
    for w in marks.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let dur = (b.1 - a.1).max(0.0);
        let cpu = (b.4 - a.4).max(0.0);
        steps.push(Step {
            label: b.0.clone(),
            group: group_of(&b.0),
            end_s: b.1,
            dur_s: dur,
            cpu_s: cpu,
            cpu_share: if dur > 0.0 { cpu / dur } else { 0.0 },
            read_mb: match (a.5, b.5) {
                (Some(x), Some(y)) => Some(y.saturating_sub(x)),
                _ => None,
            },
            rss_mb: b.2,
            peak_mb: b.3,
            peak_growth_mb: b.3.saturating_sub(a.3),
        });
    }
    let total_s = marks.last().map_or(0.0, |m| m.1);
    let peak_mb = marks.iter().map(|m| m.3).max().unwrap_or(0);
    let peak_step = steps
        .iter()
        .filter(|s| s.peak_growth_mb > 0)
        .max_by_key(|s| s.peak_mb)
        .map(|s| s.label.clone());
    let mut groups: Vec<(String, f64, f64, u64)> = Vec::new();
    for s in &steps {
        match groups.iter_mut().find(|g| g.0 == s.group) {
            Some(g) => {
                g.1 += s.dur_s;
                g.2 += s.cpu_s;
                g.3 += s.read_mb.unwrap_or(0);
            }
            None => groups.push((s.group.clone(), s.dur_s, s.cpu_s, s.read_mb.unwrap_or(0))),
        }
    }
    let report = serde_json::json!({
        "total_s": total_s,
        "peak_rss_mb": peak_mb,
        "peak_set_by": peak_step,
        "groups": groups.iter().map(|g| serde_json::json!({"group": g.0, "dur_s": g.1, "cpu_s": g.2, "read_mb": g.3})).collect::<Vec<_>>(),
        "steps": steps,
    });
    std::fs::write(path, serde_json::to_string_pretty(&report)?)?;

    eprintln!(
        "\n── perf report ({}) ── total {:.1}s, peak RSS {} MB{}",
        path.display(),
        total_s,
        peak_mb,
        peak_step
            .as_deref()
            .map(|l| format!(" (set by \"{l}\")"))
            .unwrap_or_default()
    );
    let mut by_dur: Vec<&Step> = steps.iter().collect();
    by_dur.sort_by(|a, b| b.dur_s.total_cmp(&a.dur_s));
    eprintln!(
        "{:>9} {:>6} {:>5} {:>9} {:>8} {:>8}  step",
        "wall s", "%", "cpu", "read MB", "RSS MB", "+peak"
    );
    for s in by_dur.iter().take(20) {
        eprintln!(
            "{:>9.2} {:>5.1}% {:>5.2} {:>9} {:>8} {:>8}  {}",
            s.dur_s,
            if total_s > 0.0 {
                s.dur_s / total_s * 100.0
            } else {
                0.0
            },
            s.cpu_share,
            s.read_mb.map_or("-".into(), |r| r.to_string()),
            s.rss_mb,
            if s.peak_growth_mb > 0 {
                format!("+{}", s.peak_growth_mb)
            } else {
                String::new()
            },
            s.label
        );
    }
    Ok(())
}
