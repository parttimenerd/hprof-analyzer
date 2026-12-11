//! Compressed holders for the large "cold" per-object arrays (shallow,
//! class_idx) that sit idle in RAM across the rpo -> inbound -> dominator peak
//! window. Compress right after they are built, hold the small blob across the
//! peak, and restore the full `Vec<u32>` only when a consumer needs random
//! access. deflate9 (flate2) is used; it is pure-Rust and WASM-compatible.

use std::io::{self, Read, Write};

/// Which codec to use across the peak window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    /// No compression: keep the live Vec (no RSS win; A/B escape hatch).
    None,
    /// deflate at max level (flate2 Compression::best()). High RSS savings, slow.
    Deflate9,
    /// deflate at level 1 (flate2 Compression::fast()). Moderate RSS savings, fast.
    /// Same wire format as Deflate9 — same decompressor, just lower compression ratio.
    Deflate1,
    /// zstd at level 1. Valid for `IdMap::compress`/`from_compressed` and
    /// `CompressedU32::compress`/`restore`. Much faster than Deflate1 (~5-10x)
    /// on large arrays; not implemented for `CompressedU64`/`CompressedBytes`.
    #[cfg(feature = "native")]
    Zstd1,
}

impl Codec {
    /// Parse a codec name; test-only A/B helper.
    #[cfg(test)]
    pub fn parse(s: &str) -> Option<Codec> {
        match s {
            "none" => Some(Codec::None),
            "deflate9" | "deflate" => Some(Codec::Deflate9),
            "deflate1" => Some(Codec::Deflate1),
            #[cfg(feature = "native")]
            "zstd1" => Some(Codec::Zstd1),
            _ => None,
        }
    }
}

/// DEFLATE level actually requested by a codec.
///
/// The compressed blob produced by `CompressedBytes`/`CompressedU64` is an
/// **in-memory carrier only**: every consumer decompresses it (`restore`) before
/// use, and nothing ever writes the blob to an emitted file — the `.index` bytes
/// come from MAT's own bit-packing streamer, which sees the *decompressed*
/// values. DEFLATE is a format, so any level decompresses to the identical
/// input. The level therefore affects only CPU time and how much RSS the carrier
/// holds, never a byte anyone downstream can observe.
fn deflate_level(codec: Codec) -> flate2::Compression {
    match codec {
        Codec::Deflate9 => flate2::Compression::best(),
        _ => flate2::Compression::fast(),
    }
}

fn deflate_compress(raw: &[u8], level: flate2::Compression) -> io::Result<Vec<u8>> {
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), level);
    e.write_all(raw)?;
    e.finish()
}

/// Deflate a `u32` slice as little-endian bytes WITHOUT materializing the full
/// `len*4` byte intermediate. Feeds the encoder in bounded 64 KiB chunks, so the
/// transient is O(64 KiB) instead of O(n): on large dense arrays (e.g. parent_pre
/// at ~2 GB) this removes a ~2 GB copy that otherwise spiked peak RSS during the
/// rpo→inbound window. The compressed output is byte-identical to compressing the
/// concatenated LE bytes in one shot (DEFLATE output depends only on the input
/// byte stream, not on write-call boundaries).
fn deflate_compress_u32_le(v: &[u32], level: flate2::Compression) -> io::Result<Vec<u8>> {
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), level);
    // 16384 u32 = 64 KiB per flush.
    let mut buf = [0u8; 16384 * 4];
    let mut chunks = v.chunks(16384);
    for chunk in &mut chunks {
        let nbytes = chunk.len() * 4;
        for (i, &x) in chunk.iter().enumerate() {
            buf[i * 4..i * 4 + 4].copy_from_slice(&x.to_le_bytes());
        }
        e.write_all(&buf[..nbytes])?;
    }
    e.finish()
}

/// Compress a `u32` slice as LE bytes using zstd level 1, streaming in 64 KiB
/// chunks to avoid a full-size intermediate. ~5-10x faster than Deflate1 on
/// the RPO parent_pre array (~2 GB). Native builds only.
#[cfg(feature = "native")]
fn zstd_compress_u32_le(v: &[u32]) -> io::Result<Vec<u8>> {
    // On LE platforms (x86_64), u32 is already stored as 4 LE bytes in memory
    // — reinterpret directly as &[u8] to feed the encoder without copying.
    // Mirrors the inverse cast in CompressedU32::restore (Zstd1 path).
    #[cfg(not(target_endian = "little"))]
    compile_error!("zstd_compress_u32_le assumes little-endian byte order");
    let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) };
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).map_err(io::Error::other)?;
    enc.write_all(bytes)?;
    enc.finish()
}

