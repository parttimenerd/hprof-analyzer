use std::io::{self, Cursor};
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

/// Origin of an HPROF byte stream — either a filesystem path or an in-memory
/// buffer. All parse passes take `&HprofSource` instead of `path: &str` and
/// call `source.open()` to start a new sequential scan.
///
/// Inner helper functions never see `HprofSource` — they take either a
/// pre-opened `&mut HprofReader` (single-scan) or an
/// `impl Fn() -> io::Result<HprofReader>` opener closure (multi-scan).
#[derive(Clone)]
pub enum HprofSource {
    /// A filesystem path (CLI / native use).
    Path(String),
    /// An in-memory buffer (WASM / test use).
    ///
    /// `Arc<Vec<u8>>` is used instead of `Arc<[u8]>` so that WASM can call
    /// `Arc::try_unwrap` after parsing to reclaim the buffer without copying.
    #[allow(dead_code)]
    Bytes { data: Arc<Vec<u8>>, name: String },
}

impl HprofSource {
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
            HprofSource::Path(p) => HprofReader::open(p),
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

    /// Total byte length — exact for `Bytes`, from `fs::metadata` for `Path`.
    pub fn len(&self) -> io::Result<u64> {
        match self {
            HprofSource::Path(p) => Ok(std::fs::metadata(p)?.len()),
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
            HprofSource::Path(p) => std::path::Path::new(p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(p),
            HprofSource::Bytes { name, .. } => name,
        }
    }

    /// Full path string for `Path`; same as `display_name` for `Bytes`.
    pub fn file_path(&self) -> &str {
        match self {
            HprofSource::Path(p) => p,
            HprofSource::Bytes { name, .. } => name,
        }
    }
}

impl From<&str> for HprofSource {
    fn from(p: &str) -> Self {
        HprofSource::Path(p.to_string())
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
        HprofSource::Path(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let s = HprofSource::from("tests/fixtures/dump_2_scala-doku.hprof");
        let len = s.len().unwrap();
        assert!(len > 0, "fixture should have non-zero length");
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
}
