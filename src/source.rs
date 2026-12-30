use std::io::{self, Cursor, Read};
use std::sync::{Arc, atomic::AtomicBool};

use crate::reader::{HprofReader, LenientGzDecoder};

/// `AsRef<[u8]>` wrapper around `Arc<Vec<u8>>` so `Cursor<ArcBuf>` implements
/// `Read`.  This avoids copying the buffer when opening a new scan.
#[derive(Clone)]
struct ArcBuf(Arc<Vec<u8>>);
impl AsRef<[u8]> for ArcBuf {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// Detects a dump file that changes while it is being analyzed.
///
/// Every pass re-opens and re-reads the file. If the JVM is still writing the
/// dump (a multi-GB dump takes minutes and is written under its final name),
/// later passes see more data than earlier ones: the reference count and the
/// edge fill then disagree, which crashed v0.3.5 (`index out of bounds: the
/// len is N but the index is N`) or hung it in the gzip decoder. The first
/// `open` records (size, mtime); every later `open` and the final
/// [`HprofSource::verify_unchanged`] compare against it. Clones share the
/// record, so all passes of one analysis are checked against the same state.
#[derive(Clone, Default)]
pub struct FileGuard(Arc<std::sync::OnceLock<FileStamp>>);

/// (size, mtime, file identity). The identity is (device, inode) on Unix, so
/// a dump replaced by rename counts as changed even when size and mtime
/// happen to match; `None` elsewhere.
type FileStamp = (u64, Option<std::time::SystemTime>, Option<(u64, u64)>);

fn file_identity(md: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((md.dev(), md.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        None
    }
}

impl FileGuard {
    fn check(&self, path: &str) -> io::Result<()> {
        let md = std::fs::metadata(path)?;
        let now = (md.len(), md.modified().ok(), file_identity(&md));
        let first = *self.0.get_or_init(|| now);
        if first == now {
            return Ok(());
        }
        let size = if first.2 != now.2 {
            "the file was replaced (different inode)".to_string()
        } else if first.0 == now.0 {
            format!(
                "size unchanged at {} bytes, modification time changed",
                now.0
            )
        } else {
            format!("size {} -> {} bytes", first.0, now.0)
        };
        Err(io::Error::other(DumpChanged(format!(
            "heap dump changed while it was being analyzed ({path}: {size}). \
             It is most likely still being written: wait until the JVM has \
             finished (\"Heap dump file created\" in its log, or the dumping \
             process has exited), then run the analysis again. Analyzing a \
             dump that is still being written gives wrong results or crashes."
        ))))
    }
}

/// Error payload for "the dump file changed during analysis" (see
/// [`FileGuard`]); recognised by [`is_dump_changed`] to take the slow path.
#[derive(Debug)]
pub struct DumpChanged(String);

impl std::fmt::Display for DumpChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DumpChanged {}

// Used by the library's analysis entry points; the binary's own module tree
// compiles this file too without calling it.
#[allow(dead_code)]
/// True if `e` reports that the dump changed while it was being analyzed.
pub fn is_dump_changed(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<DumpChanged>())
}

// Used by the library's analysis entry points; the binary's own module tree
// compiles this file too without calling it.
#[allow(dead_code)]
/// Backstop on restarts after a detected change. Recovery is bounded by time
/// (see [`may_restart`]): a JVM that pauses for more than the quiet period
/// while writing a multi-GB dump can cause several restarts, and giving up
/// after a fixed small count failed analyses that a little more waiting would
/// have completed.
const MAX_DUMP_RESTARTS: u32 = 20;

#[allow(dead_code)] // library-only (see with_stable_dump)
/// Whether a changed-dump failure may wait and restart once more: under the
/// restart backstop and within `HPROF_DUMP_STABLE_MAX_MS` (60 min) of the
/// first attempt.
pub fn may_restart(restarts: u32, started: std::time::Instant) -> bool {
    restarts < MAX_DUMP_RESTARTS
        && started.elapsed() < env_ms("HPROF_DUMP_STABLE_MAX_MS", 3_600_000)
}

// Used by the library's analysis entry points; the binary's own module tree
// compiles this file too without calling it.
#[allow(dead_code)]
fn env_ms(name: &str, default_ms: u64) -> std::time::Duration {
    let ms = std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default_ms);
    std::time::Duration::from_millis(ms)
}