fn deflate_decompress(blob: &[u8], cap: usize) -> io::Result<Vec<u8>> {
    let mut d = flate2::read::DeflateDecoder::new(blob);
    let mut out = Vec::with_capacity(cap);
    d.read_to_end(&mut out)?;
    Ok(out)
}

/// A `Vec<u32>` held compressed across the peak window, restorable losslessly.
///
/// With `Codec::None` this keeps the live `Vec<u32>` unchanged (no free); with
/// `Codec::Deflate9` it holds only a compressed blob of the LE bytes and the
/// original element count.
pub struct CompressedU32 {
    codec: Codec,
    /// Compressed blob (Deflate9) or empty (None).
    blob: Vec<u8>,
    /// Live copy for the None codec (empty for Deflate9).
    raw: Vec<u32>,
    len: usize,
}

/// Builds a [`CompressedU32`] from values pushed one at a time, compressing
/// in 64 KiB chunks as they arrive — so a large array (e.g. the RPO
/// `parent_pre`, ~2 GB at 514M objects) is never held uncompressed. Restores
/// to exactly the pushed sequence, like `CompressedU32::compress` of that Vec.
pub struct CompressedU32Builder {
    codec: Codec,
    len: usize,
    buf: Vec<u8>,
    sink: BuilderSink,
}

enum BuilderSink {
    Raw(Vec<u32>),
    Deflate(flate2::write::DeflateEncoder<Vec<u8>>),
    #[cfg(feature = "native")]
    Zstd(zstd::stream::write::Encoder<'static, Vec<u8>>),
}

impl CompressedU32Builder {
    const CHUNK_BYTES: usize = 16384 * 4;

    pub fn new(codec: Codec) -> io::Result<Self> {
        let sink = match codec {
            Codec::None => BuilderSink::Raw(Vec::new()),
            Codec::Deflate9 => BuilderSink::Deflate(flate2::write::DeflateEncoder::new(
                Vec::new(),
                flate2::Compression::best(),
            )),
            Codec::Deflate1 => BuilderSink::Deflate(flate2::write::DeflateEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            )),
            #[cfg(feature = "native")]
            Codec::Zstd1 => BuilderSink::Zstd(
                zstd::stream::write::Encoder::new(Vec::new(), 1).map_err(io::Error::other)?,
            ),
        };
        Ok(Self {
            codec,
            len: 0,
            buf: Vec::with_capacity(Self::CHUNK_BYTES),
            sink,
        })
    }

    #[inline]
    pub fn push(&mut self, x: u32) -> io::Result<()> {
        self.len += 1;
        if let BuilderSink::Raw(v) = &mut self.sink {
            v.push(x);
            return Ok(());
        }
        self.buf.extend_from_slice(&x.to_le_bytes());
        if self.buf.len() >= Self::CHUNK_BYTES {
            self.flush_chunk()?;
        }
        Ok(())
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        match &mut self.sink {
            BuilderSink::Raw(_) => {}
            BuilderSink::Deflate(e) => e.write_all(&self.buf)?,
            #[cfg(feature = "native")]
            BuilderSink::Zstd(e) => e.write_all(&self.buf)?,
        }
        self.buf.clear();
        Ok(())
    }

    /// Number of values pushed so far.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn finish(mut self) -> io::Result<CompressedU32> {
        self.flush_chunk()?;
        let (blob, raw) = match self.sink {
            BuilderSink::Raw(v) => (Vec::new(), v),
            BuilderSink::Deflate(e) => (e.finish()?, Vec::new()),
            #[cfg(feature = "native")]
            BuilderSink::Zstd(e) => (e.finish()?, Vec::new()),
        };
        Ok(CompressedU32 {
            codec: self.codec,
            blob,
            raw,
            len: self.len,
        })
    }
}

