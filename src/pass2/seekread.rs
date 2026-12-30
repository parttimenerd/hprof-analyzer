//! Object-offset reads for the query engine's late capture steps.
//!
//! The cache's `offsets.bin` (dense index -> byte offset of the object's
//! `INSTANCE_DUMP` / `PRIM_ARRAY_DUMP` sub-record, `0` for class objects) lets
//! a step that needs a handful of objects read just those records instead of
//! scanning the whole dump: extra hop levels of a multi-hop reference path, and
//! the backing arrays of the Strings a `toString(...)` query returns.
//!
//! Everything here is best-effort: any problem (no cache, gz/zip dump, a stale
//! offset, too many objects to be worth seeking) makes the caller fall back to
//! the sequential scan, which produces the identical result.

use std::io;

/// Above this many objects a sequential scan beats random reads.
pub(crate) const SEEK_MAX_OBJECTS: usize = 2_000_000;

/// Read access to individual objects of a plain dump by file offset.
pub(crate) struct SeekCtx {
    path: String,
    id_size: usize,
    #[cfg(feature = "native")]
    cache: crate::cache::CacheDir,
}

impl SeekCtx {
    /// `Some` for a plain (uncompressed) dump whose cache holds `offsets.bin`.
    #[cfg(feature = "native")]
    pub(crate) fn open(source: &crate::source::HprofSource, id_size: u8) -> Option<Self> {
        if std::env::var_os("HPROF_NO_SEEK").is_some() {
            return None;
        }
        let crate::source::HprofSource::Path(p, _) = source else {
            return None;
        };
        if !source.is_plain().ok()? {
            return None;
        }
        let cache = crate::cache::CacheDir::for_dump(std::path::Path::new(p)).ok()?;
        if !cache.has_hprof_offsets() {
            return None;
        }
        Some(Self {
            path: p.clone(),
            id_size: id_size as usize,
            cache,
        })
    }

    #[cfg(not(feature = "native"))]
    pub(crate) fn open(_source: &crate::source::HprofSource, _id_size: u8) -> Option<Self> {
        None
    }

    /// Offsets of the objects whose dense index satisfies `want`, sorted by
    /// file offset (class objects, offset 0, are dropped). `None` when the
    /// offsets cannot be read.
    #[cfg(feature = "native")]
    pub(crate) fn offsets_of(&self, want: &dyn Fn(u32) -> bool) -> Option<Vec<(u32, u64)>> {
        let mut v = self.cache.read_hprof_offsets_filtered(want).ok()??;
        v.retain(|&(_, off)| off != 0);
        v.sort_unstable_by_key(|&(_, off)| off);
        Some(v)
    }

    #[cfg(not(feature = "native"))]
    pub(crate) fn offsets_of(&self, _want: &dyn Fn(u32) -> bool) -> Option<Vec<(u32, u64)>> {
        None
    }

    /// Visit `INSTANCE_DUMP` records at `offsets` (`f(dense, addr, class_id,
    /// blob)`). Errors on anything that is not an instance record (stale offsets).
    #[cfg(unix)]
    pub(crate) fn instances(
        &self,
        offsets: &[(u32, u64)],
        mut f: impl FnMut(u32, u64, u64, &[u8]),
    ) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::open(&self.path)?;
        let ids = self.id_size;
        let mut head = vec![0u8; 1 + ids + 4 + ids + 4];
        let mut blob: Vec<u8> = Vec::with_capacity(256);
        for &(dense, off) in offsets {
            file.read_exact_at(&mut head, off)?;
            if head[0] != crate::types::heap::INSTANCE_DUMP {
                // Arrays are legitimate frontier members; they carry no instance
                // fields. Anything that is not a heap object record is stale.
                use crate::types::heap::{CLASS_DUMP, OBJ_ARRAY_DUMP, PRIM_ARRAY_DUMP};
                if matches!(head[0], CLASS_DUMP | OBJ_ARRAY_DUMP | PRIM_ARRAY_DUMP) {
                    continue;
                }
                return Err(stale(off, head[0]));
            }
            let addr = be(&head[1..1 + ids]);
            let class_id = be(&head[1 + ids + 4..1 + ids + 4 + ids]);
            let len = be(&head[1 + ids + 4 + ids..]) as usize;
            blob.resize(len, 0);
            file.read_exact_at(&mut blob, off + head.len() as u64)?;
            f(dense, addr, class_id, &blob);
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn instances(
        &self,
        _offsets: &[(u32, u64)],
        _f: impl FnMut(u32, u64, u64, &[u8]),
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no positioned reads",
        ))
    }

    /// Visit `PRIM_ARRAY_DUMP` records at `offsets` (`f(dense, addr, elem_bytes)`).
    #[cfg(unix)]
    pub(crate) fn prim_arrays(
        &self,
        offsets: &[(u32, u64)],
        mut f: impl FnMut(u32, u64, &[u8]),
    ) -> io::Result<()> {
        use crate::types::HprofType;
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::open(&self.path)?;
        let ids = self.id_size;
        let mut head = vec![0u8; 1 + ids + 4 + 4 + 1];
        let mut data: Vec<u8> = Vec::with_capacity(256);
        for &(dense, off) in offsets {
            file.read_exact_at(&mut head, off)?;
            if head[0] != crate::types::heap::PRIM_ARRAY_DUMP {
                return Err(stale(off, head[0]));
            }
            let addr = be(&head[1..1 + ids]);
            let count = be(&head[1 + ids + 4..1 + ids + 8]);
            let esz = HprofType::from_code(head[1 + ids + 8])
                .map(|t| t.byte_size() as u64)
                .unwrap_or(1);
            data.resize((count * esz) as usize, 0);
            file.read_exact_at(&mut data, off + head.len() as u64)?;
            f(dense, addr, &data);
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn prim_arrays(
        &self,
        _offsets: &[(u32, u64)],
        _f: impl FnMut(u32, u64, &[u8]),
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no positioned reads",
        ))
    }
}

fn be(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |a, &x| (a << 8) | x as u64)
}

fn stale(off: u64, tag: u8) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("offsets.bin is stale: unexpected record tag 0x{tag:02x} at offset {off}"),
    )
}
