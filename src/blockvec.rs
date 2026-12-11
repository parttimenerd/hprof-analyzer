//! A `u32` array stored as independently compressed blocks, for large arrays
//! that a pass reads sequentially (e.g. the dominator stage's `parent_pre` /
//! `vertex`, read in descending pre-order during phase 1). Only the blocks a
//! [`BlockCursor`] is on are decoded, so the array never exists dense while it
//! is in this form.

use crate::cvec::{Codec, CompressedU32};

/// Values per block (256 KiB decoded).
const BLOCK: usize = 1 << 16;

/// Codec for the blocks: zstd-1 natively (fast), Deflate-1 elsewhere (WASM).
fn block_codec() -> Codec {
    #[cfg(feature = "native")]
    {
        Codec::Zstd1
    }
    #[cfg(not(feature = "native"))]
    {
        Codec::Deflate1
    }
}

pub struct BlockU32 {
    blocks: Vec<CompressedU32>,
    len: usize,
}

impl BlockU32 {
    pub fn from_slice(v: &[u32]) -> std::io::Result<Self> {
        let codec = block_codec();
        let blocks = v
            .chunks(BLOCK)
            .map(|c| CompressedU32::compress(c, codec))
            .collect::<std::io::Result<_>>()?;
        Ok(Self {
            blocks,
            len: v.len(),
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The whole array, dense.
    pub fn to_vec(&self) -> std::io::Result<Vec<u32>> {
        let mut out = Vec::with_capacity(self.len);
        for b in &self.blocks {
            out.extend_from_slice(&b.restore()?);
        }
        Ok(out)
    }

    pub fn cursor(&self) -> BlockCursor<'_> {
        BlockCursor {
            bv: self,
            cur: (usize::MAX, Vec::new()),
            prev: (usize::MAX, Vec::new()),
        }
    }
}

/// Reads a [`BlockU32`] keeping the two most recently used blocks decoded:
/// cheap for sequential access in either direction, including a small
/// look-ahead into the neighbouring block.
pub struct BlockCursor<'a> {
    bv: &'a BlockU32,
    cur: (usize, Vec<u32>),
    prev: (usize, Vec<u32>),
}

impl BlockCursor<'_> {
    #[inline]
    pub fn get(&mut self, i: usize) -> u32 {
        let b = i / BLOCK;
        let o = i % BLOCK;
        if self.cur.0 == b {
            return self.cur.1[o];
        }
        if self.prev.0 == b {
            std::mem::swap(&mut self.cur, &mut self.prev);
            return self.cur.1[o];
        }
        // Decode block b into the slot not used most recently.
        let data = self.bv.blocks[b]
            .restore()
            .unwrap_or_else(|e| panic!("BlockU32 block {b} failed to decode: {e}"));
        self.prev = std::mem::replace(&mut self.cur, (b, data));
        self.cur.1[o]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_reads_in_both_directions() {
        let v: Vec<u32> = (0..(3 * BLOCK + 123) as u32)
            .map(|i| i.wrapping_mul(2_654_435_761))
            .collect();
        let b = BlockU32::from_slice(&v).unwrap();
        assert_eq!(b.len(), v.len());
        assert_eq!(b.to_vec().unwrap(), v);
        // Descending with a look-ahead 32 below, as dominator phase 1 reads.
        let mut c = b.cursor();
        for i in (1..v.len()).rev() {
            assert_eq!(c.get(i), v[i]);
            if i > 32 {
                assert_eq!(c.get(i - 32), v[i - 32]);
            }
        }
        let mut c = b.cursor();
        for (i, &x) in v.iter().enumerate() {
            assert_eq!(c.get(i), x);
        }
        assert!(
            BlockU32::from_slice(&[])
                .unwrap()
                .to_vec()
                .unwrap()
                .is_empty()
        );
    }
}