impl CompressedU32 {
    /// Compress `v` under `codec`.
    pub fn compress(v: &[u32], codec: Codec) -> io::Result<Self> {
        let len = v.len();
        match codec {
            Codec::None => Ok(Self {
                codec,
                blob: Vec::new(),
                raw: v.to_vec(),
                len,
            }),
            Codec::Deflate9 => {
                let blob = deflate_compress_u32_le(v, flate2::Compression::best())?;
                Ok(Self {
                    codec,
                    blob,
                    raw: Vec::new(),
                    len,
                })
            }
            Codec::Deflate1 => {
                let blob = deflate_compress_u32_le(v, flate2::Compression::fast())?;
                Ok(Self {
                    codec: Codec::Deflate1,
                    blob,
                    raw: Vec::new(),
                    len,
                })
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => {
                let blob = zstd_compress_u32_le(v)?;
                Ok(Self {
                    codec: Codec::Zstd1,
                    blob,
                    raw: Vec::new(),
                    len,
                })
            }
        }
    }

    /// Restore the full `Vec<u32>` (byte-identical to the original input).
    /// Uses a streaming 64 KiB decoder to avoid materializing a full-size byte
    /// intermediate (which would transiently double peak RSS to ~4 GB on large dumps).
    pub fn restore(&self) -> io::Result<Vec<u32>> {
        match self.codec {
            Codec::None => Ok(self.raw.clone()),
            Codec::Deflate9 | Codec::Deflate1 => {
                let mut out = Vec::with_capacity(self.len);
                self.for_each_u32(|x| out.push(x))?;
                Ok(out)
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => {
                // Bulk decompress directly into Vec<u32> storage, avoiding
                // both a streaming loop and a transient Vec<u8> intermediate.
                // The zstd::bulk API decompresses in one ZSTD_decompress call,
                // eliminating ~32K stream-read round-trips for a 2GB array.
                // Safety: Vec<u32> has alignment 4; we cast its backing storage
                // to &mut [u8] for zstd, which writes the same LE bytes that
                // zstd_compress_u32_le encoded. On LE platforms (x86_64) the
                // resulting u32 values are correct without any byte-swap.
                let mut out = vec![0u32; self.len];
                let byte_len = self.len.checked_mul(4).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "cvec: len * 4 overflows usize")
                })?;
                let out_bytes: &mut [u8] = unsafe {
                    std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, byte_len)
                };
                let written = zstd::bulk::decompress_to_buffer(&self.blob, out_bytes)
                    .map_err(io::Error::other)?;
                if written != byte_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("zstd restore: expected {} bytes, got {}", byte_len, written),
                    ));
                }
                Ok(out)
            }
        }
    }

    /// Stream the decompressed `u32` sequence through `f` WITHOUT ever holding
    /// the full decompressed buffer. Keeps the transient O(64 KiB) rather than
    /// O(n). For `Codec::None` the live `Vec<u32>` is iterated directly.
    pub fn for_each_u32<F: FnMut(u32)>(&self, mut f: F) -> io::Result<()> {
        match self.codec {
            Codec::None => {
                for &x in &self.raw {
                    f(x);
                }
                Ok(())
            }
            Codec::Deflate9 | Codec::Deflate1 => {
                stream_u32s(flate2::read::DeflateDecoder::new(&self.blob[..]), &mut f)
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => stream_u32s(zstd::stream::Decoder::new(&self.blob[..])?, &mut f),
        }
    }

    /// Decompress the element at `target_idx` by streaming through the data. O(n).
    /// Use only for single-element lookups; prefer `restore()` for batch access.
    #[allow(dead_code)]
    pub fn get_at(&self, target_idx: usize) -> io::Result<Option<u32>> {
        match self.codec {
            Codec::None => Ok(self.raw.get(target_idx).copied()),
            Codec::Deflate9 | Codec::Deflate1 => {
                let mut cur = 0usize;
                let mut found = None;
                self.for_each_u32(|x| {
                    if cur == target_idx {
                        found = Some(x);
                    }
                    cur += 1;
                })?;
                Ok(found)
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => {
                let mut cur = 0usize;
                let mut found = None;
                self.for_each_u32(|x| {
                    if cur == target_idx {
                        found = Some(x);
                    }
                    cur += 1;
                })?;
                Ok(found)
            }
        }
    }

    /// Decompress elements in `[start, end)` by streaming. O(end).
    /// Use only for range lookups; prefer `restore()` for batch access.
    #[allow(dead_code)]
    pub fn slice_at(&self, start: usize, end: usize) -> io::Result<Vec<u32>> {
        if start >= end {
            return Ok(Vec::new());
        }
        match self.codec {
            Codec::None => {
                let len = self.raw.len();
                Ok(self.raw[start.min(len)..end.min(len)].to_vec())
            }
            Codec::Deflate9 | Codec::Deflate1 => {
                let mut result = Vec::with_capacity(end - start);
                let mut i = 0usize;
                self.for_each_u32(|x| {
                    if i >= start && i < end {
                        result.push(x);
                    }
                    i += 1;
                })?;
                Ok(result)
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => {
                let mut result = Vec::with_capacity(end - start);
                let mut i = 0usize;
                self.for_each_u32(|x| {
                    if i >= start && i < end {
                        result.push(x);
                    }
                    i += 1;
                })?;
                Ok(result)
            }
        }
    }

    /// Bytes currently held (blob for Deflate9/Zstd1, raw*4 for None).
    #[allow(dead_code)]
    pub fn held_bytes(&self) -> usize {
        match self.codec {
            Codec::None => self.raw.len() * 4,
            Codec::Deflate9 | Codec::Deflate1 => self.blob.len(),
            #[cfg(feature = "native")]
            Codec::Zstd1 => self.blob.len(),
        }
    }
}

/// Decode a stream of LE u32s from `r`, calling `f` for each one.
/// Uses a fixed 64 KiB buffer so the transient is O(64 KiB).
fn stream_u32s<R: Read, F: FnMut(u32)>(mut r: R, f: &mut F) -> io::Result<()> {
    let mut buf = [0u8; 64 * 1024];
    let mut carry: [u8; 4] = [0; 4];
    let mut carry_len = 0usize;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        // Complete a partial u32 left over from the previous read.
        while carry_len > 0 && i < n {
            carry[carry_len] = buf[i];
            carry_len += 1;
            i += 1;
            if carry_len == 4 {
                f(u32::from_le_bytes(carry));
                carry_len = 0;
            }
        }
        // Whole u32s inside this buffer.
        while i + 4 <= n {
            f(u32::from_le_bytes([
                buf[i],
                buf[i + 1],
                buf[i + 2],
                buf[i + 3],
            ]));
            i += 4;
        }
        // Stash a 1-3 byte tail for the next read.
        while i < n {
            carry[carry_len] = buf[i];
            carry_len += 1;
            i += 1;
        }
    }
    if carry_len != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "stream_u32s: decompressed data length is not a multiple of 4 ({} trailing bytes)",
                carry_len
            ),
        ));
    }
    Ok(())
}