// Used by the library's analysis entry points; the binary's own module tree
// compiles this file too without calling it.
#[allow(dead_code)]
/// Block until `path` has not changed (size + mtime) for a quiet period.
///
/// Quiet period: 10 s (`HPROF_DUMP_STABLE_QUIET_MS`); gives up after 60 min
/// (`HPROF_DUMP_STABLE_MAX_MS`) with an error. A multi-GB dump is written in
/// a steady stream, so 10 s without a change means the writer has finished.
pub fn wait_until_stable(path: &str) -> io::Result<()> {
    let quiet = env_ms("HPROF_DUMP_STABLE_QUIET_MS", 10_000);
    let max = env_ms("HPROF_DUMP_STABLE_MAX_MS", 3_600_000);
    let poll = (quiet / 4).clamp(
        std::time::Duration::from_millis(10),
        std::time::Duration::from_secs(1),
    );
    let stat = || -> io::Result<(u64, Option<std::time::SystemTime>)> {
        let md = std::fs::metadata(path)?;
        Ok((md.len(), md.modified().ok()))
    };
    let start = std::time::Instant::now();
    let mut last = stat()?;
    let mut stable_since = std::time::Instant::now();
    loop {
        if stable_since.elapsed() >= quiet {
            return Ok(());
        }
        if start.elapsed() >= max {
            return Err(io::Error::other(DumpChanged(format!(
                "heap dump {path} was still changing after {} s; giving up. \
                 Run the analysis once the JVM has finished writing it.",
                max.as_secs()
            ))));
        }
        std::thread::sleep(poll);
        let now = stat()?;
        if now != last {
            last = now;
            stable_since = std::time::Instant::now();
        }
    }
}

#[allow(dead_code)]
/// True if `path` is empty or was modified within the stability quiet period
/// (`HPROF_DUMP_STABLE_QUIET_MS`, 10 s): a writer may still be producing it.
pub fn recently_modified(path: &str) -> bool {
    let quiet = env_ms("HPROF_DUMP_STABLE_QUIET_MS", 10_000);
    std::fs::metadata(path).is_ok_and(|md| {
        md.len() == 0
            || md
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age < quiet)
    })
}

