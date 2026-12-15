/// Compact 1-bit-per-element set backed by `Vec<u64>` (n/64 words).
///
/// Replaces `Vec<bool>` for the hasSameClassAncestor flag: ~64 MB vs ~0.51 GB
/// at n=514M. `get`/`set` are branch-light bit ops; behaviour is identical to
/// the old `has_same[i]` bool reads/writes.
#[derive(Clone, Default, Debug)]
pub struct Bitset {
    words: Vec<u64>,
}

impl Bitset {
    pub fn with_len(n: usize) -> Self {
        Bitset {
            words: vec![0u64; n.div_ceil(64)],
        }
    }

    #[inline]
    pub fn set(&mut self, i: usize) {
        self.words[i >> 6] |= 1u64 << (i & 63);
    }

    /// Hint the CPU to load the word holding bit `i` (x86_64; no-op
    /// elsewhere). For random-access loops that know their next indices.
    #[inline(always)]
    pub fn prefetch(&self, i: usize) {
        #[cfg(target_arch = "x86_64")]
        if let Some(w) = self.words.get(i >> 6) {
            // SAFETY: prefetch is a hint; the pointer is in bounds.
            unsafe {
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(
                    w as *const u64 as *const i8,
                )
            };
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = i;
    }

    #[inline]
    pub fn get(&self, i: usize) -> bool {
        (self.words[i >> 6] >> (i & 63)) & 1 != 0
    }

    /// Like [`Self::get`], but `false` past the end (e.g. an empty bitset).
    pub fn contains(&self, i: usize) -> bool {
        self.words
            .get(i >> 6)
            .is_some_and(|w| (w >> (i & 63)) & 1 != 0)
    }
}