/// A `Vec<u64>` held compressed across the peak window. Same codec choices as
/// [`CompressedU32`]. Used for `mat_addrs` and `mat_hprof_offsets`.
pub struct CompressedU64 {
    codec: Codec,
    blob: Vec<u8>,
    raw: Vec<u64>,
    len: usize,
}

impl CompressedU64 {
    /// Decompress the element at `target_idx` by streaming through the data. O(n).
    /// Use only for single-element lookups; prefer `restore()` for batch access.
    #[allow(dead_code)]
    pub fn get_at(&self, target_idx: usize) -> io::Result<Option<u64>> {
        match self.codec {
            Codec::None => Ok(self.raw.get(target_idx).copied()),
            Codec::Deflate9 | Codec::Deflate1 => {
                let mut r = flate2::read::DeflateDecoder::new(&self.blob[..]);
                let mut buf = [0u8; 8];
                let mut i = 0usize;
                loop {
                    match r.read_exact(&mut buf) {
                        Ok(()) => {
                            if i == target_idx {
                                return Ok(Some(u64::from_le_bytes(buf)));
                            }
                            i += 1;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                            return Ok(None);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => unreachable!("Zstd1 is only for IdMap, not CompressedU64"),
        }
    }

    pub fn compress(v: &[u64], codec: Codec) -> io::Result<Self> {
        let len = v.len();
        match codec {
            Codec::None => Ok(Self {
                codec,
                blob: Vec::new(),
                raw: v.to_vec(),
                len,
            }),
            Codec::Deflate9 | Codec::Deflate1 => {
                let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                let blob = deflate_compress(&bytes, deflate_level(codec))?;
                Ok(Self {
                    codec,
                    blob,
                    raw: Vec::new(),
                    len,
                })
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => unreachable!("Zstd1 is only for IdMap, not CompressedU64"),
        }
    }

    pub fn restore(&self) -> io::Result<Vec<u64>> {
        match self.codec {
            Codec::None => Ok(self.raw.clone()),
            Codec::Deflate9 | Codec::Deflate1 => {
                let expected = self.len.checked_mul(8).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "CompressedU64: len * 8 overflows usize",
                    )
                })?;
                let bytes = deflate_decompress(&self.blob, expected)?;
                if bytes.len() != expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "CompressedU64::restore: expected {} bytes, got {}",
                            expected,
                            bytes.len()
                        ),
                    ));
                }
                Ok(bytes
                    .chunks_exact(8)
                    .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                    .collect())
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => unreachable!("Zstd1 is only for IdMap, not CompressedU64"),
        }
    }

    #[allow(dead_code)]
    pub fn held_bytes(&self) -> usize {
        match self.codec {
            Codec::None => self.raw.len() * 8,
            Codec::Deflate9 | Codec::Deflate1 => self.blob.len(),
            #[cfg(feature = "native")]
            Codec::Zstd1 => unreachable!("Zstd1 is only for IdMap, not CompressedU64"),
        }
    }
}

