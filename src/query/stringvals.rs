//! Query-gated `java.lang.String` decode side table.
//!
//! When at least one query requests `toString(s)`, the pass2 scan captures
//! `(dense_idx → (backing_array_addr, coder))` into a `StringCapture` table.
//! After the scan, one `scan_prim_arrays` pass decodes each distinct backing
//! array and builds the final `HashMap<u32, String>` (dense index → text).
//! The production path is **entirely query-gated**: a non-toString run never
//! allocates or populates any of these structures.

use std::collections::{HashMap, HashSet};

/// Cap on the number of String instances captured during the scan. **Unlimited by
/// default**; a finite cap is opt-in via `--string-values-cap N` (or
/// `HPROF_STRING_VALUES_CAP`) to bound RSS on dumps with tens of millions of
/// Strings (a captured String costs ~25 bytes, plus its decoded text while
/// decoding). Once a cap is hit, further captures are dropped and `truncated` is
/// set; the second capture pass then recovers the Strings a query's paths point at.
static STRING_VALUES_CAP: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);

/// Current String-capture cap (`usize::MAX` = unlimited).
pub fn string_values_cap() -> usize {
    STRING_VALUES_CAP.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the String-capture cap (`usize::MAX` = unlimited).
pub fn set_string_values_cap(n: usize) {
    STRING_VALUES_CAP.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// True when `name` (slash or dot form) is exactly `java.lang.String`. Capturing
/// by field shape alone (`value` reference + optional `coder`) also matched
/// `StringBuilder`, `AtomicReference` and friends, which wasted the capture budget
/// and, for a shared backing array, could decode it with the wrong coder.
pub fn is_string_class_name(name: &str) -> bool {
    name == "java/lang/String" || name == "java.lang.String"
}

/// Second capture pass used when the scan-time capture overflowed
/// [`STRING_VALUES_CAP`] (any real dump has millions of Strings, and the holder's
/// own fields come late in the heap): re-scan the instances and capture only the
/// Strings in `wanted` (dense indices that a RefWalk edge points at). `wanted` is
/// itself bounded by the RefWalk edge cap, so this capture never overflows.
pub fn capture_wanted<R, O>(
    resolver: &R,
    open: O,
    id_size: u8,
    wanted: &HashSet<u32>,
) -> std::io::Result<StringCapture>
where
    R: crate::query::execute::ClassResolver,
    O: Fn() -> std::io::Result<crate::reader::HprofReader>,
{
    use crate::types::HprofType;
    let mut capture = StringCapture::new(usize::MAX);
    let mut offs: HashMap<u64, Option<(usize, Option<usize>)>> = HashMap::new();
    let width = resolver.ref_width();
    crate::pass2::scan_all_instances(open, id_size, |obj_addr, class_id, blob| {
        let o = *offs.entry(class_id).or_insert_with(|| {
            if !resolver
                .class_name(class_id)
                .is_some_and(is_string_class_name)
            {
                return None;
            }
            let value_off = match resolver.field(class_id, "value") {
                Some((off, HprofType::Object)) => off as usize,
                _ => return None,
            };
            let coder_off = resolver
                .field(class_id, "coder")
                .filter(|&(_, ty)| ty == HprofType::Byte)
                .map(|(off, _)| off as usize);
            Some((value_off, coder_off))
        });
        let Some((value_off, coder_off)) = o else {
            return;
        };
        let Some(idx) = resolver.index_of_addr(obj_addr) else {
            return;
        };
        if value_off + width > blob.len() {
            return;
        }
        let arr_addr = blob[value_off..value_off + width]
            .iter()
            .fold(0u64, |a, &b| (a << 8) | b as u64);
        // Wanted when the String itself is a RefWalk target (`toString(h.name)`)
        // or when its backing array is (`toString(h.name.value)`).
        let arr_wanted = arr_addr != 0
            && resolver
                .index_of_addr(arr_addr)
                .is_some_and(|a| wanted.contains(&(a as u32)));
        if !wanted.contains(&(idx as u32)) && !arr_wanted {
            return;
        }
        if arr_addr == 0 {
            capture.insert_empty(idx as u32);
            return;
        }
        let coder = match coder_off {
            Some(co) if co < blob.len() => blob[co],
            _ => crate::pass2::CODER_CHAR_ARRAY,
        };
        capture.insert(idx as u32, arr_addr, coder);
    })?;
    Ok(capture)
}

/// Scan-time capture: maps `dense_idx -> (backing_array_addr, coder)`.
/// Armed only when at least one query has `needs.string_values`.
///
/// Stored as three parallel vectors (13 bytes per String, no hash-table
/// overhead): a dump has tens to hundreds of millions of Strings and the scan
/// sees every one of them before the query's own paths are known. Entries are
/// pushed in scan order; each dense index is visited at most once.
pub struct StringCapture {
    idx: Vec<u32>,
    arr: Vec<u64>,
    coder: Vec<u8>,
    /// dense_idx values that are empty strings (arr_addr == 0 in the heap)
    empty: HashSet<u32>,
    cap: usize,
    pub truncated: bool,
}

impl StringCapture {
    pub fn new(cap: usize) -> Self {
        Self {
            idx: Vec::new(),
            arr: Vec::new(),
            coder: Vec::new(),
            empty: HashSet::new(),
            cap,
            truncated: false,
        }
    }

    /// Pre-size the vectors (e.g. from the dump's String instance count) so the
    /// scan never pays a doubling reallocation of hundreds of megabytes.
    pub fn reserve(&mut self, additional: usize) {
        let n = additional.min(self.cap.saturating_sub(self.idx.len()));
        self.idx.reserve_exact(n);
        self.arr.reserve_exact(n);
        self.coder.reserve_exact(n);
    }

    /// Record the backing array address and coder for a String instance.
    /// Re-inserting the entry pushed last overwrites it (the scan visits each
    /// dense index once, so older entries are never revisited).
    pub fn insert(&mut self, dense_idx: u32, arr_addr: u64, coder: u8) {
        if self.idx.last() == Some(&dense_idx) {
            let last = self.idx.len() - 1;
            self.arr[last] = arr_addr;
            self.coder[last] = coder;
            return;
        }
        if self.idx.len() >= self.cap {
            self.truncated = true;
            return;
        }
        self.idx.push(dense_idx);
        self.arr.push(arr_addr);
        self.coder.push(coder);
    }

    /// Record a String with a null backing array (Java `""`) as an empty string.
    pub fn insert_empty(&mut self, dense_idx: u32) {
        self.empty.insert(dense_idx);
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.idx.is_empty() && self.empty.is_empty()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.idx.len() + self.empty.len()
    }

    /// Every captured `(string dense idx, backing array addr)`.
    pub fn entries(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.idx.iter().copied().zip(self.arr.iter().copied())
    }

    /// Decode all captured String instances using one `scan_prim_arrays` pass.
    /// Returns `(dense_idx -> String)` map. After this call `self` is consumed.
    pub fn decode_all<O>(self, open: O, id_size: u8) -> std::io::Result<HashMap<u32, String>>
    where
        O: Fn() -> std::io::Result<crate::reader::HprofReader>,
    {
        self.decode_all_with(open, id_size, |_| None)
    }

    /// Like [`decode_all`](Self::decode_all), but additionally maps each String's
    /// backing `byte[]`/`char[]` (dense index via `index_of_addr`) to the same
    /// decoded text, so `toString(x.value)` — the array a path walks to — renders
    /// the characters (MAT behaviour) instead of `byte[] @ 0x...`. A String whose
    /// array is shared keeps the first decode (arrays are only ever claimed by
    /// Strings, and every sharer has the same coder in practice).
    pub fn decode_all_with<O, F>(
        self,
        open: O,
        id_size: u8,
        index_of_addr: F,
    ) -> std::io::Result<HashMap<u32, String>>
    where
        O: Fn() -> std::io::Result<crate::reader::HprofReader>,
        F: Fn(u64) -> Option<u32>,
    {
        self.decode_filtered(open, id_size, |_, _| true, index_of_addr, None)
    }

    /// Decode only the captured Strings for which `keep(string_idx, array_addr)`
    /// holds. The query knows which Strings it reads (walk targets, carried
    /// seeds), so the text of every other String in the heap is never decoded or
    /// stored; the array pass also exits as soon as the kept arrays are found.
    pub(crate) fn decode_filtered<O, F, K>(
        self,
        open: O,
        id_size: u8,
        keep: K,
        index_of_addr: F,
        seek: Option<&crate::pass2::seekread::SeekCtx>,
    ) -> std::io::Result<HashMap<u32, String>>
    where
        O: Fn() -> std::io::Result<crate::reader::HprofReader>,
        F: Fn(u64) -> Option<u32>,
        K: Fn(u32, u64) -> bool,
    {
        // Pre-populate empty strings (Java "" — null backing array).
        let mut out = HashMap::with_capacity(self.empty.len());
        for dense_idx in self.empty {
            if keep(dense_idx, 0) {
                out.insert(dense_idx, String::new());
            }
        }

        // Kept entries, the wanted-array set and a reverse map: arr_addr -> coder.
        let mut kept: Vec<(u32, u64)> = Vec::new();
        let mut arr_coder: HashMap<u64, u8> = HashMap::new();
        for i in 0..self.idx.len() {
            let (d, a, c) = (self.idx[i], self.arr[i], self.coder[i]);
            if !keep(d, a) {
                continue;
            }
            kept.push((d, a));
            // STR-01: warn when two Strings share a backing array with conflicting coders.
            let existing = arr_coder.entry(a).or_insert(c);
            if *existing != c {
                eprintln!(
                    "stringvals: conflicting coders ({} vs {}) for backing array 0x{:x}; using first",
                    *existing, c, a
                );
            }
        }
        drop((self.idx, self.arr, self.coder));
        if kept.is_empty() {
            return Ok(out);
        }
        let wanted: HashSet<u64> = arr_coder.keys().copied().collect();

        // Few arrays and offsets available: read just those records.
        let mut arr_text: HashMap<u64, String> = HashMap::new();
        if let Some(sk) = seek.filter(|_| wanted.len() <= crate::pass2::seekread::SEEK_MAX_OBJECTS)
        {
            let mut bits = crate::query::run::Bitset::default();
            let mut known = true;
            for &a in &wanted {
                match index_of_addr(a) {
                    Some(i) => bits.set(i),
                    None => known = false,
                }
            }
            if known && let Some(offs) = sk.offsets_of(&|i| bits.get(i)) {
                let _ = sk.prim_arrays(&offs, |_, addr, bytes| {
                    if let Some(&coder) = arr_coder.get(&addr) {
                        arr_text.insert(addr, crate::pass2::decode_java_string(bytes, coder));
                    }
                });
            }
        }
        // One scan_prim_arrays pass decodes each array the seeks did not reach.
        if arr_text.len() < wanted.len() {
            let missing: HashSet<u64> = wanted
                .iter()
                .copied()
                .filter(|a| !arr_text.contains_key(a))
                .collect();
            crate::pass2::scan_prim_arrays(&open, id_size, &missing, |addr, bytes| {
                if let Some(&coder) = arr_coder.get(&addr) {
                    let s = crate::pass2::decode_java_string(bytes, coder);
                    arr_text.insert(addr, s);
                }
            })?;
        }

        // Join dense_idx → arr_addr → String.
        for (dense_idx, arr_addr) in kept {
            if let Some(s) = arr_text.get(&arr_addr) {
                if let Some(arr_idx) = index_of_addr(arr_addr) {
                    out.entry(arr_idx).or_insert_with(|| s.clone());
                }
                out.insert(dense_idx, s.clone());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ============================================================
    // StringCapture cap / truncation tests (mirrors RefWalkEdges
    // cap-test style in refwalk.rs): verify the 500,000 cap and
    // the `truncated` flag behave exactly as documented.
    // ============================================================

    /// Below-cap: inserting fewer entries than the cap leaves all
    /// entries in the map and `truncated` stays false.
    #[test]
    fn string_capture_below_cap_no_truncation() {
        let cap = 10;
        let mut sc = StringCapture::new(cap);
        for i in 0..cap {
            sc.insert(i as u32, i as u64 * 2, 0);
        }
        assert_eq!(sc.len(), cap, "all {cap} entries must be retained");
        assert!(!sc.truncated, "truncated must be false below cap");
    }

    /// Exactly at cap: inserting exactly `cap` entries fills the map
    /// without setting `truncated`.
    #[test]
    fn string_capture_at_cap_not_truncated() {
        let cap = 5;
        let mut sc = StringCapture::new(cap);
        for i in 0..cap {
            sc.insert(i as u32, i as u64, 1);
        }
        assert_eq!(sc.len(), cap);
        assert!(
            !sc.truncated,
            "truncated must not be true when exactly at cap"
        );
    }

    /// Past cap: once the cap is exceeded the `truncated` flag becomes
    /// true and the map does NOT grow beyond the cap.
    #[test]
    fn string_capture_past_cap_truncated_and_size_bounded() {
        let cap = 8;
        let mut sc = StringCapture::new(cap);
        // Insert cap+1 entries (one beyond the limit).
        for i in 0..=(cap as u32) {
            sc.insert(i, i as u64, 0);
        }
        assert!(
            sc.truncated,
            "truncated must be true after inserting past the cap"
        );
        assert_eq!(
            sc.len(),
            cap,
            "map must not grow beyond cap; got {}",
            sc.len()
        );
    }

    /// Inserting many entries (well past the cap) still caps the map
    /// at exactly `cap` and keeps `truncated == true`.
    #[test]
    fn string_capture_many_past_cap_stays_bounded() {
        let cap = 4;
        let mut sc = StringCapture::new(cap);
        for i in 0..(cap * 3) {
            sc.insert(i as u32, i as u64, 0);
        }
        assert!(sc.truncated, "truncated after many insertions");
        assert!(
            sc.len() <= cap,
            "len {} must not exceed cap {}",
            sc.len(),
            cap
        );
    }

    /// Updating an existing key (same dense_idx) does NOT count toward
    /// the cap check (the cap counts DISTINCT entries, not writes).
    #[test]
    fn string_capture_update_existing_key_does_not_count_twice() {
        let cap = 3;
        let mut sc = StringCapture::new(cap);
        sc.insert(0, 100, 0);
        sc.insert(1, 200, 0);
        // Overwrite the entry just pushed — this should NOT trigger truncation.
        sc.insert(1, 999, 1);
        assert!(
            !sc.truncated,
            "overwriting an existing key must not trigger truncation"
        );
        assert_eq!(sc.len(), 2, "still only 2 distinct keys");
    }

    /// Empty capture: `is_empty()` returns true and `truncated` is false.
    #[test]
    fn string_capture_empty_state() {
        let sc = StringCapture::new(string_values_cap());
        assert!(sc.is_empty());
        assert!(!sc.truncated);
        assert_eq!(sc.len(), 0);
    }

    /// Unlimited by default (a finite default silently dropped Strings in real
    /// dumps); a finite cap is strictly opt-in.
    #[test]
    fn string_values_cap_defaults_to_unlimited() {
        assert_eq!(string_values_cap(), usize::MAX);
    }
}
