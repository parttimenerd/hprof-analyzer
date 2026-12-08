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
    /// Panics via the inner `Vec` bounds check if `idx >= self.len()`.
    #[inline(always)]
    pub fn set(&mut self, idx: usize, val: u32) {
        let c = idx >> CHUNK_LOG;
        let o = idx & CHUNK_MASK;
        self.chunks[c][o] = val;
    }

    /// Store `val` at `idx`, returning `false` (without panicking) when
    /// `idx` is out of bounds.  Callers that deal with potentially corrupt
    /// heap dumps should prefer this over [`set`] so they can skip the
    /// out-of-bounds write and continue instead of aborting.
    ///
    /// Uses a single branch (`idx >= total_len`) followed by an unchecked
    /// write so the happy path has exactly one comparison — no redundant
    /// Vec bounds check.
    #[inline(always)]
    pub fn try_set(&mut self, idx: usize, val: u32) -> bool {
        if idx >= self.total_len {
            return false;
        }
        let c = idx >> CHUNK_LOG;
        let o = idx & CHUNK_MASK;
        // SAFETY: `zeroed()` allocates chunks such that for every
        // `idx < total_len`, `c < chunks.len()` and `o < chunks[c].len()`.
        // The only mutation after construction is `free_below` which
        // replaces chunks with empty Vecs — but freed chunks are never
        // written to (the fill phase runs before any free).
        unsafe {
            *self.chunks.get_unchecked_mut(c).get_unchecked_mut(o) = val;
        }
        true
    }

    /// Get the value at `idx`.
    ///
    /// # Panics
    /// Panics via the inner `Vec` bounds check if `idx >= self.len()`.
    #[inline(always)]
    pub fn get(&self, idx: usize) -> u32 {
        let c = idx >> CHUNK_LOG;
        let o = idx & CHUNK_MASK;
        self.chunks[c][o]
    }

    /// Free every chunk whose slots are entirely below `boundary` (exclusive).
    /// Idempotent: already-freed chunks stay empty. Call as the Phase-4 read
    /// cursor advances so consumed backing memory is returned promptly.
    /// Uses MADV_FREE (after drop) to hint the OS to reclaim pages.
    pub fn free_below(&mut self, boundary: usize) {
        let last_chunk = (boundary >> CHUNK_LOG).min(self.chunks.len());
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
    /// Clamps `end` to `total_len` and stops early on freed chunks so this
    /// never panics, even with corrupt offset data.
    pub fn copy_range(&self, start: usize, end: usize, out: &mut Vec<u32>) {
        out.clear();
        let end = end.min(self.total_len);
        if start >= end {
            return;
        }
        let mut i = start;
        while i < end {
            let c = i >> CHUNK_LOG;
            if c >= self.chunks.len() {
                break;
            }
            let chunk = &self.chunks[c];
            if chunk.is_empty() {
                break; // freed chunk
            }
            let o = i & CHUNK_MASK;
            let take = (chunk.len() - o).min(end - i);
            out.extend_from_slice(&chunk[o..o + take]);
            i += take;
        }
    }

    /// Return a direct slice for `[start, end)` when the range lies entirely
    /// within a single live chunk. Returns `None` when the range straddles a
    /// boundary, exceeds `total_len`, or hits a freed chunk (caller must fall
    /// back to `copy_range`). Zero-cost for the common case where a node's
    /// adjacency list fits inside one 256 MB chunk.
    #[inline(always)]
    pub fn range_slice(&self, start: usize, end: usize) -> Option<&[u32]> {
        if start >= end {
            return Some(&[]);
        }
        if end > self.total_len {
            return None;
        }
        let c0 = start >> CHUNK_LOG;
        let c1 = (end - 1) >> CHUNK_LOG;
        if c0 != c1 {
            return None;
        }
        if c0 >= self.chunks.len() || self.chunks[c0].is_empty() {
            return None; // freed or corrupt
        }
        let o0 = start & CHUNK_MASK;
        let o1 = end & CHUNK_MASK;
        let end_off = if o1 == 0 { CHUNK_LEN } else { o1 };
        if end_off > self.chunks[c0].len() {
            return None;
        }
        Some(&self.chunks[c0][o0..end_off])
    }
}