/// A `Vec<u8>` held compressed across a peak window. Used for `inb_data`
/// (vbyte-encoded inbound edge bytes) to avoid inflating the emit_outbound peak.
pub struct CompressedBytes {
    codec: Codec,
    blob: Vec<u8>,
    raw: Vec<u8>,
    /// Uncompressed byte count; used as capacity hint for decompression.
    uncompressed_len: usize,
}

impl CompressedBytes {
    pub fn compress(v: Vec<u8>, codec: Codec) -> io::Result<Self> {
        let uncompressed_len = v.len();
        match codec {
            Codec::None => Ok(Self {
                codec,
                blob: Vec::new(),
                raw: v,
                uncompressed_len,
            }),
            Codec::Deflate9 | Codec::Deflate1 => {
                let blob = deflate_compress(&v, deflate_level(codec))?;
                Ok(Self {
                    codec,
                    blob,
                    raw: Vec::new(),
                    uncompressed_len,
                })
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => unreachable!("Zstd1 is only for IdMap, not CompressedBytes"),
        }
    }

    pub fn restore(self) -> io::Result<Vec<u8>> {
        match self.codec {
            Codec::None => Ok(self.raw),
            Codec::Deflate9 | Codec::Deflate1 => {
                deflate_decompress(&self.blob, self.uncompressed_len)
            }
            #[cfg(feature = "native")]
            Codec::Zstd1 => unreachable!("Zstd1 is only for IdMap, not CompressedBytes"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn builder_restores_exactly_the_pushed_sequence() {
        // Across chunk boundaries (16384 values per chunk) and for every codec.
        let v: Vec<u32> = (0..100_003u32)
            .map(|i| i.wrapping_mul(2_654_435_761) ^ (i >> 3))
            .collect();
        let mut codecs = vec![Codec::None, Codec::Deflate1, Codec::Deflate9];
        #[cfg(feature = "native")]
        codecs.push(Codec::Zstd1);
        for codec in codecs {
            let mut b = CompressedU32Builder::new(codec).unwrap();
            for &x in &v {
                b.push(x).unwrap();
            }
            assert_eq!(b.len(), v.len());
            let c = b.finish().unwrap();
            assert_eq!(c.restore().unwrap(), v, "{codec:?}");
            assert_eq!(
                c.restore().unwrap(),
                CompressedU32::compress(&v, codec)
                    .unwrap()
                    .restore()
                    .unwrap()
            );
        }
        let empty = CompressedU32Builder::new(Codec::Deflate1)
            .unwrap()
            .finish()
            .unwrap();
        assert!(empty.restore().unwrap().is_empty());
    }

    use super::*;

    #[test]
    fn roundtrip_repetitive_deflate() {
        let mut v: Vec<u32> = Vec::new();
        for k in 0..1000u32 {
            for _ in 0..500 {
                v.push(k);
            }
        }
        let c = CompressedU32::compress(&v, Codec::Deflate9).unwrap();
        assert_eq!(c.restore().unwrap(), v);
        assert!(c.held_bytes() < v.len() * 4);
    }

    #[test]
    fn roundtrip_random_deflate() {
        let mut v: Vec<u32> = Vec::with_capacity(10_000);
        let mut state = 0x12345678u32;
        for _ in 0..10_000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            v.push(state);
        }
        let c = CompressedU32::compress(&v, Codec::Deflate9).unwrap();
        assert_eq!(c.restore().unwrap(), v);
    }

    #[test]
    fn roundtrip_none() {
        let v: Vec<u32> = vec![1, 2, 3, 0, u32::MAX, 42];
        let c = CompressedU32::compress(&v, Codec::None).unwrap();
        assert_eq!(c.restore().unwrap(), v);
        assert_eq!(c.held_bytes(), v.len() * 4);
    }

    #[test]
    fn empty() {
        let v: Vec<u32> = Vec::new();
        for codec in [Codec::None, Codec::Deflate9] {
            let c = CompressedU32::compress(&v, codec).unwrap();
            assert_eq!(c.restore().unwrap(), v);
        }
    }

    #[test]
    fn for_each_u32_matches_restore() {
        let mut v: Vec<u32> = Vec::with_capacity(100_000);
        let mut state = 0x9e3779b9u32;
        for _ in 0..100_000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            v.push(state);
        }
        v.extend_from_slice(&[0, u32::MAX, 1, 0]);
        for codec in [Codec::None, Codec::Deflate9] {
            let c = CompressedU32::compress(&v, codec).unwrap();
            let mut got: Vec<u32> = Vec::with_capacity(v.len());
            c.for_each_u32(|x| got.push(x)).unwrap();
            assert_eq!(got, v, "codec {codec:?}");
        }
    }

    #[test]
    fn deflate_level_changes_only_size_not_restored_bytes() {
        // The `CompressedBytes`/`CompressedU64` deflate blob is an in-memory
        // carrier: `restore()` is always called before use and nothing writes
        // the blob to an emitted file. This pins the property that makes
        // honouring `Deflate1` (instead of silently deflating at level 9) safe:
        // the restored bytes — the only thing any downstream consumer sees —
        // must be identical at both levels.
        //
        // The data mimics a real carrier (dense, near-monotonic offsets): a
        // level-1 blob is larger than a level-9 blob, so the levels really do
        // differ and the equality below is not vacuous.
        let mut state = 0x9E37_79B9u64;
        let v: Vec<u64> = (0..200_000u64)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                i.wrapping_mul(8).wrapping_add(state & 0x3f)
            })
            .collect();

        let c1 = CompressedU64::compress(&v, Codec::Deflate1).unwrap();
        let c9 = CompressedU64::compress(&v, Codec::Deflate9).unwrap();
        assert_eq!(c1.restore().unwrap(), v, "Deflate1 must round-trip");
        assert_eq!(c9.restore().unwrap(), v, "Deflate9 must round-trip");
        assert_eq!(
            c1.restore().unwrap(),
            c9.restore().unwrap(),
            "restored bytes must not depend on the deflate level"
        );
        assert!(
            c1.held_bytes() >= c9.held_bytes(),
            "level 1 should not out-compress level 9 ({} < {})",
            c1.held_bytes(),
            c9.held_bytes()
        );

        // Same property for the byte carrier (`inb_data`, hprof offsets).
        let raw: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let b1 = CompressedBytes::compress(raw.clone(), Codec::Deflate1).unwrap();
        let b9 = CompressedBytes::compress(raw.clone(), Codec::Deflate9).unwrap();
        assert_eq!(b1.restore().unwrap(), raw, "Deflate1 bytes must round-trip");
        assert_eq!(b9.restore().unwrap(), raw, "Deflate9 bytes must round-trip");
    }

