//! Streaming byte reader that fronts the HPROF dump file. Transparently
//! decompresses gzip'd dumps (magic sniff) and serves the big-endian
//! `u1`/`u2`/`u4`/`u8`/`id` primitives the parser consumes, buffering in large
//! chunks so a multi-gigabyte scan stays sequential and allocation-light.

use flate2::read::MultiGzDecoder;
use std::{
    fs::File,
    io::{self, BufReader, Cursor, Read},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// A sentinel `io::Error` kind used to signal `HEAP_DUMP_END` through the
/// record-body closure in the pass1/pass2 scan loops without breaking the
/// outer loop via a `break` that cannot cross a closure boundary.
///
/// Callers match on `e.kind() == HEAP_DUMP_END_KIND` and `break` the outer loop.
pub const HEAP_DUMP_END_KIND: io::ErrorKind = io::ErrorKind::ConnectionAborted;

const BUF_CAP: usize = 8 << 20; // 8 MiB refill chunk

/// Streaming HPROF reader with a large internal buffer.
///
/// All primitive reads (`u1`/`u2`/`u4`/`u8`/`id`) and `skip`/`read_bytes_reuse`
/// pull from an in-memory buffer, refilling in 1 MiB chunks. This avoids the
/// per-primitive virtual-dispatch + bounds-checked `read_exact` overhead that
/// dominates multi-gigabyte scans.
pub struct HprofReader {
    pub format: String,
    pub id_size: u8,
    pub timestamp_ms: u64,
    inner: Box<dyn Read>,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    /// Total bytes delivered to callers since `open()`. Used to record the
    /// HPROF file offset of each object record for the MAT `o2hprof` index.
    bytes_consumed: u64,
    /// Set to `true` if the underlying gzip stream was truncated/corrupt.
    /// Callers can check this after a scan to include a "partial data" notice.
    truncated_input: Arc<AtomicBool>,
}

/// A reader whose end-of-file is permanent: once the inner reader returns
/// `Ok(0)`, every later read returns `Ok(0)` too.
///
/// Needed for dumps that are still being written. flate2 hands the
/// decompressor `Flush::Finish` when its input hits EOF; if the file then
/// grows, the SAME handle has more bytes, the finished decompressor consumes
/// none of them, and flate2's read loop retries forever (observed: 100% CPU,
/// file offset parked at EOF, in v0.3.5 and later). With a permanent EOF each
/// pass reads one consistent prefix and ends; `source::FileGuard` then sees
/// the file changed and the analysis restarts on the finished dump.
pub(crate) struct StickyEof<R> {
    inner: R,
    eof: bool,
}

impl<R> StickyEof<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self { inner, eof: false }
    }
}

impl<R: Read> Read for StickyEof<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            self.eof = true;
        }
        Ok(n)
    }
}

/// Wraps `GzDecoder` and converts gzip checksum / trailer errors into clean
/// EOF. This lets truncated gzip streams be read up to the point of truncation
/// rather than failing with an error when the gzip footer is missing or corrupt.
/// A warning is printed to stderr on the first such error so the user knows the
/// report may be partial.
pub struct LenientGzDecoder<R: Read> {
    inner: MultiGzDecoder<R>,
    warned: bool,
    truncated: Arc<AtomicBool>,
}

impl<R: Read> LenientGzDecoder<R> {
    pub fn new(r: R, truncated: Arc<AtomicBool>) -> Self {
        Self {
            inner: MultiGzDecoder::new(r),
            warned: false,
            truncated,
        }
    }
}

