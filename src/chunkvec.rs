//! Chunked u32 store for large fill-then-consume arrays.
//!
//! `inb_flat` in the inbound CSR build is filled by random-access scatter, then
//! consumed strictly left-to-right in Phase-4. A single flat `Vec<u32>` must
//! stay fully live until the last node is encoded, so it coexists with the
//! fully-built `inb_data` at the global RSS peak. Splitting the backing store
//! into fixed power-of-two chunks lets Phase-4 free each chunk the moment its
//! read cursor passes it, so remaining(inb_flat)+built(inb_data) peaks far below
//! their sum.
//!
//! Indexing uses shift/mask (CHUNK_LOG) so the scatter-fill hot path stays cheap.

const CHUNK_LOG: usize = 26; // 2^26 u32 = 64M slots = 256 MB per chunk
const CHUNK_LEN: usize = 1 << CHUNK_LOG;
const CHUNK_MASK: usize = CHUNK_LEN - 1;

/// Fill-then-consume u32 array split into fixed 256 MB chunks so each chunk can
/// be freed the instant its read cursor passes it (see module docs for the RSS
/// rationale). Empty inner `Vec`s mark already-freed chunks.
#[derive(Default)]
pub struct ChunkU32 {
    chunks: Vec<Vec<u32>>,
    total_len: usize,
}

impl ChunkU32 {
    /// Returns true if no slots are allocated (len == 0).
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Build a ChunkU32 from a flat Vec (useful in tests).
    #[cfg(test)]
    pub fn from_vec(v: Vec<u32>) -> Self {
        let mut c = Self::zeroed(v.len());
        for (i, &x) in v.iter().enumerate() {
            c.set(i, x);
        }
        c
    }

    /// Allocate `len` u32 slots, zero-initialized, across power-of-two chunks.
    pub fn zeroed(len: usize) -> Self {
        let nchunks = len.div_ceil(CHUNK_LEN);
        let mut chunks = Vec::with_capacity(nchunks);
        let mut remaining = len;
        for _ in 0..nchunks {
            let this = remaining.min(CHUNK_LEN);
            chunks.push(vec![0u32; this]);
            remaining -= this;
        }
        ChunkU32 {
            chunks,
            total_len: len,
        }
    }

    /// Total number of allocated u32 slots.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.total_len
    }

    /// Store `val` at `idx` (shift/mask chunk lookup; hot scatter-fill path).
    ///
    /// # Panics
    /// Panics with a descriptive message if `idx >= self.len()`.
    #[inline(always)]
    pub fn set(&mut self, idx: usize, val: u32) {
        if idx >= self.total_len {
            self.oob_panic("set", idx);
        }
        let c = idx >> CHUNK_LOG;
        let o = idx & CHUNK_MASK;
        self.chunks[c][o] = val;
    }

    /// Store `val` at `idx`, returning `false` (without panicking) when
    /// `idx` is out of bounds.  Callers that deal with potentially corrupt
    /// heap dumps should prefer this over [`set`] so they can emit a
    /// warning and continue instead of aborting.
    #[inline(always)]
    pub fn try_set(&mut self, idx: usize, val: u32) -> bool {
        if idx >= self.total_len {
            return false;
        }
        let c = idx >> CHUNK_LOG;
        let o = idx & CHUNK_MASK;
        self.chunks[c][o] = val;
        true
    }

    /// Get the value at `idx`.
    ///
    /// # Panics
    /// Panics with a descriptive message if `idx >= self.len()`.
    #[inline(always)]
    pub fn get(&self, idx: usize) -> u32 {
        if idx >= self.total_len {
            self.oob_panic("get", idx);
        }
        let c = idx >> CHUNK_LOG;
        let o = idx & CHUNK_MASK;
        self.chunks[c][o]
    }

    #[cold]
    #[inline(never)]
    fn oob_panic(&self, op: &str, idx: usize) -> ! {
        panic!(
            "ChunkU32::{op}: index {idx} out of bounds \
             (total_len = {total}, chunks = {nc}, chunk_size = {cs}). \
             This usually indicates a corrupt or truncated HPROF file \
             where the edge count in pass-2b exceeds the count from \
             pass-2a.",
            op = op,
            idx = idx,
            total = self.total_len,
            nc = self.chunks.len(),
            cs = CHUNK_LEN,
        );
    }

    /// Free every chunk whose slots are entirely below `boundary` (exclusive).
    /// Idempotent: already-freed chunks stay empty. Call as the Phase-4 read
    /// cursor advances so consumed backing memory is returned promptly.
    /// Uses MADV_FREE (after drop) to hint the OS to reclaim pages.
    pub fn free_below(&mut self, boundary: usize) {
        let last_chunk = boundary >> CHUNK_LOG; // chunks strictly before this are fully consumed
        for c in 0..last_chunk {
            if !self.chunks[c].is_empty() {
                #[cfg(target_os = "linux")]
                let (ptr, len) = {
                    let chunk = &self.chunks[c];
                    (
                        chunk.as_ptr() as *mut libc::c_void,
                        chunk.len() * std::mem::size_of::<u32>(),
                    )
                };
                self.chunks[c] = Vec::new();
                // MADV_FREE after drop: pages are now in glibc's free-list;
                // the hint tells the kernel it can reclaim them under pressure
                // without corrupting glibc's bookkeeping (unlike MADV_DONTNEED
                // which zero-fills immediately and can corrupt free-list metadata).
                #[cfg(target_os = "linux")]
                unsafe {
                    libc::madvise(ptr, len, 8 /* MADV_FREE */);
                }
            }
        }
    }

    /// Copy the slots [start, end) into `out` (cleared first). The range may
    /// straddle a chunk boundary; both source chunks must still be live.
    pub fn copy_range(&self, start: usize, end: usize, out: &mut Vec<u32>) {
        out.clear();
        let mut i = start;
        while i < end {
            let c = i >> CHUNK_LOG;
            let o = i & CHUNK_MASK;
            let chunk = &self.chunks[c];
            let take = (CHUNK_LEN - o).min(end - i);
            out.extend_from_slice(&chunk[o..o + take]);
            i += take;
        }
    }

    /// Return a direct slice for `[start, end)` when the range lies entirely
    /// within a single chunk. Returns `None` when the range straddles a boundary
    /// (caller must fall back to `get` or `copy_range`). Zero-cost for the
    /// common case where a node's adjacency list fits inside one 256 MB chunk.
    #[inline(always)]
    pub fn range_slice(&self, start: usize, end: usize) -> Option<&[u32]> {
        if start >= end {
            return Some(&[]);
        }
        let c0 = start >> CHUNK_LOG;
        let c1 = (end - 1) >> CHUNK_LOG;
        if c0 == c1 {
            let o0 = start & CHUNK_MASK;
            let o1 = end & CHUNK_MASK;
            // end is exclusive; if end falls exactly on a chunk boundary, o1==0
            // which means the slice ends at the chunk's last element.
            let end_off = if o1 == 0 { CHUNK_LEN } else { o1 };
            Some(&self.chunks[c0][o0..end_off])
        } else {
            None
        }
    }
}
