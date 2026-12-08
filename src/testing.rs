//! Test-only fault injection. Not part of the public API.
//!
//! The analysis pipeline is single-threaded, so per-thread flags let an
//! in-process test exercise a failure path without affecting tests running
//! concurrently on other threads. Each flag is read once per analysis, outside
//! any hot loop.

use std::cell::Cell;

/// A deliberate pass-2a forward-degree miscount, applied just before the
/// forward CSR layout is built, to exercise the 2b mismatch repair.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwdCountFault {
    None,
    /// Under-count the highest-index node that has edges by one: the 2b fill
    /// writes one edge past the end of the forward array — the divergence
    /// seen on a production dump (`index out of bounds: the len is N but the
    /// index is N` in `chunkvec.rs`).
    UndercountLast,
    /// Move one count from the LOWEST-index node with edges to the highest:
    /// totals agree and no write is rejected (the low node's extra edge lands
    /// in its neighbour's slot, the high node ends one slot short), so only
    /// the per-node checksum can detect it (compensating error).
    ShiftFirstToLast,
}

thread_local! {
    static FWD_COUNT_FAULT: Cell<FwdCountFault> = const { Cell::new(FwdCountFault::None) };
}

#[doc(hidden)]
pub fn set_fwd_count_fault(f: FwdCountFault) {
    FWD_COUNT_FAULT.with(|c| c.set(f));
}

/// Apply the active fault (if any) to the 2a out-degree array.
pub(crate) fn apply_fwd_count_fault(out_degree: &mut [u32]) {
    let f = FWD_COUNT_FAULT.with(|c| c.get());
    if f == FwdCountFault::None {
        return;
    }
    let Some(last) = (0..out_degree.len()).rev().find(|&i| out_degree[i] > 0) else {
        return;
    };
    match f {
        FwdCountFault::None => {}
        FwdCountFault::UndercountLast => out_degree[last] -= 1,
        FwdCountFault::ShiftFirstToLast => {
            let first = (0..out_degree.len()).find(|&i| out_degree[i] > 0).unwrap();
            if first != last {
                out_degree[first] -= 1;
                out_degree[last] += 1;
            }
        }
    }
}

thread_local! {
    static FWD_REBUILDS: Cell<u64> = const { Cell::new(0) };
}

/// Number of forward-CSR mismatch repairs performed on this thread. Lets
/// property tests assert that a well-formed dump never needs one.
#[doc(hidden)]
pub fn fwd_rebuilds() -> u64 {
    FWD_REBUILDS.with(|c| c.get())
}

pub(crate) fn note_fwd_rebuild() {
    FWD_REBUILDS.with(|c| c.set(c.get() + 1));
}