impl<R: Read> Read for LenientGzDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(e)
                if e.kind() == io::ErrorKind::UnexpectedEof
                    || e.kind() == io::ErrorKind::InvalidData =>
            {
                self.truncated.store(true, Ordering::Relaxed);
                if !self.warned {
                    self.warned = true;
                    eprintln!(
                        "warning: gzip stream ended prematurely ({}); \
                         the dump appears truncated — report will cover \
                         whatever data was successfully decompressed",
                        e
                    );
                }
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

impl HprofReader {
    /// Open a dump (gzip/zip/tar auto-detected by content magic) and consume
    /// its HPROF header.
    pub fn open(path: &str) -> io::Result<Self> {
        // StickyEof: a growing file must not feed bytes past an EOF the gzip
        // decoder has already seen (infinite loop); see its docs.
        let file = StickyEof::new(File::open(path)?);
        let mut peek = BufReader::new(file);

        // Sniff by CONTENT, not extension: gzip/zip magic (2 bytes) and the tar
        // "ustar" field (offset 257). Bare `.tar` / `.tgz` / `.zip` / `.gz`
        // names are still accepted this way, but only the `.hprof*` spellings
        // are advertised.
        let mut magic = [0u8; 262];
        let mut filled = 0;
        while filled < magic.len() {
            match peek.read(&mut magic[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        // ZIP archive (PK\x03\x04): re-open with Seek and extract the .hprof entry.
        #[cfg(any(feature = "native", feature = "redact-bin"))]
        if filled >= 4 && magic[..2] == [0x50, 0x4b] {
            return Self::open_zip(path);
        }

        // Gzip: a gz stream may wrap either a raw HPROF dump or a tar archive
        // containing one. Peek the decompressed head to route tar-wrapped
        // dumps (`.gz`/`.tgz`/`.tar.gz`) correctly.
        // Extension-first: if the filename says .tar.gz/.tgz, always use the
        // tar-aware reader — a truncated archive may not decompress enough bytes
        // for gz_wraps_tar to detect the ustar magic, and routing it to the plain
        // gz path would produce a misleading "not HPROF magic" error.
        #[cfg(any(feature = "native", feature = "redact-bin"))]
        if filled >= 2 && magic[..2] == [0x1f, 0x8b] {
            let lower = path.to_ascii_lowercase();
            if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || Self::gz_wraps_tar(path) {
                return Self::open_tar_gz(path);
            }
        }

        // Plain (uncompressed) tar: ustar magic at offset 257.
        #[cfg(any(feature = "native", feature = "redact-bin"))]
        if filled >= 262 && &magic[257..262] == b"ustar" {
            return Self::open_tar(path);
        }

        let truncated = Arc::new(AtomicBool::new(false));
        let stream = Cursor::new(magic[..filled].to_vec()).chain(peek);
        let inner: Box<dyn Read> = if filled >= 2 && magic[..2] == [0x1f, 0x8b] {
            Box::new(LenientGzDecoder::new(stream, Arc::clone(&truncated)))
        } else {
            Box::new(stream)
        };
        let mut r = HprofReader {
            format: String::new(),
            id_size: 4,
            timestamp_ms: 0,
            inner,
            buf: vec![0u8; BUF_CAP],
            pos: 0,
            end: 0,
            bytes_consumed: 0,
            truncated_input: truncated,
        };
        r.read_header()?;
        Ok(r)
    }

    /// True when the gzip stream at `path` decompresses to a tar archive
    /// (ustar magic at offset 257 of the decompressed head). Cheap: decodes
    /// at most a few hundred bytes. Used to route `.gz` inputs that are
    /// really tarballs to the tar-aware reader.
    #[cfg(any(feature = "native", feature = "redact-bin"))]
    fn gz_wraps_tar(path: &str) -> bool {
        let Ok(file) = File::open(path) else {
            return false;
        };
        // Use LenientGzDecoder so a truncated gzip still exposes whatever bytes
        // were decompressed — a truncated .hprof.tar.gz must route to open_tar_gz,
        // not fall through to the plain-gz path which would fail the HPROF magic check.
        let truncated = Arc::new(AtomicBool::new(false));
        let mut gz = LenientGzDecoder::new(BufReader::new(file), truncated);
        let mut head = vec![0u8; 262];
        let mut filled = 0;
        while filled < head.len() {
            match gz.read(&mut head[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return false,
            }
        }
        filled >= 262 && &head[257..262] == b"ustar"
    }

    /// Open a `.hprof.tar.gz` (or `.tgz`), find the first `.hprof` entry, and
    /// stream it through the parser. The tar archive is read sequentially — no
    /// Seek required — so multi-gigabyte archives decompress on-the-fly.
    ///
    /// Truncated archives are handled leniently: gzip checksum/trailer errors
    /// are treated as EOF so the HPROF record loop can process whatever data
    /// was successfully decompressed.
    #[cfg(any(feature = "native", feature = "redact-bin"))]
    fn open_tar_gz(path: &str) -> io::Result<Self> {
        let file = StickyEof::new(File::open(path)?);
        let truncated = Arc::new(AtomicBool::new(false));
        let gz = LenientGzDecoder::new(BufReader::new(file), Arc::clone(&truncated));
        // Leak the archive to give it `'static` lifetime so `tar::Entry` (which
        // borrows it) can be boxed as `Box<dyn Read + 'static>`. The archive's
        // only resource is the file handle, which is consumed by reading the
        // entry stream; the small archive wrapper struct (<1 KB) is the only
        // memory that is permanently leaked per call.
        let archive: &'static mut tar::Archive<_> = Box::leak(Box::new(tar::Archive::new(gz)));
        let entries = match archive.entries() {
            Ok(e) => e,
            Err(_) if truncated.load(std::sync::atomic::Ordering::Relaxed) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tar archive truncated before any entries",
                ));
            }
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) if truncated.load(std::sync::atomic::Ordering::Relaxed) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "tar archive truncated mid-entry",
                    ));
                }
                Err(e) => return Err(e),
            };
            let ends_with_hprof = entry.path_bytes().to_ascii_lowercase().ends_with(b".hprof");
            if ends_with_hprof {
                let inner: Box<dyn Read> = Box::new(entry);
                let mut r = HprofReader {
                    format: String::new(),
                    id_size: 4,
                    timestamp_ms: 0,
                    inner,
                    buf: vec![0u8; BUF_CAP],
                    pos: 0,
                    end: 0,
                    bytes_consumed: 0,
                    truncated_input: truncated,
                };
                r.read_header()?;
                return Ok(r);
            }
        }
        if truncated.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "tar archive truncated before .hprof entry",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no .hprof entry found in tar archive",
        ))
    }

    /// Open a plain (uncompressed) `.tar`, find the first `.hprof` entry, and
    /// stream it through the parser. Mirrors [`Self::open_tar_gz`] without the
    /// gzip layer.
    #[cfg(any(feature = "native", feature = "redact-bin"))]
    fn open_tar(path: &str) -> io::Result<Self> {
        let file = File::open(path)?;
        let truncated = Arc::new(AtomicBool::new(false));
        let archive: &'static mut tar::Archive<BufReader<File>> =
            Box::leak(Box::new(tar::Archive::new(BufReader::new(file))));
        let entries = archive
            .entries()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if entry.path_bytes().to_ascii_lowercase().ends_with(b".hprof") {
                let inner: Box<dyn Read> = Box::new(entry);
                let mut r = HprofReader {
                    format: String::new(),
                    id_size: 4,
                    timestamp_ms: 0,
                    inner,
                    buf: vec![0u8; BUF_CAP],
                    pos: 0,
                    end: 0,
                    bytes_consumed: 0,
                    truncated_input: truncated,
                };
                r.read_header()?;
                return Ok(r);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no .hprof entry found in tar archive",
        ))
    }

    /// Open a `.hprof.zip`, find the first `.hprof` entry, and stream it through
    /// the parser. The entry is decompressed on-the-fly with no full-file buffering.
    ///
    /// If no entry ends with `.hprof` but the archive holds exactly one file,
    /// that entry is used (accepts archives from tools that use other names).
    ///
    /// `ZipFile` borrows `ZipArchive`, so we use the same `Box::leak` pattern as
    /// the tar path: leak the archive (just a File handle + central directory) and
    /// extend the `ZipFile`'s lifetime to `'static`. This is safe because the leak
    /// outlives the `HprofReader` and `ZipFile` never moves after creation.
    #[cfg(any(feature = "native", feature = "redact-bin"))]
    fn open_zip(path: &str) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let idx = (0..archive.len())
            .find(|&i| {
                archive
                    .by_index(i)
                    .map(|f| f.name().to_ascii_lowercase().ends_with(".hprof"))
                    .unwrap_or(false)
            })
            .or_else(|| if archive.len() == 1 { Some(0) } else { None })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "no .hprof entry found in zip")
            })?;
        // Leak the archive so the `ZipFile` borrow can be extended to `'static`.
        // The only thing leaked is the archive wrapper + File handle (~few hundred bytes);
        // the HPROF content itself streams through without buffering.
        let archive: &'static mut zip::ZipArchive<File> = Box::leak(Box::new(archive));
        let entry = archive
            .by_index(idx)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // SAFETY: `entry` borrows `archive` which has been given `'static` lifetime
        // via `Box::leak`. The archive lives for the duration of the program, and
        // `entry` is wrapped inside an `HprofReader` that cannot outlive this scope
        // (the reader is returned to the caller). No mutation of `archive` happens
        // after this point.
        let entry: zip::read::ZipFile<'static, File> = unsafe { std::mem::transmute(entry) };
        Self::from_reader(entry)
    }

    /// Construct a reader from any `Read` implementation.
    /// Used by `HprofSource::open` for the `Bytes` variant (including WASM).
    /// The caller may pass a pre-wired `truncated` flag; pass `None` to get a
    /// fresh one (always false for non-gzip inputs).
    pub(crate) fn from_reader_with_flag(
        r: impl Read + 'static,
        truncated: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let mut reader = HprofReader {
            format: String::new(),
            id_size: 4,
            timestamp_ms: 0,
            inner: Box::new(r),
            buf: vec![0u8; BUF_CAP],
            pos: 0,
            end: 0,
            bytes_consumed: 0,
            truncated_input: truncated,
        };
        reader.read_header()?;
        Ok(reader)
    }

    /// Reader over raw heap records with no HPROF header: `inner` must be
    /// positioned at stream offset `offset` (a record boundary) and yield only
    /// the bytes to scan. `bytes_consumed` starts at `offset`, so positions
    /// stay absolute. Used for indexed random access to uncompressed dumps.
    pub(crate) fn raw_records(inner: impl Read + 'static, offset: u64, id_size: u8) -> Self {
        HprofReader {
            format: String::new(),
            id_size,
            timestamp_ms: 0,
            inner: Box::new(inner),
            buf: vec![0u8; BUF_CAP],
            pos: 0,
            end: 0,
            bytes_consumed: offset,
            truncated_input: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Construct a reader from any `Read` implementation with a fresh (always-false)
    /// truncation flag. Used by `open_zip` and tests.
    pub(crate) fn from_reader(r: impl Read + 'static) -> io::Result<Self> {
        Self::from_reader_with_flag(r, Arc::new(AtomicBool::new(false)))
    }

    /// Returns `true` if the underlying gzip stream was truncated or corrupt.
    /// When true, the report covers only the records that were decompressed before
    /// the stream ended prematurely.
    pub fn is_truncated(&self) -> bool {
        self.truncated_input.load(Ordering::Relaxed)
    }

    fn read_header(&mut self) -> io::Result<()> {
        let mut s = Vec::new();
        loop {
            let b = self.u1()?;
            if b == 0 {
                break;
            }
            s.push(b);
            if s.len() >= 256 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HPROF format string exceeds 256 bytes — not a valid HPROF file",
                ));
            }
        }
        self.format = String::from_utf8_lossy(&s).into_owned();
        let id_size = self.u4()?;
        if id_size != 4 && id_size != 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported id_size in HPROF header: {id_size} (expected 4 or 8)"),
            ));
        }
        self.id_size = id_size as u8;
        self.timestamp_ms = self.u8()?;
        Ok(())
    }

    /// Refill the buffer, preserving any unconsumed bytes at the front.
    /// Returns the number of bytes now available (`end - pos`).
    #[cold]
    fn refill(&mut self) -> io::Result<usize> {
        // Move leftover bytes to the front.
        let leftover = self.end - self.pos;
        if leftover > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
        }
        self.pos = 0;
        self.end = leftover;
        while self.end < self.buf.len() {
            let n = self.inner.read(&mut self.buf[self.end..])?;
            if n == 0 {
                break;
            }
            self.end += n;
        }
        Ok(self.end - self.pos)
    }

    /// Ensure at least `n` bytes are available in the buffer (n <= BUF_CAP).
    /// Returns Err(UnexpectedEof) if the stream ends first.
    #[inline]
    fn ensure(&mut self, n: usize) -> io::Result<()> {
        if self.end - self.pos >= n {
            return Ok(());
        }
        self.refill()?;
        if self.end - self.pos >= n {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected eof",
            ))
        }
    }

    /// Read one unsigned byte.
    #[inline]
    pub fn u1(&mut self) -> io::Result<u8> {
        if self.pos >= self.end {
            self.ensure(1)?;
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        self.bytes_consumed += 1;
        Ok(b)
    }

    /// Read a big-endian `u16`.
    #[inline]
    pub fn u2(&mut self) -> io::Result<u16> {
        self.ensure(2)?;
        let p = self.pos;
        let v = u16::from_be_bytes([self.buf[p], self.buf[p + 1]]);
        self.pos = p + 2;
        self.bytes_consumed += 2;
        Ok(v)
    }

    /// Read a big-endian `u32`.
    #[inline]
    pub fn u4(&mut self) -> io::Result<u32> {
        self.ensure(4)?;
        let p = self.pos;
        let v = u32::from_be_bytes([
            self.buf[p],
            self.buf[p + 1],
            self.buf[p + 2],
            self.buf[p + 3],
        ]);
        self.pos = p + 4;
        self.bytes_consumed += 4;
        Ok(v)
    }

    /// Read a big-endian `u64`.
    #[inline]
    pub fn u8(&mut self) -> io::Result<u64> {
        self.ensure(8)?;
        let p = self.pos;
        let v = u64::from_be_bytes([
            self.buf[p],
            self.buf[p + 1],
            self.buf[p + 2],
            self.buf[p + 3],
            self.buf[p + 4],
            self.buf[p + 5],
            self.buf[p + 6],
            self.buf[p + 7],
        ]);
        self.pos = p + 8;
        self.bytes_consumed += 8;
        Ok(v)
    }

    /// Read an object id (`u4` or `u8` per the header's `id_size`).
    #[inline]
    pub fn id(&mut self) -> io::Result<u64> {
        match self.id_size {
            4 => Ok(self.u4()? as u64),
            8 => self.u8(),
            s => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported id_size: {s}"),
            )),
        }
    }

    /// Advance the stream by `n` bytes without materializing them.
    pub fn skip(&mut self, mut n: u64) -> io::Result<()> {
        let skipped_total = n;
        while n > 0 {
            let avail = self.end - self.pos;
            if avail == 0 {
                if self.refill()? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated dump: unexpected end of file while skipping record data",
                    ));
                }
                continue;
            }
            let take = (avail as u64).min(n) as usize;
            self.pos += take;
            n -= take as u64;
        }
        self.bytes_consumed += skipped_total;
        Ok(())
    }

    /// Read the next top-level HPROF record header (tag + timestamp + length).
    /// Returns `Ok(None)` on clean EOF (including truncated gzip streams).
    /// Any mid-header EOF is also treated as clean EOF rather than an error,
    /// since a truncated dump can cut off in the middle of a header.
    pub fn next_record(&mut self) -> io::Result<Option<(u8, u64)>> {
        let tag = match self.u1() {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            other => other?,
        };
        let _ts = match self.u4() {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            other => other?,
        };
        let length = match self.u4() {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            other => other?,
        };
        Ok(Some((tag, length as u64)))
    }

    /// Read exactly `n` bytes into a freshly allocated `Vec`.
    pub fn read_bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        if n > 1 << 30 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("read_bytes: requested {n} bytes exceeds 1 GiB sanity limit"),
            ));
        }
        let mut v = vec![0u8; n];
        self.read_into(&mut v)?;
        self.bytes_consumed += n as u64;
        Ok(v)
    }

    /// Like `read_bytes` but reuses an existing buffer to avoid repeated allocation.
    pub fn read_bytes_reuse(&mut self, buf: &mut Vec<u8>, n: usize) -> io::Result<()> {
        if n > 1 << 30 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("read_bytes_reuse: requested {n} bytes exceeds 1 GiB sanity limit"),
            ));
        }
        buf.resize(n, 0);
        self.read_into(buf)?;
        self.bytes_consumed += n as u64;
        Ok(())
    }

    /// Number of bytes delivered to callers since `open()`.
    /// Used to record the HPROF file offset of each object record.
    #[inline]
    pub fn bytes_consumed(&self) -> u64 {
        self.bytes_consumed
    }

    /// Fill `dst` completely from the internal buffer + underlying stream.
    pub(crate) fn read_into(&mut self, dst: &mut [u8]) -> io::Result<()> {
        let mut written = 0usize;
        // First, drain whatever is already buffered.
        while written < dst.len() {
            let avail = self.end - self.pos;
            if avail > 0 {
                let take = avail.min(dst.len() - written);
                dst[written..written + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                written += take;
            } else {
                // Buffer empty. For large remaining reads, read straight into dst
                // to bypass the intermediate buffer.
                let remaining = dst.len() - written;
                if remaining >= BUF_CAP {
                    self.inner.read_exact(&mut dst[written..]).map_err(|e| {
                        if e.kind() == io::ErrorKind::UnexpectedEof {
                            io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated dump: unexpected end of file while reading record data",
                            )
                        } else {
                            e
                        }
                    })?;
                    written = dst.len();
                } else if self.refill()? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated dump: unexpected end of file while reading record data",
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticky_eof_never_returns_data_after_eof() {
        // A reader that returns EOF once, then "grows" (like a file being written).
        struct Growing(u32);
        impl Read for Growing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                if self.0 == 2 {
                    Ok(0)
                } else {
                    buf[0] = 7;
                    Ok(1)
                }
            }
        }
        let mut r = StickyEof::new(Growing(0));
        let mut b = [0u8; 4];
        assert_eq!(r.read(&mut b).unwrap(), 1);
        assert_eq!(r.read(&mut b).unwrap(), 0, "EOF");
        assert_eq!(
            r.read(&mut b).unwrap(),
            0,
            "stays EOF although the inner reader has more"
        );
        assert_eq!(r.read(&mut []).unwrap(), 0);
    }

    // Field bug (v0.3.5 and later): opening a .hprof.gz that the JVM is still
    // writing, hitting EOF mid-stream, and then seeing the file grow made the
    // gzip decoder spin forever. The reader must finish (with partial data).
    #[test]
    fn growing_gzip_file_does_not_hang_the_reader() {
        use std::io::Write;
        let mut plain = b"JAVA PROFILE 1.0.2\0".to_vec();
        plain.extend_from_slice(&8u32.to_be_bytes());
        plain.extend_from_slice(&0u64.to_be_bytes());
        for i in 0..20_000u64 {
            // STRING_IN_UTF8 records: plenty of compressed data to cut into.
            let text = format!("string number {i} with some padding to compress");
            plain.push(0x01);
            plain.extend_from_slice(&0u32.to_be_bytes());
            plain.extend_from_slice(&((8 + text.len()) as u32).to_be_bytes());
            plain.extend_from_slice(&i.to_be_bytes());
            plain.extend_from_slice(text.as_bytes());
        }
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&plain).unwrap();
        let gz = e.finish().unwrap();
        let cut = gz.len() / 2;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.hprof.gz");
        std::fs::write(&path, &gz[..cut]).unwrap();
        let path_s = path.to_string_lossy().into_owned();

        let (tx, rx) = std::sync::mpsc::channel();
        let reader_path = path_s.clone();
        std::thread::spawn(move || {
            let mut r = HprofReader::open(&reader_path).unwrap();
            // Read to the (current) end of the stream: hits EOF mid-member.
            let mut first = 0u64;
            while let Ok(Some((_, len))) = r.next_record() {
                if r.skip(len).is_err() {
                    break;
                }
                first += 1;
                if first == 1 {
                    tx.send(("started", 0)).unwrap();
                }
            }
            // The rest of the stream arrives on the SAME open handle.
            tx.send(("hit-eof", first)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut more = 0u64;
            while let Ok(Some((_, len))) = r.next_record() {
                if r.skip(len).is_err() {
                    break;
                }
                more += 1;
            }
            tx.send(("done", more)).unwrap();
        });
        let wait = |want: &str| {
            let (got, n) = rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("reader hung waiting for '{want}'"));
            assert_eq!(got, want);
            n
        };
        wait("started");
        let before = wait("hit-eof");
        assert!(
            before > 0 && before < 20_000,
            "read a partial stream: {before}"
        );
        // The JVM finishes writing.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&gz[cut..])
            .unwrap();
        let after = wait("done");
        assert_eq!(after, 0, "EOF is permanent for this open; no bytes past it");
    }

    // Optional machine-local dumps for smoke tests, supplied via env vars so no
    // absolute path is baked into the source. Unset => the test no-ops.
    fn dump_plain() -> Option<String> {
        std::env::var("HPROF_TEST_DUMP").ok()
    }
    fn dump_gz() -> Option<String> {
        std::env::var("HPROF_TEST_DUMP_GZ").ok()
    }

    #[test]
    fn read_header_plain() {
        let Some(dump) = dump_plain() else {
            return;
        };
        let r = HprofReader::open(&dump).unwrap();
        assert!(
            r.id_size == 4 || r.id_size == 8,
            "bad id_size {}",
            r.id_size
        );
        assert!(
            r.format.starts_with("JAVA PROFILE"),
            "bad format {:?}",
            r.format
        );
        assert!(r.timestamp_ms > 0, "timestamp should be nonzero");
    }

    #[test]
    fn read_header_gz() {
        let Some(dump) = dump_gz() else {
            return;
        };
        let r = HprofReader::open(&dump).unwrap();
        assert!(r.id_size == 4 || r.id_size == 8);
        assert!(r.format.starts_with("JAVA PROFILE"));
    }

    #[test]
    fn read_primitives() {
        let data: Vec<u8> = vec![
            0xAB, 0x12, 0x34, 0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
            0x08,
        ];
        let mut r = HprofReader {
            format: String::new(),
            id_size: 4,
            timestamp_ms: 0,
            inner: Box::new(io::Cursor::new(data)),
            buf: vec![0u8; BUF_CAP],
            pos: 0,
            end: 0,
            bytes_consumed: 0,
            truncated_input: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(r.u1().unwrap(), 0xAB);
        assert_eq!(r.u2().unwrap(), 0x1234);
        assert_eq!(r.u4().unwrap(), 0xDEADBEEF);
        assert_eq!(r.u8().unwrap(), 0x0102030405060708);
    }

    #[test]
    fn skip_and_read() {
        let data: Vec<u8> = (0..100u8).collect();
        let mut r = HprofReader {
            format: String::new(),
            id_size: 8,
            timestamp_ms: 0,
            inner: Box::new(io::Cursor::new(data)),
            buf: vec![0u8; BUF_CAP],
            pos: 0,
            end: 0,
            bytes_consumed: 0,
            truncated_input: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(r.u1().unwrap(), 0);
        r.skip(9).unwrap(); // skip 1..=9
        assert_eq!(r.u1().unwrap(), 10);
        let mut buf = Vec::new();
        r.read_bytes_reuse(&mut buf, 5).unwrap();
        assert_eq!(buf, vec![11, 12, 13, 14, 15]);
    }

    // Build a minimal HPROF header blob: NUL-terminated format string, a 4-byte
    // id_size, then an 8-byte timestamp.
    fn header_blob(id_size: u32) -> Vec<u8> {
        let mut v = b"JAVA PROFILE 1.0.2\0".to_vec();
        v.extend_from_slice(&id_size.to_be_bytes());
        v.extend_from_slice(&1u64.to_be_bytes());
        v
    }

    fn reader_over(data: Vec<u8>) -> HprofReader {
        HprofReader {
            format: String::new(),
            id_size: 0,
            timestamp_ms: 0,
            inner: Box::new(io::Cursor::new(data)),
            buf: vec![0u8; BUF_CAP],
            pos: 0,
            end: 0,
            bytes_consumed: 0,
            truncated_input: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn read_header_accepts_4_and_8() {
        for sz in [4u32, 8] {
            let mut r = reader_over(header_blob(sz));
            r.read_header().unwrap();
            assert_eq!(r.id_size, sz as u8);
            assert!(r.format.starts_with("JAVA PROFILE"));
        }
    }

    #[test]
    fn read_header_rejects_bad_id_size() {
        // 260 truncates to 4 as a u8 — must be rejected, not silently accepted.
        for sz in [0u32, 2, 16, 260] {
            let mut r = reader_over(header_blob(sz));
            let err = r.read_header().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "sz={sz}");
        }
    }

    // Build a minimal valid HPROF dump: header + one minimal record.
    // Used to test truncated-gzip handling.
    fn minimal_hprof() -> Vec<u8> {
        let mut v = header_blob(4);
        // Append one STRING_IN_UTF8 (tag 0x01): timestamp(4) + length(4) + no bytes.
        v.push(0x01); // tag
        v.extend_from_slice(&0u32.to_be_bytes()); // timestamp
        v.extend_from_slice(&0u32.to_be_bytes()); // length = 0 (empty body)
        v
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn lenient_gz_decoder_clean_stream_not_truncated() {
        let gz = gzip_bytes(&minimal_hprof());
        let flag = Arc::new(AtomicBool::new(false));
        let mut dec = LenientGzDecoder::new(io::Cursor::new(gz), Arc::clone(&flag));
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, minimal_hprof(), "clean stream decompresses correctly");
        assert!(
            !flag.load(Ordering::Relaxed),
            "clean stream should not set truncated flag"
        );
    }

    #[test]
    fn lenient_gz_decoder_truncated_stream_sets_flag() {
        let gz = gzip_bytes(&minimal_hprof());
        // Drop the last 4 bytes to truncate the gzip trailer.
        let truncated = gz[..gz.len() - 4].to_vec();
        let flag = Arc::new(AtomicBool::new(false));
        let mut dec = LenientGzDecoder::new(io::Cursor::new(truncated), Arc::clone(&flag));
        let mut out = Vec::new();
        // Should not error — returns however many bytes decompressed successfully.
        dec.read_to_end(&mut out).unwrap();
        assert!(
            flag.load(Ordering::Relaxed),
            "truncated stream should set flag"
        );
    }

    #[test]
    fn from_reader_is_truncated_false_by_default() {
        let r = HprofReader::from_reader(io::Cursor::new(header_blob(4))).unwrap();
        assert!(!r.is_truncated());
    }
}