    #[test]
    fn streaming_u32_compress_matches_oneshot() {
        // The chunked streaming compressor must produce a byte-identical blob to
        // the old one-shot (materialize-then-deflate) path, across chunk-boundary
        // sizes. This guards byte-exactness of the compressed cold arrays.
        fn oneshot(v: &[u32]) -> Vec<u8> {
            let mut bytes = Vec::with_capacity(v.len() * 4);
            for &x in v {
                bytes.extend_from_slice(&x.to_le_bytes());
            }
            deflate_compress(&bytes, flate2::Compression::best()).unwrap()
        }
        let mut state = 0x1234_5678u32;
        // Sizes straddling the 16384-u32 (64 KiB) chunk boundary.
        for &n in &[0usize, 1, 16383, 16384, 16385, 40000] {
            let mut v: Vec<u32> = Vec::with_capacity(n);
            for _ in 0..n {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                v.push(state);
            }
            assert_eq!(
                deflate_compress_u32_le(&v, flate2::Compression::best()).unwrap(),
                oneshot(&v),
                "streaming blob differs from one-shot at n={n}"
            );
            // And it must still round-trip.
            let c = CompressedU32::compress(&v, Codec::Deflate9).unwrap();
            assert_eq!(c.restore().unwrap(), v, "roundtrip failed at n={n}");
        }
    }