std::thread_local! {
    /// Set while a retry loop ([`with_stable_dump`], the cached analysis) runs
    /// an attempt: only then may a truncated read of a fresh file be reported
    /// as "still being written". Other readers (query, export) keep reporting
    /// truncation as before.
    static RETRY_TRUNCATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[allow(dead_code)] // library-only (see with_stable_dump)
/// Run `f` as one attempt of a retry loop (see [`check_truncated`]).
pub fn retrying_truncated<T>(f: impl FnOnce() -> T) -> T {
    let prev = RETRY_TRUNCATED.with(|c| c.replace(true));
    let out = f();
    RETRY_TRUNCATED.with(|c| c.set(prev));
    out
}

#[allow(dead_code)] // not called by every crate that compiles this file
/// Called when a dump reads as truncated (no HEAP_DUMP_END, cut gzip). Inside
/// a retry loop, a file modified within the quiet period is most likely still
/// being written: a gzip dump cut at a member boundary (as the JDK writes
/// them) even reads as a valid, shorter stream. Report that as a change so
/// the loop waits until the file is stable and restarts; a file that stays
/// truncated after settling is then reported as truncated as before.
pub fn check_truncated(source: &HprofSource) -> io::Result<()> {
    if !RETRY_TRUNCATED.with(|c| c.get()) || !matches!(source, HprofSource::Path(..)) {
        return Ok(());
    }
    let path = source.file_path();
    if recently_modified(path) {
        return Err(io::Error::other(DumpChanged(format!(
            "heap dump {path} ends early and was modified moments ago; \
             it is probably still being written"
        ))));
    }
    Ok(())
}

// Used by the library's analysis entry points; the binary's own module tree
// compiles this file too without calling it.
#[allow(dead_code)]
/// Run `analyze` on `source`; if the dump changes underneath it (still being
/// written), wait until the file is stable and restart with a fresh guard.
/// Healthy dumps run exactly once (no waiting, no extra cost).
pub fn with_stable_dump<T>(
    source: &HprofSource,
    mut analyze: impl FnMut(&HprofSource) -> io::Result<T>,
) -> io::Result<T> {
    // In-memory input cannot change while it is analysed, so there is nothing
    // to wait for — and the browser (wasm32) build has no clock: `Instant`
    // panics with "time not implemented on this platform".
    if !matches!(source, HprofSource::Path(..)) {
        return analyze(source);
    }
    let mut restarts = 0;
    let started = std::time::Instant::now();
    loop {
        let attempt = source.fresh();
        match retrying_truncated(|| analyze(&attempt)) {
            // Any failure on a file that changed during the attempt (e.g. "no
            // heap objects" on a dump whose heap section was not written yet)
            // is a symptom of reading it too early, so it counts as a change.
            Err(e) if may_restart(restarts, started) => {
                let path = source.file_path();
                let changed = is_dump_changed(&e) || attempt.verify_unchanged().is_err();
                if !changed {
                    // A failure on a file written moments ago (the JVM creates
                    // the dump, then reaches the safepoint and flushes its
                    // first gzip block seconds later) is a too-early read too.
                    // Wait once; keep the original error if it never changed.
                    if !matches!(source, HprofSource::Path(..)) || !recently_modified(path) {
                        return Err(e);
                    }
                    eprintln!(
                        "[warn] {e}\n[warn] {path} was modified moments ago; waiting \
                         briefly in case it is still being written"
                    );
                    wait_until_stable(path)?;
                    if attempt.verify_unchanged().is_ok() {
                        return Err(e);
                    }
                }
                restarts += 1;
                eprintln!(
                    "[warn] {e}\n[warn] waiting until the dump stops changing, then \
                     restarting the analysis (attempt {})",
                    restarts + 1
                );
                wait_until_stable(source.file_path())?;
            }
            other => return other,
        }
    }
}

/// Origin of an HPROF byte stream — either a filesystem path or an in-memory
/// buffer. All parse passes take `&HprofSource` instead of `path: &str` and
/// call `source.open()` to start a new sequential scan.
///
/// Inner helper functions never see `HprofSource` — they take either a
/// pre-opened `&mut HprofReader` (single-scan) or an
/// `impl Fn() -> io::Result<HprofReader>` opener closure (multi-scan).
#[derive(Clone)]
pub enum HprofSource {
    /// A filesystem path (CLI / native use), plus a guard that detects the
    /// file changing between the passes of one analysis (see [`FileGuard`]).
    Path(String, FileGuard),
    /// An in-memory buffer (WASM / test use).
    ///
    /// `Arc<Vec<u8>>` is used instead of `Arc<[u8]>` so that WASM can call
    /// `Arc::try_unwrap` after parsing to reclaim the buffer without copying.
    #[allow(dead_code)]
    Bytes { data: Arc<Vec<u8>>, name: String },
}

impl HprofSource {
    /// Filesystem source with a fresh change guard.
    pub fn path(p: impl Into<String>) -> Self {
        HprofSource::Path(p.into(), FileGuard::default())
    }

    #[allow(dead_code)] // library-only (see with_stable_dump)
    /// Same source with a fresh change guard (a new analysis attempt).
    pub fn fresh(&self) -> Self {
        match self {
            HprofSource::Path(p, _) => HprofSource::path(p.clone()),
            other => other.clone(),
        }
    }

    #[allow(dead_code)] // library-only (see with_stable_dump)
    /// Fail if the dump file changed since this source first opened it.
    /// Called once more after an analysis, so a change during the LAST pass
    /// (which no later `open` would see) is caught too. No-op for `Bytes`.
    pub fn verify_unchanged(&self) -> io::Result<()> {
        match self {
            HprofSource::Path(p, guard) => guard.check(p),
            HprofSource::Bytes { .. } => Ok(()),
        }
    }

    /// Construct an in-memory source from raw bytes and a display name.
    #[allow(dead_code)]
    pub fn from_bytes(data: Vec<u8>, name: impl Into<String>) -> Self {
        HprofSource::Bytes {
            data: Arc::new(data),
            name: name.into(),
        }
    }

    /// Open a new sequential reader positioned at the start of the stream.
    /// Gzip, ZIP, and tar (plain and gzip-wrapped) are auto-detected for both variants.
    pub fn open(&self) -> io::Result<HprofReader> {
        match self {
            HprofSource::Path(p, guard) => {
                guard.check(p)?;
                #[cfg(not(target_family = "wasm"))]
                if std::env::var_os("HPROF_TIMING").is_some() {
                    use std::sync::atomic::{AtomicUsize, Ordering};
                    static OPENS: AtomicUsize = AtomicUsize::new(0);
                    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                    let t0 = *T0.get_or_init(std::time::Instant::now);
                    eprintln!(
                        "[timing] dump open #{} at +{:.1}s",
                        OPENS.fetch_add(1, Ordering::Relaxed) + 1,
                        t0.elapsed().as_secs_f64()
                    );
                }
                HprofReader::open(p)
            }
            HprofSource::Bytes { data, .. } => {
                let buf = ArcBuf(Arc::clone(data));
                // ZIP magic: PK\x03\x04
                #[cfg(any(feature = "native", feature = "redact-bin"))]
                if buf.0.len() >= 4 && buf.0[0] == 0x50 && buf.0[1] == 0x4b {
                    return open_zip_bytes(buf);
                }
                // Gzip: may wrap a raw HPROF or a tar archive.
                if buf.0.len() >= 2 && buf.0[0] == 0x1f && buf.0[1] == 0x8b {
                    #[cfg(any(feature = "native", feature = "redact-bin"))]
                    if gz_bytes_wrap_tar(&buf.0) {
                        return open_tar_gz_bytes(buf);
                    }
                    let truncated = Arc::new(AtomicBool::new(false));
                    return HprofReader::from_reader_with_flag(
                        LenientGzDecoder::new(Cursor::new(buf), Arc::clone(&truncated)),
                        truncated,
                    );
                }
                // Plain tar: ustar magic at offset 257.
                #[cfg(any(feature = "native", feature = "redact-bin"))]
                if buf.0.len() >= 262 && &buf.0[257..262] == b"ustar" {
                    return open_tar_bytes(buf);
                }
                HprofReader::from_reader(Cursor::new(buf))
            }
        }
    }

    /// True when the input is a bare (uncompressed, unarchived) HPROF stream,
    /// so stream offsets are byte offsets and [`Self::open_raw_range`] works.
    pub fn is_plain(&self) -> io::Result<bool> {
        let mut head = [0u8; 262];
        let filled = match self {
            HprofSource::Path(p, guard) => {
                guard.check(p)?;
                let mut f = std::fs::File::open(p)?;
                let mut filled = 0;
                while filled < head.len() {
                    match f.read(&mut head[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                filled
            }
            HprofSource::Bytes { data, .. } => {
                let n = data.len().min(head.len());
                head[..n].copy_from_slice(&data[..n]);
                n
            }
        };
        let gz_or_zip = filled >= 2 && (head[..2] == [0x1f, 0x8b] || head[..2] == [0x50, 0x4b]);
        let tar = filled >= 262 && &head[257..262] == b"ustar";
        Ok(filled >= 2 && !gz_or_zip && !tar)
    }

    /// Reader over the raw record bytes `offset..offset + len` of a plain dump
    /// (see [`Self::is_plain`]); `offset` must be a record boundary.
    pub fn open_raw_range(&self, offset: u64, len: u64, id_size: u8) -> io::Result<HprofReader> {
        match self {
            HprofSource::Path(p, guard) => {
                guard.check(p)?;
                let mut f = std::fs::File::open(p)?;
                std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(offset))?;
                Ok(HprofReader::raw_records(f.take(len), offset, id_size))
            }
            HprofSource::Bytes { data, .. } => {
                let mut c = Cursor::new(ArcBuf(Arc::clone(data)));
                c.set_position(offset);
                Ok(HprofReader::raw_records(c.take(len), offset, id_size))
            }
        }
    }

    /// Total byte length — exact for `Bytes`, from `fs::metadata` for `Path`.
    pub fn len(&self) -> io::Result<u64> {
        match self {
            HprofSource::Path(p, _) => Ok(std::fs::metadata(p)?.len()),
            HprofSource::Bytes { data, .. } => Ok(data.len() as u64),
        }
    }

    /// Whether the source is empty (zero bytes). Returns `true` on metadata errors.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len().map_or(true, |n| n == 0)
    }

    /// Human-readable name: basename for `Path`, `name` field for `Bytes`.
    pub fn display_name(&self) -> &str {
        match self {
            HprofSource::Path(p, _) => std::path::Path::new(p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(p),
            HprofSource::Bytes { name, .. } => name,
        }
    }

    /// Full path string for `Path`; same as `display_name` for `Bytes`.
    pub fn file_path(&self) -> &str {
        match self {
            HprofSource::Path(p, _) => p,
            HprofSource::Bytes { name, .. } => name,
        }
    }
}

impl From<&str> for HprofSource {
    fn from(p: &str) -> Self {
        HprofSource::path(p)
    }
}

/// True when the gzip-compressed bytes decompress to a tar archive
/// (ustar magic at decompressed offset 257). Cheap: decodes only the first 512 bytes.
#[cfg(any(feature = "native", feature = "redact-bin"))]
fn gz_bytes_wrap_tar(data: &[u8]) -> bool {
    use std::io::Read;
    let mut head = [0u8; 512];
    let mut dec = flate2::read::GzDecoder::new(Cursor::new(data));
    let filled = dec.read(&mut head).unwrap_or(0);
    filled >= 262 && &head[257..262] == b"ustar"
}

/// Open a tar.gz in-memory buffer and find the first `.hprof` entry.
#[cfg(any(feature = "native", feature = "redact-bin"))]
fn open_tar_gz_bytes(buf: ArcBuf) -> io::Result<HprofReader> {
    let truncated = Arc::new(AtomicBool::new(false));
    let gz = LenientGzDecoder::new(Cursor::new(buf), Arc::clone(&truncated));
    let archive: &'static mut tar::Archive<_> = Box::leak(Box::new(tar::Archive::new(gz)));
    open_tar_archive(archive, truncated)
}

/// Open a plain (uncompressed) tar in-memory buffer and find the first `.hprof` entry.
#[cfg(any(feature = "native", feature = "redact-bin"))]
fn open_tar_bytes(buf: ArcBuf) -> io::Result<HprofReader> {
    let truncated = Arc::new(AtomicBool::new(false));
    let archive: &'static mut tar::Archive<_> =
        Box::leak(Box::new(tar::Archive::new(Cursor::new(buf))));
    open_tar_archive(archive, truncated)
}

/// Walk a leaked `tar::Archive`, find the first `.hprof` entry, and return an `HprofReader`.
#[cfg(any(feature = "native", feature = "redact-bin"))]
fn open_tar_archive<R: std::io::Read + 'static>(
    archive: &'static mut tar::Archive<R>,
    truncated: Arc<AtomicBool>,
) -> io::Result<HprofReader> {
    let entries = archive
        .entries()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if entry.path_bytes().to_ascii_lowercase().ends_with(b".hprof") {
            let inner: Box<dyn std::io::Read> = Box::new(entry);
            return HprofReader::from_reader_with_flag(inner, truncated);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "no .hprof entry found in tar archive",
    ))
}

/// Decompress the first `.hprof` entry from an in-memory ZIP archive.
///
/// `ZipFile` borrows `ZipArchive`; we use `Box::leak` (same pattern as the
/// tar/zip path in `reader.rs`) to give the archive `'static` lifetime so the
/// entry reader can be passed into `HprofReader` without buffering the full
/// decompressed content.  The only memory leaked is the `ZipArchive` wrapper
/// (central directory + `Cursor<ArcBuf>` — a few KB at most).  The HPROF
/// bytes themselves are decompressed on-the-fly.
#[cfg(any(feature = "native", feature = "redact-bin"))]
fn open_zip_bytes(buf: ArcBuf) -> io::Result<HprofReader> {
    let mut archive = zip::ZipArchive::new(Cursor::new(buf)).map_err(io::Error::other)?;
    let idx = (0..archive.len())
        .find(|&i| {
            archive
                .by_index(i)
                .map(|f| f.name().to_ascii_lowercase().ends_with(".hprof"))
                .unwrap_or(false)
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no .hprof entry in zip"))?;
    let archive: &'static mut zip::ZipArchive<Cursor<ArcBuf>> = Box::leak(Box::new(archive));
    let entry = archive.by_index(idx).map_err(io::Error::other)?;
    // SAFETY: same as reader.rs open_zip — `archive` is leaked so `'static` is valid.
    let entry: zip::read::ZipFile<'static, Cursor<ArcBuf>> = unsafe { std::mem::transmute(entry) };
    HprofReader::from_reader(entry)
}

impl From<String> for HprofSource {
    fn from(p: String) -> Self {
        HprofSource::path(p)
    }
}

#[cfg(test)]
mod tests {

    /// In-memory input cannot change, so with_stable_dump runs the analysis
    /// exactly once — even if it reports a change — and never waits (the
    /// browser build has no clock: Instant::now() panics there).
    #[test]
    fn bytes_source_is_analyzed_once_without_the_retry_loop() {
        let src = HprofSource::Bytes {
            data: Arc::new(vec![1u8, 2, 3]),
            name: "x.hprof".to_string(),
        };
        let mut calls = 0;
        let r: io::Result<()> = with_stable_dump(&src, |_| {
            calls += 1;
            Err(io::Error::other(DumpChanged("changed".to_string())))
        });
        assert_eq!(calls, 1);
        assert!(r.is_err_and(|e| is_dump_changed(&e)));
    }

    use super::*;

    /// Minimal valid HPROF header (8-byte IDs), no records.
    fn tiny_hprof() -> Vec<u8> {
        let mut b = b"JAVA PROFILE 1.0.2\0".to_vec();
        b.extend_from_slice(&8u32.to_be_bytes());
        b.extend_from_slice(&0u64.to_be_bytes());
        b
    }

    // Slow path: a change mid-analysis waits for the file to settle and
    // restarts once; the restarted attempt sees a stable file and succeeds.
    #[test]
    fn with_stable_dump_waits_and_restarts_after_a_change() {
        use std::io::Write;
        // SAFETY: test-only; no other test reads these variables.
        unsafe {
            std::env::set_var("HPROF_DUMP_STABLE_QUIET_MS", "100");
            std::env::set_var("HPROF_DUMP_STABLE_MAX_MS", "10000");
        }
        let mut f = tempfile::Builder::new()
            .suffix(".hprof")
            .tempfile()
            .unwrap();
        f.write_all(&tiny_hprof()).unwrap();
        f.flush().unwrap();
        let src = HprofSource::path(f.path().to_string_lossy().into_owned());
        let mut attempts = 0;
        let t0 = std::time::Instant::now();
        let r = with_stable_dump(&src, |s| {
            attempts += 1;
            s.open()?; // pass 1
            if attempts == 1 {
                f.write_all(&[0u8; 9]).unwrap(); // still being written
                f.flush().unwrap();
            }
            s.open()?; // pass 2 sees the change on attempt 1
            s.verify_unchanged()
        });
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(attempts, 2, "exactly one restart");
        assert!(
            t0.elapsed() >= std::time::Duration::from_millis(100),
            "waited for quiet"
        );
        assert!(is_dump_changed(&io::Error::other(DumpChanged("x".into()))));
        assert!(!is_dump_changed(&io::Error::other("unrelated")));
    }

    // Root-cause candidate for the v0.3.5 field crash: a dump still being
    // written grows between passes. The second open must refuse it.
    #[test]
    fn file_guard_rejects_dump_that_grows_between_opens() {
        use std::io::Write;
        let mut f = tempfile::Builder::new()
            .suffix(".hprof")
            .tempfile()
            .unwrap();
        f.write_all(&tiny_hprof()).unwrap();
        f.flush().unwrap();
        let src = HprofSource::path(f.path().to_string_lossy().into_owned());
        assert!(src.open().is_ok(), "first open records the fingerprint");
        assert!(src.open().is_ok(), "unchanged file reopens fine");
        assert!(src.verify_unchanged().is_ok());

        f.write_all(&[0x2C, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap(); // the JVM keeps writing
        f.flush().unwrap();
        let err = src.open().err().expect("grown file must be refused");
        let msg = err.to_string();
        assert!(msg.contains("changed while it was being analyzed"), "{msg}");
        assert!(msg.contains("still being written"), "{msg}");
        assert!(src.verify_unchanged().is_err());

        // A clone shares the guard; a fresh source starts over.
        assert!(src.clone().open().is_err());
        let fresh = HprofSource::path(f.path().to_string_lossy().into_owned());
        assert!(fresh.open().is_ok());
    }

    // A dump replaced by rename (same size, same mtime) is still a change.
    #[cfg(unix)]
    #[test]
    fn file_guard_detects_replacement_with_same_size_and_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.hprof");
        std::fs::write(&path, tiny_hprof()).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let src = HprofSource::path(path.to_string_lossy().into_owned());
        assert!(src.open().is_ok());

        let other = dir.path().join("d2.hprof");
        std::fs::write(&other, tiny_hprof()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        std::fs::rename(&other, &path).unwrap();

        let msg = src
            .open()
            .err()
            .expect("replaced file must be refused")
            .to_string();
        assert!(msg.contains("replaced"), "{msg}");
    }

    #[test]
    fn path_display_name_is_basename() {
        let s = HprofSource::from("/tmp/some/heap.hprof");
        assert_eq!(s.display_name(), "heap.hprof");
        assert_eq!(s.file_path(), "/tmp/some/heap.hprof");
    }

    #[test]
    fn bytes_display_name_is_name_field() {
        let s = HprofSource::Bytes {
            data: Arc::new(b"dummy".to_vec()),
            name: "my.hprof".to_string(),
        };
        assert_eq!(s.display_name(), "my.hprof");
        assert_eq!(s.file_path(), "my.hprof");
    }

    #[test]
    fn path_len_returns_file_size() {
        // Self-contained: this module is also compiled into hprof-redact,
        // whose tests run from crates/hprof-redact (no tests/fixtures there).
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&[0u8; 1234]).unwrap();
        f.flush().unwrap();
        let s = HprofSource::from(f.path().to_str().unwrap());
        assert_eq!(s.len().unwrap(), 1234);
    }

    #[test]
    fn bytes_len_returns_data_len() {
        let data: Arc<Vec<u8>> = Arc::new(vec![1u8, 2, 3, 4, 5]);
        let s = HprofSource::Bytes {
            data,
            name: "x.hprof".to_string(),
        };
        assert_eq!(s.len().unwrap(), 5);
    }
    // ── check_truncated / retrying_truncated ────────────────────────────────

    fn path_source_with_age(age: Option<std::time::Duration>) -> (tempfile::TempDir, HprofSource) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.hprof");
        std::fs::write(&path, tiny_hprof()).unwrap();
        if let Some(age) = age {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - age)
                .unwrap();
        }
        let src = HprofSource::path(path.to_string_lossy().into_owned());
        (dir, src)
    }

    #[test]
    fn check_truncated_is_ok_outside_a_retry_loop() {
        let (_d, src) = path_source_with_age(None);
        assert!(check_truncated(&src).is_ok());
    }

    #[test]
    fn check_truncated_is_ok_for_bytes_sources_inside_a_retry_loop() {
        let src = HprofSource::from_bytes(tiny_hprof(), "b.hprof");
        assert!(retrying_truncated(|| check_truncated(&src)).is_ok());
    }

    #[test]
    fn check_truncated_reports_fresh_file_as_changed_inside_a_retry_loop() {
        let (_d, src) = path_source_with_age(None);
        let r = retrying_truncated(|| check_truncated(&src));
        let e = r.expect_err("a just-written file may still be growing");
        assert!(is_dump_changed(&e), "{e}");
        assert!(e.to_string().contains("still being written"), "{e}");
    }

    #[test]
    fn check_truncated_reports_empty_old_file_as_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.hprof");
        std::fs::write(&path, b"").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(86_400))
            .unwrap();
        let src = HprofSource::path(path.to_string_lossy().into_owned());
        let e = retrying_truncated(|| check_truncated(&src)).expect_err("empty file");
        assert!(is_dump_changed(&e));
    }

    #[test]
    fn check_truncated_accepts_old_file_inside_a_retry_loop() {
        let (_d, src) = path_source_with_age(Some(std::time::Duration::from_secs(86_400)));
        assert!(retrying_truncated(|| check_truncated(&src)).is_ok());
    }

    #[test]
    fn retrying_truncated_restores_the_flag_and_nests() {
        let (_d, src) = path_source_with_age(None);
        retrying_truncated(|| {
            retrying_truncated(|| ());
            // Still inside the outer loop after the inner one returned.
            assert!(check_truncated(&src).is_err());
        });
        // Flag cleared again once the outermost closure returned.
        assert!(check_truncated(&src).is_ok());
    }
}