    #[cfg(feature = "native")]
    #[test]
    fn roundtrip_zstd1_compressed_u32() {
        let mut v: Vec<u32> = Vec::with_capacity(50_000);
        let mut state = 0xdeadbeef_u32;
        for _ in 0..50_000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            v.push(state);
        }
        v.extend_from_slice(&[0, u32::MAX, 1, 42]);
        let c = CompressedU32::compress(&v, Codec::Zstd1).unwrap();
        assert_eq!(c.restore().unwrap(), v);
        // zstd may not compress small random inputs below raw size; just verify roundtrip.
        let _ = c.held_bytes(); // must not panic
        let mut got: Vec<u32> = Vec::with_capacity(v.len());
        c.for_each_u32(|x| got.push(x)).unwrap();
        assert_eq!(got, v);
    }

    #[test]
    fn codec_parse() {
        assert_eq!(Codec::parse("none"), Some(Codec::None));
        assert_eq!(Codec::parse("deflate9"), Some(Codec::Deflate9));
        assert_eq!(Codec::parse("deflate"), Some(Codec::Deflate9));
        assert_eq!(Codec::parse("deflate1"), Some(Codec::Deflate1));
        assert_eq!(Codec::parse("zstd"), None);
    }

    #[test]
    fn test_get_at_u32() {
        let data: Vec<u32> = (0..1000).collect();
        let c = CompressedU32::compress(&data, Codec::Deflate9).unwrap();
        assert_eq!(c.get_at(0).unwrap(), Some(0));
        assert_eq!(c.get_at(999).unwrap(), Some(999));
        assert_eq!(c.get_at(1000).unwrap(), None);
        assert_eq!(c.slice_at(10, 15).unwrap(), vec![10u32, 11, 12, 13, 14]);
        assert_eq!(c.slice_at(0, 0).unwrap(), Vec::<u32>::new());
        assert_eq!(c.slice_at(998, 1001).unwrap(), vec![998u32, 999]);

        // Also test Codec::None path
        let c2 = CompressedU32::compress(&data, Codec::None).unwrap();
        assert_eq!(c2.get_at(500).unwrap(), Some(500));
        assert_eq!(c2.slice_at(5, 8).unwrap(), vec![5u32, 6, 7]);
    }

    #[test]
    fn test_get_at_u64() {
        let data: Vec<u64> = (0..500u64).map(|i| i * 1_000_000).collect();
        let c = CompressedU64::compress(&data, Codec::Deflate9).unwrap();
        assert_eq!(c.get_at(0).unwrap(), Some(0));
        assert_eq!(c.get_at(499).unwrap(), Some(499 * 1_000_000));
        assert_eq!(c.get_at(500).unwrap(), None);

        // Also test Codec::None path
        let c2 = CompressedU64::compress(&data, Codec::None).unwrap();
        assert_eq!(c2.get_at(100).unwrap(), Some(100 * 1_000_000));
        assert_eq!(c2.get_at(500).unwrap(), None);
    }
}
