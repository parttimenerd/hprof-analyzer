//! Pass 1: the first scan over the heap dump. It reads STRING/LOAD_CLASS/
//! STACK_FRAME/STACK_TRACE records and every heap-dump sub-record, building the
//! `id_map` and one entry per object across a set of parallel per-object arrays
//! (`class_ids`, `kind`, `elem_count`, and optionally `alloc_stack_serial`)
//! that stay 1:1 aligned by index. It also records class/thread metadata and
//! GC roots. This pass is on the peak-RSS-critical path and its output feeds
//! byte-exact parity tests, so it is written to keep large scratch arrays from
//! coexisting. Shallow sizes are NOT built here — pass2 Phase 0b recomputes
//! them with the authoritative MAT formula.

use std::{
    collections::HashMap,
    io::{self, ErrorKind},
};

use crate::{
    id_map::IdMap,
    pass2::sub_remaining,
    reader::{HEAP_DUMP_END_KIND, HprofReader},
    types::{HprofType, REDACTED_SENTINEL_PREFIX, heap, sentinel_id_value, tags},
};

/// A thread-local GC-root edge: `(threadSerial, frameNumber, localAddr)`.
/// `frameNumber` is the 0-based stack-frame index (topmost = 0) for
/// ROOT_JAVA_FRAME; `u32::MAX` means "no associated frame" (JNI local / native
/// stack / thread block).
pub type ThreadLocalRoot = (u32, u32, u64);

/// One HPROF STACK_FRAME (0x04) record. String ids resolve against `strings`;
/// `class_serial` resolves against `class_serial_to_addr` → `class_map`.
/// `line_number` uses the HPROF conventions (>0 = line; -1 unknown; -2 compiled
/// method; -3 native method) stored as the raw i32.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct StackFrame {
    pub method_name_id: u64,
    pub source_file_id: u64,
    pub class_serial: u32,
    pub line_number: i32,
}

/// Per-class metadata gathered from LOAD_CLASS + CLASS_DUMP records.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClassInfo {
    pub name_id: u64,
    pub super_id: u64,
    pub loader_id: u64,
    pub instance_size: u32,
    /// Instance fields in HPROF order (subclass fields first): (name_id, type)
    pub fields: Vec<(u64, HprofType)>,
    /// Number of static object fields (for class-object shallow size)
    pub static_obj_count: u32,
    /// Number of static primitive bytes (for class-object shallow size)
    pub static_prim_bytes: u32,
}

/// Target spacing of [`RecordChunk`] checkpoints, in dump bytes.
pub const RECORD_CHUNK_BYTES: u64 = 256 * 1024;

/// One entry of the sparse seek index over the heap-dump records: the
/// heap sub-records in `pos..end` (stream offsets; `pos` is a sub-record
/// boundary, `end` the next checkpoint or the end of the segment) and the
/// smallest / largest object address among them (`min_addr > max_addr` when
/// the chunk holds no objects). HPROF writes objects in long ascending
/// address runs, so the ranges are tight and a lookup of a few thousand
/// addresses touches a few thousand chunks instead of re-reading the dump.
/// About 32 bytes per 256 KiB of dump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordChunk {
    pub pos: u64,
    pub end: u64,
    pub min_addr: u64,
    pub max_addr: u64,
}

/// Result of pass 1: interned strings, class/thread metadata, the `id_map`, and
/// the parallel per-object arrays (all 1:1 by index) that pass 2 consumes.
pub struct Pass1 {
    /// Compressed dumps only: the thread-name / system-property follower,
    /// started here from the thread GC roots so pass 2a can capture objects
    /// stored before their referrer (see `pass2::meta::BlobFollower`).
    pub(crate) follower: Option<crate::pass2::meta::BlobFollower>,
    /// MAT export only (`capture_hprof_offsets`): each class's static fields
    /// as (name id, HPROF basic type, raw big-endian value bits).
    pub class_statics: HashMap<u64, Vec<(u64, u8, u64)>>,
    /// Name string id → name for every Object-typed static field of any class
    /// (bounded by the number of distinct static field names). Pass 2 frees
    /// `strings` before the forward fill but still needs these to name the
    /// static field that holds a leaking container.
    pub static_field_names: HashMap<u64, String>,
    /// String id → decoded UTF-8 (lossy) from STRING_IN_UTF8 records.
    pub strings: HashMap<u64, String>,
    /// Class-object address → per-class metadata.
    pub class_map: HashMap<u64, ClassInfo>,
    /// LOAD_CLASS serial → class-object address.
    pub class_serial_to_addr: HashMap<u32, u64>,
    /// Two-level map from object address to dense object index (unique, sorted).
    pub id_map: IdMap,
    /// Per-object class reference, u32-interned to halve this array (was
    /// Vec<u64> class addresses @514M = 4.1GB). For kind 0/1/3 it is an index
    /// into class_addr_table (the distinct class-object addresses); for kind 2
    /// (primitive array) it is the raw element type code (0-11).
    pub class_ids: Vec<u32>,
    /// Distinct class-object addresses; class_ids[i] indexes this for kind 0/1/3.
    pub class_addr_table: Vec<u64>,
    /// Per-object HPROF allocation stack-trace serial (u4), 1:1 with the other
    /// per-object parallel arrays. Only populated when `--alloc-sites` capture
    /// is on; otherwise left empty so the default path costs zero extra RSS.
    /// CLASS_DUMP object slots carry 0 (no per-object alloc serial). HotSpot
    /// writes 0 when allocation tracking is off.
    pub alloc_stack_serial: Vec<u32>,
    /// Per-object kind: 0=instance, 1=obj_array, 2=prim_array, 3=class_obj
    pub kind: Vec<u8>,
    /// Per-object raw element count (arrays only; 0 otherwise)
    pub elem_count: Vec<u32>,
    /// Addresses of direct GC roots (excludes thread-local synthetic edges).
    pub gc_root_addrs: Vec<u64>,
    /// Per-root GC-root sub-tag, 1:1 with `gc_root_addrs`.
    #[allow(dead_code)]
    pub gc_root_types: Vec<u8>,
    /// threadSerial → thread object address (from ROOT_THREAD_OBJ records)
    pub thread_serial_to_obj_id: HashMap<u32, u64>,
    /// Thread-local GC-root edges from JAVA_FRAME/JNI_LOCAL/NATIVE_STACK/THREAD_BLOCK.
    pub thread_local_pairs: Vec<ThreadLocalRoot>,
    /// STACK_FRAME (0x04) records, keyed by frame_id. Small (thousands), off
    /// the per-object RSS budget.
    pub stack_frames: HashMap<u64, StackFrame>,
    /// STACK_TRACE (0x05) records: stack_serial → ordered frame_ids (top frame
    /// first). Small (hundreds), off the per-object RSS budget.
    pub stack_traces: HashMap<u32, Vec<u64>>,
    /// STACK_TRACE (0x05): stack_serial → thread_serial (0 = no thread).
    pub stack_trace_thread: HashMap<u32, u32>,
    /// Object-id byte width from the HPROF header (typically 8).
    pub id_size: u8,
    /// HPROF format string from the header (e.g. "JAVA PROFILE 1.0.2").
    pub format: String,
    /// Total dump file size in bytes.
    pub file_size: u64,
    /// HPROF header base timestamp (millis since Unix epoch), 0 if absent.
    pub header_timestamp_ms: u64,
    /// True if any ROOT_STICKY_CLASS root was seen.
    pub has_sticky_class_roots: bool,
    // Validation counters
    /// INSTANCE_DUMP records seen.
    pub instance_count: u64,
    /// OBJ_ARRAY_DUMP records seen.
    pub obj_array_count: u64,
    /// PRIM_ARRAY_DUMP records seen.
    pub prim_array_count: u64,
    /// CLASS_DUMP records seen.
    pub class_dump_count: u64,
    /// STRING_IN_UTF8 (0x01) records seen.
    pub utf8_records: u64,
    /// LOAD_CLASS (0x02) records seen.
    pub load_class_records: u64,
    /// UNLOAD_CLASS (0x03) records seen (previously skipped/uncounted).
    pub unload_class_records: u64,
    /// STACK_FRAME (0x04) records seen.
    pub stack_frame_records: u64,
    /// STACK_TRACE (0x05) records seen.
    pub stack_trace_records: u64,
    /// HEAP_DUMP + HEAP_DUMP_SEGMENT (0x0c/0x1c) top-level records seen.
    pub heap_dump_segments: u64,
    /// Per-GC-root-tag counts, keyed by the HPROF root sub-tag byte. Covers
    /// every root sub-record encountered, including the thread-local ones
    /// (ROOT_JNI_LOCAL/JAVA_FRAME/NATIVE_STACK/THREAD_BLOCK) that become
    /// synthetic edges rather than direct GC roots.
    pub gc_root_tag_counts: std::collections::HashMap<u8, u64>,
    /// Per-object byte offset of the object's record in the HPROF file
    /// (decompressed stream position), in the same dense-id order as `id_map`.
    /// Used to emit the MAT `o2hprof` index. Empty when MAT emission is off.
    pub hprof_offsets: Vec<u64>,
    /// Sparse seek index over the heap records, in file order (see
    /// [`RecordChunk`]). Positions are decompressed-stream offsets, so only
    /// usable for random access on uncompressed inputs.
    pub record_chunks: Vec<RecordChunk>,
    /// True if the input gzip stream was truncated (detected by `LenientGzDecoder`).
    #[allow(dead_code)]
    pub truncated_input: bool,
    /// True if the dump was produced by `hprof-analyzer redact` (tag 0xDE marker present).
    pub redacted: bool,
}

impl Pass1 {
    /// Runs pass 1 over the dump at `path`. Always records each object's
    /// allocation stack-trace serial (for the always-on alloc-sites report);
    /// serials are 0 unless the JVM ran with allocation tracking enabled.
    pub fn run(
        source: &crate::source::HprofSource,
        capture_hprof_offsets: bool,
    ) -> io::Result<Self> {
        let file_size = source.len()?;
        let mut r = source.open()?;
        let id_size = r.id_size;
        // Plain dumps seek to the lookup targets through the record-chunk
        // index instead, so they skip the follower here.
        let mut follower = (!source.is_plain().unwrap_or(true))
            .then(|| crate::pass2::meta::BlobFollower::empty(id_size));
        let mut follow_buf: Vec<u8> = Vec::new();
        let mut class_statics: HashMap<u64, Vec<(u64, u8, u64)>> = HashMap::new();
        let mut static_field_names: HashMap<u64, String> = HashMap::new();
        let format = r.format.clone();
        // Header base timestamp (u8 millis-since-epoch after id_size), read by
        // HprofReader::open. This is the dump creation time (not the per-record
        // microsecond delta at `_timestamp` below).
        let header_timestamp_ms = r.timestamp_ms;

        let mut strings: HashMap<u64, String> = HashMap::default();
        let mut class_map: HashMap<u64, ClassInfo> = HashMap::new();
        let mut class_serial_to_addr: HashMap<u32, u64> = HashMap::default();
        let mut tmp_addrs: Vec<u64> = Vec::new();
        let mut tmp_class_ids: Vec<u32> = Vec::new();
        // Intern class addresses to u32 during scan (heaps have < 4G classes;
        // this dump ~133K). kind 2 stores the raw type code instead.
        // kind (2 bits, values 0-3) is packed into bits 30-31 of tmp_class_ids
        // to eliminate a separate 512 MB Vec<u8> from the sort-peak window.
        // CLASS_MASK strips those bits when accessing the class index or type code.
        let mut class_addr_table: Vec<u64> = Vec::new();
        let mut class_addr_to_idx: HashMap<u64, u32> = HashMap::default();
        let mut tmp_elem_count: Vec<u32> = Vec::new();
        // Per-object alloc stack-trace serial. Only grown when capturing; stays
        // empty (zero RSS) on the default path.
        let mut tmp_alloc_serial: Vec<u32> = Vec::new();
        // Per-object hprof file offsets. Only grown when MAT emission is requested;
        // stays empty (zero RSS) on the default analyze path.
        let mut tmp_hprof_offsets: Vec<u64> = Vec::new();
        // Record-chunk checkpoints: (pos, segment end, first object index).
        let mut chunk_marks: Vec<(u64, u64, u64)> = Vec::new();
        let mut next_chunk_mark: u64 = 0;
        let mut gc_root_addrs: Vec<u64> = Vec::new();
        let mut gc_root_types: Vec<u8> = Vec::new();
        let mut thread_serial_to_obj_id: HashMap<u32, u64> = HashMap::default();
        let mut thread_local_pairs: Vec<ThreadLocalRoot> = Vec::new();
        let mut stack_frames: HashMap<u64, StackFrame> = HashMap::default();
        let mut stack_traces: HashMap<u32, Vec<u64>> = HashMap::new();
        let mut stack_trace_thread: HashMap<u32, u32> = HashMap::default();
        let mut has_sticky_class_roots = false;
        let mut instance_count = 0u64;
        let mut obj_array_count = 0u64;
        let mut prim_array_count = 0u64;
        let mut class_dump_count = 0u64;
        let mut utf8_records = 0u64;
        let mut load_class_records = 0u64;
        let mut unload_class_records = 0u64;
        let mut plain_truncated = false;
        let mut plain_redacted = false;
        let mut stack_frame_records = 0u64;
        let mut stack_trace_records = 0u64;
        let mut heap_dump_segments = 0u64;
        let mut gc_root_tag_counts: std::collections::HashMap<u8, u64> =
            std::collections::HashMap::new();
        // D1: a well-formed HPROF always ends with a HEAP_DUMP_END (0x2C) record.
        // `next_record()` treats a mid-header EOF as a CLEAN end of stream (it
        // must, for truncated gzip), so a file cut exactly at a record boundary
        // would otherwise look complete. Track whether the terminator was seen;
        // a clean-EOF exit without it means the dump was truncated.
        let mut saw_heap_dump_end = false;

        loop {
            let (tag, length) = match r.next_record()? {
                None => break,
                Some(h) => h,
            };
            // Wrap in a closure so that `?` inside each arm returns
            // Err to `result` rather than to Pass1::run directly.
            let result: io::Result<()> = (|| match tag {
                tags::STRING_IN_UTF8 => {
                    utf8_records += 1;
                    let str_id = r.id()?;
                    // Body = id(8) + UTF-8 bytes. A truncated/corrupt record with
                    // `length < id_size` would underflow the subtraction to a
                    // near-u64::MAX byte count, triggering a ~16 EiB allocation in
                    // `read_bytes` (abort/OOM). Reject it as malformed instead.
                    let payload_len = length.checked_sub(id_size as u64).ok_or_else(|| {
                        io::Error::new(
                            ErrorKind::InvalidData,
                            "STRING_IN_UTF8 record length shorter than id size",
                        )
                    })?;
                    let bytes = r.read_bytes(payload_len as usize)?;
                    // Redaction sentinel (appended after HPROF_HEAP_DUMP_END by
                    // the redactor; for single-0x0C dumps the trailing scan
                    // never runs, so detect it here too). Check both prefix AND
                    // the reserved sentinel ID to avoid falsely flagging app
                    // strings that coincidentally start with the prefix.
                    if bytes.as_slice().starts_with(REDACTED_SENTINEL_PREFIX)
                        && str_id == sentinel_id_value(id_size)
                    {
                        plain_redacted = true;
                    }
                    strings.insert(str_id, String::from_utf8_lossy(&bytes).into_owned());
                    Ok(())
                }
                tags::LOAD_CLASS => {
                    load_class_records += 1;
                    // serial(4) + class_addr(id) + stack_serial(4) + name_id(id)
                    let serial = r.u4()?;
                    let class_addr = r.id()?;
                    let _stack_serial = r.u4()?;
                    let name_id = r.id()?;
                    class_serial_to_addr.insert(serial, class_addr);
                    class_map.entry(class_addr).or_default().name_id = name_id;
                    // Skip any extra bytes a future format version may add.
                    let fixed = 8u64 + 2 * id_size as u64;
                    if length > fixed {
                        r.skip(length - fixed)?;
                    }
                    Ok(())
                }
                tags::STACK_FRAME => {
                    stack_frame_records += 1;
                    // frame_id(id) + method_name_id(id) + method_sig_id(id)
                    // + source_file_id(id) + class_serial(u4) + line_number(u4)
                    let frame_id = r.id()?;
                    let method_name_id = r.id()?;
                    let _method_sig_id = r.id()?;
                    let source_file_id = r.id()?;
                    let class_serial = r.u4()?;
                    let line_number = r.u4()? as i32;
                    stack_frames.insert(
                        frame_id,
                        StackFrame {
                            method_name_id,
                            source_file_id,
                            class_serial,
                            line_number,
                        },
                    );
                    // Skip any extra bytes a future format version may add.
                    let fixed = 8u64 + 4 * id_size as u64;
                    if length > fixed {
                        r.skip(length - fixed)?;
                    }
                    Ok(())
                }
                tags::STACK_TRACE => {
                    stack_trace_records += 1;
                    // serial(u4) + thread_serial(u4) + num_frames(u4)
                    // + frame_id[num_frames](id)
                    let stack_serial = r.u4()?;
                    let thread_serial = r.u4()?;
                    let num_frames = r.u4()?;
                    // Sane cap: STACK_TRACE records in real dumps have at most
                    // a few thousand frames; a corrupt u32::MAX would OOM.
                    let actual = num_frames as usize;
                    let capped = actual.min(65_536);
                    let mut frames = Vec::with_capacity(capped);
                    for _ in 0..capped {
                        frames.push(r.id()?);
                    }
                    // Skip frames beyond the OOM cap, then skip any trailing
                    // bytes beyond num_frames * id_size (future-format safety).
                    let frames_read = capped as u64 * id_size as u64;
                    let total_frames_bytes = (actual as u64).saturating_mul(id_size as u64);
                    if total_frames_bytes > frames_read {
                        r.skip(total_frames_bytes - frames_read)?;
                    }
                    let fixed = 12u64 + total_frames_bytes;
                    if length > fixed {
                        r.skip(length - fixed)?;
                    }
                    stack_traces.insert(stack_serial, frames);
                    stack_trace_thread.insert(stack_serial, thread_serial);
                    Ok(())
                }
                tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => {
                    heap_dump_segments += 1;
                    scan_heap_segment(
                        &mut r,
                        id_size,
                        length,
                        &mut class_map,
                        &mut tmp_addrs,
                        &mut tmp_class_ids,
                        &mut class_addr_table,
                        &mut class_addr_to_idx,
                        &mut tmp_elem_count,
                        &mut tmp_alloc_serial,
                        &mut tmp_hprof_offsets,
                        capture_hprof_offsets,
                        &mut chunk_marks,
                        &mut next_chunk_mark,
                        &mut gc_root_addrs,
                        &mut gc_root_types,
                        &mut thread_serial_to_obj_id,
                        &mut thread_local_pairs,
                        &mut has_sticky_class_roots,
                        &mut instance_count,
                        &mut obj_array_count,
                        &mut prim_array_count,
                        &mut class_dump_count,
                        &mut gc_root_tag_counts,
                        &strings,
                        &mut follower,
                        &mut follow_buf,
                        &mut class_statics,
                        &mut static_field_names,
                    )
                }
                tags::HEAP_DUMP_END => {
                    saw_heap_dump_end = true;
                    Err(io::Error::new(HEAP_DUMP_END_KIND, "heap_dump_end"))
                }
                tags::UNLOAD_CLASS => {
                    unload_class_records += 1;
                    r.skip(length)
                }
                tags::REDACTED_MARKER => {
                    plain_redacted = true;
                    r.skip(length)
                }
                _ => r.skip(length),
            })();
            match result {
                Ok(()) => {}
                Err(e) if e.kind() == HEAP_DUMP_END_KIND => {
                    // The redaction sentinel is appended AFTER the heap dump
                    // section (never inline in the record stream) as a
                    // standard STRING_IN_UTF8 record whose payload starts
                    // with `hprof-analyzer:redacted:v1:` (older versions
                    // wrote a custom tag-0xDE record instead). Keep scanning
                    // trailing records to EOF: every record is skipped
                    // except the sentinel / legacy marker, which set the
                    // `redacted` flag for the banner / check-redacted.
                    loop {
                        let (tag, length) = match r.next_record() {
                            Ok(None) => break,
                            Ok(Some(h)) => h,
                            Err(e2)
                                if e2.kind() == ErrorKind::UnexpectedEof
                                    || e2.kind() == ErrorKind::InvalidData =>
                            {
                                // Truncated trailing bytes — the heap dump
                                // section itself was complete, so leave
                                // `saw_heap_dump_end` as-is.
                                break;
                            }
                            Err(e2) => return Err(e2),
                        };
                        let consumed = match tag {
                            tags::REDACTED_MARKER => {
                                plain_redacted = true;
                                r.skip(length)
                            }
                            tags::STRING_IN_UTF8 => {
                                let ids = id_size as u64;
                                if length < ids {
                                    r.skip(length)
                                } else {
                                    let str_id = r.id()?;
                                    let payload_len = length - ids;
                                    if payload_len >= REDACTED_SENTINEL_PREFIX.len() as u64 {
                                        let head = r.read_bytes(REDACTED_SENTINEL_PREFIX.len())?;
                                        if head == REDACTED_SENTINEL_PREFIX
                                            && str_id == sentinel_id_value(id_size)
                                        {
                                            plain_redacted = true;
                                        }
                                        r.skip(payload_len - REDACTED_SENTINEL_PREFIX.len() as u64)
                                    } else {
                                        r.skip(payload_len)
                                    }
                                }
                            }
                            _ => r.skip(length),
                        };
                        if let Err(skip_err) = consumed {
                            if skip_err.kind() == ErrorKind::UnexpectedEof
                                || skip_err.kind() == ErrorKind::InvalidData
                            {
                                break;
                            }
                            return Err(skip_err);
                        }
                    }
                    break;
                }
                Err(e)
                    if e.kind() == ErrorKind::UnexpectedEof
                        || e.kind() == ErrorKind::InvalidData =>
                {
                    plain_truncated = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }

        crate::trace::probe("pass1: after scan loop (all tmp_* grown)");
        // Capture truncation flag before dropping the reader.
        // D1: the record loop has three exits — HEAP_DUMP_END (clean), a clean
        // `next_record() == None` EOF (lenient, also used by truncated gzip), or
        // a swallowed mid-record UnexpectedEof/InvalidData. Only the first is a
        // complete plain dump, so flag everything else that lacks the 0x2C
        // terminator as truncated. (Gzip corruption additionally sets
        // `r.is_truncated()` via LenientGzDecoder.)
        let truncated_input = r.is_truncated() || plain_truncated || !saw_heap_dump_end;
        if truncated_input {
            // A fresh file that ends early is most likely still being written.
            crate::source::check_truncated(source)?;
        }
        let redacted = plain_redacted;
        // Free the reader buffer and no-longer-needed intern map before the
        // sort to trim the working set as much as possible before allocating order.
        drop(r);
        drop(class_addr_to_idx);
        crate::trace::trim(); // return allocator free-list to OS before sort peak

        // Sort by address and deduplicate (same address may appear under
        // multiple roots). `order` is a u32 permutation (heaps hold < 4 G
        // objects, so u32 suffices). To keep `order` (2 GB @514M) off the
        // binding pass1 peak, we apply it IN PLACE to every parallel array so
        // the arrays themselves become address-sorted, then DROP `order`
        // before building the id_map offsets and deduping — so `order`,
        // `tmp_addrs`, and `id_map.offsets` never coexist (that 3-way overlap
        // was the ~14.9 GB peak).
        // Note: tmp_kind is eliminated — kind bits are packed into tmp_class_ids
        // upper 2 bits, saving ~512 MB during the sort window.
        let n = tmp_addrs.len();
        let record_chunks = finish_record_chunks(&chunk_marks, &tmp_addrs);
        drop(chunk_marks);
        // P1-05: sort-index range is u32; more than u32::MAX records wraps silently.
        if n > u32::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pass1: {n} records exceed u32::MAX; sort index would wrap"),
            ));
        }
        let mut order: Vec<u32> = (0..n as u32).collect();
        if std::env::var_os("HPROF_TIMING").is_some() {
            // How sorted the record order already is: number of ascending runs.
            let runs = 1 + tmp_addrs.windows(2).filter(|w| w[1] < w[0]).count();
            eprintln!("[timing] pass1 address order: n={n} ascending_runs={runs}");
        }
        crate::trace::probe("pass1: before order.sort_unstable_by_key");
        // Stable merge sort: HPROF writes objects in long ascending address
        // runs (74 K runs over 514 M objects on the 34 GB reference dump), and
        // it merges natural runs — O(n log runs) with sequential key reads,
        // instead of the unstable sort's partitioning with random ones. Needs
        // n/2 u32 of scratch, below this pass's peak. Equal addresses keep
        // record order.
        order.sort_by_key(|&i| tmp_addrs[i as usize]);
        crate::trace::probe("pass1: after order.sort_unstable_by_key");

        // Permute all four parallel arrays into address-sorted order in place
        // (no output allocation). `order` is consumed as scratch (top-bit
        // marker) and dropped immediately after — freeing 2 GB before the
        // dedup/offsets pass below.
        apply_permutation_in_place(&mut order, |x, y| {
            tmp_addrs.swap(x, y);
            tmp_class_ids.swap(x, y);
            tmp_elem_count.swap(x, y);
            // Only permute the alloc-serial array when it was actually captured
            // (1:1 with the others). Empty on the default path — leave untouched.
            if !tmp_alloc_serial.is_empty() {
                tmp_alloc_serial.swap(x, y);
            }
            if !tmp_hprof_offsets.is_empty() {
                tmp_hprof_offsets.swap(x, y);
            }
        });
        drop(order);
        crate::trace::probe("pass1: after drop(order) (arrays sorted in place)");

        // Sequential dedup+build over the now address-sorted arrays: feed each
        // distinct (strictly-ascending) address into the two-level id_map and
        // compact the payload arrays in place to the unique prefix [0, write).
        // No 4.1GB staging Vec, no separate gather passes.
        let mut id_map = IdMap::new();
        id_map.reserve_offsets(n);
        let mut prev_addr = u64::MAX;
        let mut write = 0usize;
        for rank in 0..n {
            let a = tmp_addrs[rank];
            if a != prev_addr {
                id_map.push_sorted_addr(a);
                if write != rank {
                    // Compact every parallel array by the SAME (write, rank)
                    // shift so all payloads stay 1:1 aligned by index.
                    tmp_class_ids[write] = tmp_class_ids[rank];
                    tmp_elem_count[write] = tmp_elem_count[rank];
                    if !tmp_alloc_serial.is_empty() {
                        tmp_alloc_serial[write] = tmp_alloc_serial[rank];
                    }
                    if !tmp_hprof_offsets.is_empty() {
                        tmp_hprof_offsets[write] = tmp_hprof_offsets[rank];
                    }
                }
                write += 1;
                prev_addr = a;
            }
        }
        crate::trace::probe("pass1: before id_map.finalize (tmp_addrs+payloads live, order freed)");
        id_map.finalize_sorted();
        crate::trace::probe("pass1: after id_map.finalize (offsets built)");
        let m = id_map.len();
        debug_assert_eq!(m, write, "id_map len must equal unique-address count");
        drop(tmp_addrs);
        crate::trace::probe("pass1: after drop(tmp_addrs)");

        // The payload arrays are already compacted (unique, address-sorted) in
        // their prefix [0, m); truncate and reuse them directly as outputs.
        tmp_class_ids.truncate(m);
        tmp_elem_count.truncate(m);
        // Only truncate the alloc-serial array when captured (else it is empty).
        if !tmp_alloc_serial.is_empty() {
            tmp_alloc_serial.truncate(m);
        }
        // Only truncate the hprof-offsets array when captured (else it is empty).
        if !tmp_hprof_offsets.is_empty() {
            tmp_hprof_offsets.truncate(m);
        }
        // Unpack kind (bits 30-31) from tmp_class_ids and strip to clean class index.
        // Done after dedup/truncate so the extraction is over the final m unique objects.
        const CLASS_MASK: u32 = 0x3FFF_FFFF;
        let mut kind: Vec<u8> = Vec::with_capacity(m);
        for c in &mut tmp_class_ids {
            kind.push((*c >> 30) as u8);
            *c &= CLASS_MASK;
        }
        let class_ids = tmp_class_ids;
        let elem_count = tmp_elem_count;
        let alloc_stack_serial = tmp_alloc_serial;

        // A corrupt dump can close a superclass cycle (e.g. a class whose
        // super_id is itself). Every super-chain walker assumes the chain ends
        // at super_id == 0; a cycle made them recurse until the stack
        // overflowed (abort) or spin forever. Break cycles once, here.
        break_superclass_cycles(&mut class_map);

        Ok(Pass1 {
            follower,
            class_statics,
            static_field_names,
            strings,
            class_map,
            class_serial_to_addr,
            id_map,
            class_ids,
            class_addr_table,
            alloc_stack_serial,
            kind,
            elem_count,
            gc_root_addrs,
            gc_root_types,
            thread_serial_to_obj_id,
            thread_local_pairs,
            stack_frames,
            stack_traces,
            stack_trace_thread,
            id_size,
            format,
            file_size,
            header_timestamp_ms,
            has_sticky_class_roots,
            instance_count,
            obj_array_count,
            prim_array_count,
            class_dump_count,
            utf8_records,
            load_class_records,
            unload_class_records,
            stack_frame_records,
            stack_trace_records,
            heap_dump_segments,
            gc_root_tag_counts,
            hprof_offsets: tmp_hprof_offsets,
            record_chunks,
            truncated_input,
            redacted,
        })
    }
}

/// Turns the checkpoints `(pos, segment end, first object index)` into
/// [`RecordChunk`]s: each chunk ends at the next checkpoint or its segment's
/// end, and spans the objects `first..next.first` of `addrs` (record order).
fn finish_record_chunks(marks: &[(u64, u64, u64)], addrs: &[u64]) -> Vec<RecordChunk> {
    let mut out = Vec::with_capacity(marks.len());
    for (k, &(pos, seg_end, first)) in marks.iter().enumerate() {
        let (end, last) = match marks.get(k + 1) {
            Some(&(next_pos, _, next_first)) => (next_pos.min(seg_end), next_first),
            None => (seg_end, addrs.len() as u64),
        };
        let objs = &addrs[first as usize..last as usize];
        let (mut min_addr, mut max_addr) = (u64::MAX, 0u64);
        for &a in objs {
            min_addr = min_addr.min(a);
            max_addr = max_addr.max(a);
        }
        out.push(RecordChunk {
            pos,
            end,
            min_addr,
            max_addr,
        });
    }
    out
}

/// Scans one HEAP_DUMP(_SEGMENT) body, appending one entry per object to the
/// parallel `tmp_*` arrays (kept 1:1 aligned) and collecting roots/threads.
#[allow(clippy::too_many_arguments)]
/// The follower only captures small objects (threads, Strings, property
/// entries and table): read a wanted record only if its declared length fits
/// the rest of the segment and is at most 1 MiB. A corrupt length on a wanted
/// address must not allocate gigabytes (a fuzzed object array claimed tens of
/// GB); skipped records are fetched by the normal lookup round if needed.
fn followable(len: u64, segment_remaining: u64) -> bool {
    len <= segment_remaining && len <= 1 << 20
}

fn scan_heap_segment(
    r: &mut HprofReader,
    id_size: u8,
    mut remaining: u64,
    class_map: &mut HashMap<u64, ClassInfo>,
    tmp_addrs: &mut Vec<u64>,
    tmp_class_ids: &mut Vec<u32>,
    class_addr_table: &mut Vec<u64>,
    class_addr_to_idx: &mut HashMap<u64, u32>,
    tmp_elem_count: &mut Vec<u32>,
    tmp_alloc_serial: &mut Vec<u32>,
    tmp_hprof_offsets: &mut Vec<u64>,
    capture_hprof_offsets: bool,
    chunk_marks: &mut Vec<(u64, u64, u64)>,
    next_chunk_mark: &mut u64,
    gc_root_addrs: &mut Vec<u64>,
    gc_root_types: &mut Vec<u8>,
    thread_serial_to_obj_id: &mut HashMap<u32, u64>,
    thread_local_pairs: &mut Vec<ThreadLocalRoot>,
    has_sticky_class_roots: &mut bool,
    instance_count: &mut u64,
    obj_array_count: &mut u64,
    prim_array_count: &mut u64,
    class_dump_count: &mut u64,
    gc_root_tag_counts: &mut HashMap<u8, u64>,
    strings: &HashMap<u64, String>,
    follower: &mut Option<crate::pass2::meta::BlobFollower>,
    follow_buf: &mut Vec<u8>,
    class_statics: &mut HashMap<u64, Vec<(u64, u8, u64)>>,
    static_field_names: &mut HashMap<u64, String>,
) -> io::Result<()> {
    let ids = id_size as u64;
    let seg_end = r.bytes_consumed() + remaining;
    let mut seg_start = true;

    while remaining > 0 {
        // Checkpoint for the record-chunk index: the first sub-record of every
        // segment, then one per RECORD_CHUNK_BYTES.
        let pos = r.bytes_consumed();
        if seg_start || pos >= *next_chunk_mark {
            chunk_marks.push((pos, seg_end, tmp_addrs.len() as u64));
            *next_chunk_mark = pos + RECORD_CHUNK_BYTES;
            seg_start = false;
        }
        let sub_tag = r.u1()?;
        sub_remaining(&mut remaining, 1)?;

        match sub_tag {
            heap::ROOT_UNKNOWN | heap::ROOT_MONITOR_USED => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                gc_root_addrs.push(r.id()?);
                gc_root_types.push(sub_tag);
                sub_remaining(&mut remaining, ids)?;
            }
            heap::ROOT_SYSTEM_CLASS => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                gc_root_addrs.push(r.id()?);
                gc_root_types.push(sub_tag);
                *has_sticky_class_roots = true;
                sub_remaining(&mut remaining, ids)?;
            }
            heap::ROOT_JNI_GLOBAL => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                gc_root_addrs.push(r.id()?);
                gc_root_types.push(sub_tag);
                r.skip(ids)?; // JNI global ref id
                sub_remaining(&mut remaining, 2 * ids)?;
            }
            heap::ROOT_JNI_LOCAL | heap::ROOT_JAVA_FRAME | heap::ROOT_JNI_MONITOR => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                let local_id = r.id()?;
                let thread_serial = r.u4()?;
                let frame_number = r.u4()?;
                sub_remaining(&mut remaining, ids + 8)?;
                // NOT a direct GC root — synthetic edge from thread object (MAT parity)
                thread_local_pairs.push((thread_serial, frame_number, local_id));
            }
            heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                let local_id = r.id()?;
                let thread_serial = r.u4()?;
                sub_remaining(&mut remaining, ids + 4)?;
                // NOT a direct GC root — synthetic edge from thread object (MAT parity).
                // No stack-frame index in these records → sentinel u32::MAX.
                thread_local_pairs.push((thread_serial, u32::MAX, local_id));
            }
            heap::ROOT_STICKY_CLASS => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                gc_root_addrs.push(r.id()?);
                gc_root_types.push(sub_tag);
                *has_sticky_class_roots = true;
                sub_remaining(&mut remaining, ids)?;
            }
            heap::ROOT_THREAD_OBJ => {
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                let obj_id = r.id()?;
                let thread_serial = r.u4()?;
                r.skip(4)?; // stack_trace_serial
                sub_remaining(&mut remaining, ids + 8)?;
                gc_root_addrs.push(obj_id);
                gc_root_types.push(sub_tag);
                thread_serial_to_obj_id.insert(thread_serial, obj_id);
                if let Some(f) = follower.as_mut() {
                    f.want_thread(obj_id);
                }
            }
            heap::CLASS_DUMP => {
                // With a follower, also pick up System.props from java/lang/System's
                // statics so the property chain is followed from pass 1 on.
                let mut props_addr: Option<u64> = None;
                let props_out = follower.is_some().then_some(&mut props_addr);
                // MAT export: keep the static values for the .index class records.
                let mut statics: Vec<(u64, u8, u64)> = Vec::new();
                let statics_out = capture_hprof_offsets.then_some(&mut statics);
                let (class_addr, consumed) = read_class_dump(
                    r,
                    id_size,
                    class_map,
                    strings,
                    props_out,
                    statics_out,
                    static_field_names,
                )?;
                if let (Some(f), Some(p)) = (follower.as_mut(), props_addr) {
                    f.want_props(p);
                }
                if !statics.is_empty() {
                    class_statics.insert(class_addr, statics);
                }
                sub_remaining(&mut remaining, consumed)?;
                *class_dump_count += 1;
                // Class objects must be in id_map so GC roots referencing them resolve correctly
                // (hprof-analyzer: scanClassDumpA1 calls state.appendAddress(classId))
                tmp_addrs.push(class_addr);
                {
                    // Pre-check: reject before the closure so we can return Err.
                    if class_addr_table.len() >= (1usize << 30)
                        && !class_addr_to_idx.contains_key(&class_addr)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "pass1: class_addr_table exceeds 2^30 distinct classes; class index overflows kind bits",
                        ));
                    }
                    let idx = *class_addr_to_idx.entry(class_addr).or_insert_with(|| {
                        let n = class_addr_table.len();
                        class_addr_table.push(class_addr);
                        n as u32
                    });
                    tmp_class_ids.push(idx | (3u32 << 30)); // class-of-class resolved later in pass2
                }
                tmp_elem_count.push(0);
                // CLASS_DUMP has no per-object alloc serial; push 0 so the array
                // stays 1:1 with the object ordering.
                tmp_alloc_serial.push(0);
                // MAT sets o2hprof=0 for class objects (they are represented via
                // ClassImpl, not raw HPROF bytes). Match that convention.
                if capture_hprof_offsets {
                    tmp_hprof_offsets.push(0);
                }
            }
            heap::INSTANCE_DUMP => {
                let record_off = if capture_hprof_offsets {
                    r.bytes_consumed() - 1
                } else {
                    0
                };
                let addr = r.id()?;
                let stack_serial = r.u4()?; // stack_trace_serial(u4)
                tmp_alloc_serial.push(stack_serial);
                let class_id = r.id()?;
                let data_len = r.u4()? as u64;
                if let Some(f) = follower.as_mut() {
                    f.note_instance(addr, class_id, class_map, strings);
                }
                match follower
                    .as_mut()
                    .filter(|f| followable(data_len, remaining) && f.wants(addr))
                {
                    Some(f) => {
                        r.read_bytes_reuse(follow_buf, data_len as usize)?;
                        f.on_instance(addr, class_id, follow_buf, class_map, strings);
                    }
                    None => r.skip(data_len)?,
                }
                tmp_addrs.push(addr);
                {
                    if class_addr_table.len() >= (1usize << 30)
                        && !class_addr_to_idx.contains_key(&class_id)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "pass1: class_addr_table exceeds 2^30 distinct classes; class index overflows kind bits",
                        ));
                    }
                    let idx = *class_addr_to_idx.entry(class_id).or_insert_with(|| {
                        let n = class_addr_table.len();
                        class_addr_table.push(class_id);
                        n as u32
                    });
                    tmp_class_ids.push(idx); // kind=0, bits 30-31 = 0
                }
                tmp_elem_count.push(0);
                if capture_hprof_offsets {
                    tmp_hprof_offsets.push(record_off);
                }
                sub_remaining(&mut remaining, ids + 4 + ids + 4 + data_len)?;
                *instance_count += 1;
            }
            heap::OBJ_ARRAY_DUMP => {
                let record_off = if capture_hprof_offsets {
                    r.bytes_consumed() - 1
                } else {
                    0
                };
                // addr(id) + stack_serial(u4) + count(u4) + elem_class(id)
                // + count element ids.
                let addr = r.id()?;
                let stack_serial = r.u4()?; // stack_trace_serial
                tmp_alloc_serial.push(stack_serial);
                let count = r.u4()? as u64;
                let elem_class_id = r.id()?;
                let byte_len = count.saturating_mul(ids);
                match follower
                    .as_mut()
                    .filter(|f| followable(byte_len, remaining) && f.wants(addr))
                {
                    Some(f) => {
                        r.read_bytes_reuse(follow_buf, byte_len as usize)?;
                        f.on_obj_array(addr, follow_buf);
                    }
                    None => r.skip(byte_len)?,
                }
                tmp_addrs.push(addr);
                {
                    if class_addr_table.len() >= (1usize << 30)
                        && !class_addr_to_idx.contains_key(&elem_class_id)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "pass1: class_addr_table exceeds 2^30 distinct classes; class index overflows kind bits",
                        ));
                    }
                    let idx = *class_addr_to_idx.entry(elem_class_id).or_insert_with(|| {
                        let n = class_addr_table.len();
                        class_addr_table.push(elem_class_id);
                        n as u32
                    });
                    tmp_class_ids.push(idx | (1u32 << 30)); // kind=1 object array
                }
                tmp_elem_count.push(count as u32);
                if capture_hprof_offsets {
                    tmp_hprof_offsets.push(record_off);
                }
                sub_remaining(&mut remaining, ids + 4 + 4 + ids + byte_len)?;
                *obj_array_count += 1;
            }
            heap::PRIM_ARRAY_DUMP => {
                let record_off = if capture_hprof_offsets {
                    r.bytes_consumed() - 1
                } else {
                    0
                };
                // addr(id) + stack_serial(u4) + count(u4) + elem_type(u1)
                // + count*elem_size raw element bytes.
                let addr = r.id()?;
                let stack_serial = r.u4()?; // stack_trace_serial
                tmp_alloc_serial.push(stack_serial);
                let count = r.u4()? as u64;
                let elem_type_code = r.u1()?;
                let elem_size = HprofType::from_code(elem_type_code)
                    .map(|t| t.byte_size() as u64)
                    .unwrap_or(1);
                let byte_len = count.saturating_mul(elem_size);
                match follower
                    .as_mut()
                    .filter(|f| followable(byte_len, remaining) && f.wants_prim(addr))
                {
                    Some(f) => {
                        r.read_bytes_reuse(follow_buf, byte_len as usize)?;
                        f.on_prim_array(addr, follow_buf);
                    }
                    None => r.skip(byte_len)?,
                }
                tmp_addrs.push(addr);
                // kind 2 stores the raw element type code (0-11) in class_ids bits 0-29,
                // with kind=2 packed into bits 30-31.
                tmp_class_ids.push((2u32 << 30) | elem_type_code as u32);
                tmp_elem_count.push(count as u32);
                if capture_hprof_offsets {
                    tmp_hprof_offsets.push(record_off);
                }
                sub_remaining(&mut remaining, ids + 4 + 4 + 1 + byte_len)?;
                *prim_array_count += 1;
            }
            // Android ART roots: id-only wire format, treated as plain GC roots.
            heap::ROOT_INTERNED_STRING
            | heap::ROOT_DEBUGGER
            | heap::ROOT_VM_INTERNAL
            | heap::ROOT_FINALIZING
            | heap::ROOT_REFERENCE_CLEANUP => {
                // ROOT_REFERENCE_CLEANUP (Android ART obsolete)
                *gc_root_tag_counts.entry(sub_tag).or_insert(0) += 1;
                gc_root_addrs.push(r.id()?);
                gc_root_types.push(sub_tag);
                sub_remaining(&mut remaining, ids)?;
            }
            heap::PRIM_ARRAY_NODATA_DUMP => {
                // Android ART: header identical to PRIM_ARRAY_DUMP but no element bytes.
                let addr = r.id()?;
                let stack_serial = r.u4()?;
                tmp_alloc_serial.push(stack_serial);
                let count = r.u4()? as u64;
                let elem_type_code = r.u1()?;
                tmp_addrs.push(addr);
                tmp_class_ids.push((2u32 << 30) | elem_type_code as u32);
                tmp_elem_count.push(count as u32);
                if capture_hprof_offsets {
                    tmp_hprof_offsets.push(r.bytes_consumed() - 1 - (ids + 4 + 4 + 1));
                }
                sub_remaining(&mut remaining, ids + 4 + 4 + 1)?;
                *prim_array_count += 1;
            }
            heap::HEAP_DUMP_INFO => {
                // u4 heap_id + id heap_name_string_id. No object/class payload;
                // skip it so the sub-record stream stays aligned.
                r.skip(4 + ids)?;
                sub_remaining(&mut remaining, 4 + ids)?;
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unknown heap sub-tag: 0x{other:02x}, remaining={remaining}"),
                ));
            }
        }
    }
    Ok(())
}

/// Reads a CLASS_DUMP sub-record. Returns exact byte count consumed.
fn read_class_dump(
    r: &mut HprofReader,
    id_size: u8,
    class_map: &mut HashMap<u64, ClassInfo>,
    strings: &HashMap<u64, String>,
    mut props_out: Option<&mut Option<u64>>,
    mut statics_out: Option<&mut Vec<(u64, u8, u64)>>,
    static_field_names: &mut HashMap<u64, String>,
) -> io::Result<(u64, u64)> {
    // (class_addr, consumed)
    let ids = id_size as u64;
    let mut consumed: u64 = 0;

    let class_addr = r.id()?;
    consumed += ids;
    r.skip(4)?;
    consumed += 4; // stack_trace_serial
    let super_id = r.id()?;
    consumed += ids;
    let loader_id = r.id()?;
    consumed += ids;
    r.skip(ids)?;
    consumed += ids; // signers_id
    r.skip(ids)?;
    consumed += ids; // protection_domain_id
    r.skip(ids)?;
    consumed += ids; // reserved1
    r.skip(ids)?;
    consumed += ids; // reserved2
    let instance_size = r.u4()?;
    consumed += 4;

    // Constant pool entries
    let cp_count = r.u2()? as u64;
    consumed += 2;
    for _ in 0..cp_count {
        r.skip(2)?;
        consumed += 2; // cp index (u2)
        let cp_type = r.u1()?;
        consumed += 1;
        let vs = value_size(cp_type, id_size);
        r.skip(vs)?;
        consumed += vs;
    }

    // Static fields
    let static_count = r.u2()? as u64;
    consumed += 2;
    let mut static_obj_count = 0u32;
    let mut static_prim_bytes = 0u32;
    // java/lang/System's `props` (only when the caller asks for it).
    let want_props = props_out.is_some()
        && class_map
            .get(&class_addr)
            .and_then(|ci| strings.get(&ci.name_id))
            .is_some_and(|n| n == "java/lang/System");
    for _ in 0..static_count {
        let name_id = r.id()?;
        consumed += ids;
        let field_type = r.u1()?;
        consumed += 1;
        let vs = value_size(field_type, id_size);
        if want_props || statics_out.is_some() {
            // Read the value (big-endian, `vs` bytes) instead of skipping it.
            let mut v: u64 = 0;
            for _ in 0..vs {
                v = (v << 8) | r.u1()? as u64;
            }
            if want_props && field_type == 2 && strings.get(&name_id).is_some_and(|n| n == "props")
            {
                if let Some(out) = props_out.as_deref_mut() {
                    *out = Some(v);
                }
            }
            if let Some(out) = statics_out.as_deref_mut() {
                out.push((name_id, field_type, v));
            }
        } else {
            r.skip(vs)?;
        }
        consumed += vs;
        if field_type == 2 {
            static_obj_count += 1;
            if let Some(n) = strings.get(&name_id) {
                static_field_names
                    .entry(name_id)
                    .or_insert_with(|| n.clone());
            }
        } else {
            static_prim_bytes += vs as u32;
        }
    }

    // Instance fields
    let field_count = r.u2()? as u64;
    consumed += 2;
    let mut fields = Vec::with_capacity(field_count as usize);
    for _ in 0..field_count {
        let name_id = r.id()?;
        consumed += ids;
        let type_code = r.u1()?;
        consumed += 1;
        let htype = HprofType::from_code(type_code).unwrap_or(HprofType::Int);
        fields.push((name_id, htype));
    }

    let entry = class_map.entry(class_addr).or_default();
    entry.super_id = super_id;
    entry.loader_id = loader_id;
    entry.instance_size = instance_size;
    entry.fields = fields;
    entry.static_obj_count = static_obj_count;
    entry.static_prim_bytes = static_prim_bytes;

    Ok((class_addr, consumed))
}

/// Byte width of a static/constant-pool field value: object refs are `id_size`,
/// primitives their type width, unknown codes 0.
fn value_size(type_code: u8, id_size: u8) -> u64 {
    match HprofType::from_code(type_code) {
        Some(HprofType::Object) => id_size as u64,
        Some(t) => t.byte_size() as u64,
        // Unknown type code: skip 1 byte to ensure stream progress and avoid
        // reading the next record's header as a value on corrupt class dumps.
        None => 1,
    }
}

/// Apply the gather permutation `perm` in place: after the call, position `k`
/// holds the element that was originally at `perm[k]` (i.e. equivalent to
/// `out[k] = src[perm[k]]` but with no output allocation). `swap(a, b)` must
/// exchange element `a` with element `b` in every parallel array being
/// permuted. `perm` is consumed as scratch — its top bit (1<<31) is used as a
/// per-slot "placed" marker, so entries must be < 2^31 (heaps hold < 4G
/// objects). On return `perm` is left with all top bits set (caller drops it).
fn apply_permutation_in_place(perm: &mut [u32], mut swap: impl FnMut(usize, usize)) {
    const PLACED: u32 = 1 << 31;
    let n = perm.len();
    for start in 0..n {
        if perm[start] & PLACED != 0 {
            continue;
        }
        // Walk the cycle. `hole` is the slot currently waiting to receive its
        // final element; we pull from `src = perm[hole]` until we return to
        // `start`, marking each slot placed as we fix it.
        let mut hole = start;
        loop {
            let src = (perm[hole] & !PLACED) as usize;
            perm[hole] |= PLACED;
            if src == start {
                break;
            }
            swap(hole, src);
            hole = src;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ci(super_id: u64) -> ClassInfo {
        ClassInfo {
            super_id,
            ..Default::default()
        }
    }

    fn chain_terminates(m: &HashMap<u64, ClassInfo>, start: u64) -> bool {
        let mut cur = start;
        for _ in 0..=m.len() {
            match m.get(&cur) {
                None => return true,
                Some(c) if c.super_id == 0 => return true,
                Some(c) => cur = c.super_id,
            }
        }
        false
    }

    // Fuzz finding (tests/fuzz_graph.rs): a superclass cycle made
    // calculate_size_recursive overflow the stack (release: abort, exit 134).
    #[test]
    fn break_superclass_cycles_cuts_every_cycle_and_keeps_normal_chains() {
        let mut m: HashMap<u64, ClassInfo> = HashMap::new();
        m.insert(1, ci(0)); // root
        m.insert(2, ci(1)); // normal: 2 -> 1 -> root
        m.insert(3, ci(2)); // normal: 3 -> 2 -> 1
        m.insert(10, ci(10)); // self-cycle
        m.insert(20, ci(21)); // 3-cycle 20 -> 21 -> 22 -> 20
        m.insert(21, ci(22));
        m.insert(22, ci(20));
        m.insert(30, ci(20)); // tail entering the 3-cycle
        m.insert(40, ci(999)); // dangling super: already terminates
        assert_eq!(break_superclass_cycles(&mut m), 2);
        for &k in m.keys() {
            assert!(chain_terminates(&m, k), "chain from {k} must terminate");
        }
        // Normal and dangling chains are untouched.
        assert_eq!(m[&2].super_id, 1);
        assert_eq!(m[&3].super_id, 2);
        assert_eq!(m[&40].super_id, 999);
        // Exactly one link of the 3-cycle was cut; the tail still points in.
        assert_eq!(m[&30].super_id, 20);
        let cut = [20u64, 21, 22]
            .iter()
            .filter(|k| m[k].super_id == 0)
            .count();
        assert_eq!(cut, 1);
        // Idempotent.
        assert_eq!(break_superclass_cycles(&mut m), 0);
    }

    /// Naive gather reference: out[k] = src[perm[k]].
    fn gather<T: Copy>(src: &[T], perm: &[u32]) -> Vec<T> {
        perm.iter().map(|&p| src[p as usize]).collect()
    }

    #[test]
    fn apply_permutation_matches_gather_multicycle() {
        // A permutation with a 3-cycle (0->2->4->0), a 2-cycle (1<->3),
        // and a fixed point (5).
        let perm: [u32; 6] = [2, 3, 4, 1, 0, 5];
        let a: [u64; 6] = [10, 11, 12, 13, 14, 15];
        let b: [u32; 6] = [100, 101, 102, 103, 104, 105];
        let c: [u8; 6] = [0, 1, 2, 3, 4, 5];
        let want_a = gather(&a, &perm);
        let want_b = gather(&b, &perm);
        let want_c = gather(&c, &perm);

        let mut pa = a;
        let mut pb = b;
        let mut pc = c;
        let mut work = perm;
        apply_permutation_in_place(&mut work, |x, y| {
            pa.swap(x, y);
            pb.swap(x, y);
            pc.swap(x, y);
        });
        assert_eq!(pa.to_vec(), want_a, "u64 array");
        assert_eq!(pb.to_vec(), want_b, "u32 array");
        assert_eq!(pc.to_vec(), want_c, "u8 array");
    }

    #[test]
    fn apply_permutation_identity_and_reverse() {
        // Identity.
        let id: [u32; 4] = [0, 1, 2, 3];
        let a: [u64; 4] = [7, 8, 9, 10];
        let mut pa = a;
        let mut w = id;
        apply_permutation_in_place(&mut w, |x, y| pa.swap(x, y));
        assert_eq!(pa, a);

        // Full reverse (two 2-cycles): out[k]=src[3-k].
        let rev: [u32; 4] = [3, 2, 1, 0];
        let b: [u64; 4] = [7, 8, 9, 10];
        let want = gather(&b, &rev);
        let mut pb = b;
        let mut w2 = rev;
        apply_permutation_in_place(&mut w2, |x, y| pb.swap(x, y));
        assert_eq!(pb.to_vec(), want);
    }

    use proptest::prelude::*;

    // Generate a random permutation of [0, n) for a random n in [1, 255):
    // start from the identity and shuffle it. `prop_shuffle` requires the
    // `Strategy` trait (in the prelude).
    fn arb_permutation() -> impl Strategy<Value = Vec<u32>> {
        (1usize..256).prop_flat_map(|n| Just((0..n as u32).collect::<Vec<u32>>()).prop_shuffle())
    }

    proptest! {
        // Apply the in-place permutation across two independent payload arrays
        // in lockstep and assert each equals the naive gather out[k]=src[perm[k]].
        // Shrinking pins any direction/off-by-one bug to a minimal
        // counterexample. This is the correctness backbone for the pass1
        // order-elimination (silent swap-discipline bugs corrupt payloads and
        // break big-dump bit-exactness only at scale).
        #[test]
        fn apply_permutation_equals_gather(perm in arb_permutation()) {
            let n = perm.len();
            // Deterministic-from-index payloads so the check is self-contained.
            let a: Vec<u64> = (0..n as u64).map(|i| i.wrapping_mul(0x9E37_79B9)).collect();
            let b: Vec<u32> = (0..n as u32).map(|i| i.wrapping_mul(2_654_435_761)).collect();
            let want_a = gather(&a, &perm);
            let want_b = gather(&b, &perm);

            let mut pa = a;
            let mut pb = b;
            let mut work = perm.clone();
            apply_permutation_in_place(&mut work, |x, y| {
                pa.swap(x, y);
                pb.swap(x, y);
            });
            prop_assert_eq!(&pa, &want_a);
            prop_assert_eq!(&pb, &want_b);
            // Every slot must be marked placed exactly once (top bit set).
            for &w in &work {
                prop_assert_ne!(w & (1u32 << 31), 0);
            }
        }
    }

    /// Standalone mirror of the pass1 finalize flow (sort-by-address ->
    /// permute-in-place -> sequential dedup+compact), operating on two payload
    /// arrays. Returns (unique_sorted_addrs, compacted_payload_a,
    /// compacted_payload_b). This is exactly the mechanism in `Pass1::run`,
    /// extracted so it can be property-tested against a naive reference.
    fn finalize_flow(
        addrs: &[u64],
        pa_in: &[u64],
        pb_in: &[u32],
    ) -> (Vec<u64>, Vec<u64>, Vec<u32>) {
        let n = addrs.len();
        let mut a = addrs.to_vec();
        let mut pa = pa_in.to_vec();
        let mut pb = pb_in.to_vec();
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_unstable_by_key(|&i| a[i as usize]);
        apply_permutation_in_place(&mut order, |x, y| {
            a.swap(x, y);
            pa.swap(x, y);
            pb.swap(x, y);
        });
        drop(order);
        let mut out_addr = Vec::new();
        let mut prev = u64::MAX;
        let mut write = 0usize;
        for rank in 0..n {
            let addr = a[rank];
            if addr != prev {
                out_addr.push(addr);
                if write != rank {
                    pa[write] = pa[rank];
                    pb[write] = pb[rank];
                }
                write += 1;
                prev = addr;
            }
        }
        pa.truncate(write);
        pb.truncate(write);
        (out_addr, pa, pb)
    }

    proptest! {
        // Full finalize flow == naive reference. We use a BTreeMap keyed by
        // address so each distinct address carries ONE payload pair (matching
        // reality: an object address has a single payload). The reference is
        // the address-sorted map: keys are the unique sorted addrs, values are
        // the payloads. This pins the composite (sort+permute+dedup+compact)
        // that the big dump actually exercises, not just the raw permutation.
        #[test]
        fn finalize_flow_matches_btreemap_reference(
            pairs in proptest::collection::vec(
                (any::<u64>(), any::<u64>(), any::<u32>()),
                0..300,
            )
        ) {
            use std::collections::BTreeMap;
            // Deduplicate inputs by address so payloads are well-defined; keep
            // the LAST write per address for the input arrays (arbitrary — the
            // reference below reads the same map, so it stays consistent).
            let mut map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
            for &(addr, va, vb) in &pairs {
                map.insert(addr, (va, vb));
            }
            let addrs: Vec<u64> = map.keys().copied().collect();
            let pa: Vec<u64> = addrs.iter().map(|k| map[k].0).collect();
            let pb: Vec<u32> = addrs.iter().map(|k| map[k].1).collect();

            let (out_addr, out_a, out_b) = finalize_flow(&addrs, &pa, &pb);

            // Reference: unique addrs sorted ascending, payloads follow.
            let want_addr: Vec<u64> = map.keys().copied().collect();
            let want_a: Vec<u64> = map.values().map(|v| v.0).collect();
            let want_b: Vec<u32> = map.values().map(|v| v.1).collect();

            prop_assert_eq!(&out_addr, &want_addr, "addresses");
            prop_assert_eq!(&out_a, &want_a, "payload a");
            prop_assert_eq!(&out_b, &want_b, "payload b");
            // Strictly ascending, no duplicates.
            for w in out_addr.windows(2) {
                prop_assert!(w[0] < w[1], "addrs must be strictly ascending");
            }
        }

        // Finalize flow correctly collapses duplicate addresses even when the
        // raw input contains many repeats in arbitrary order. Payload per
        // address is derived FROM the address (deterministic) so which
        // duplicate the unstable sort keeps does not matter.
        #[test]
        fn finalize_flow_collapses_duplicates(
            raw in proptest::collection::vec(0u64..32, 0..400)
        ) {
            let addrs: Vec<u64> = raw.clone();
            // payload is a pure function of the address -> all duplicates agree.
            let pa: Vec<u64> = addrs.iter().map(|&x| x.wrapping_mul(0x9E37_79B9)).collect();
            let pb: Vec<u32> = addrs.iter().map(|&x| (x as u32).wrapping_mul(2_654_435_761)).collect();

            let (out_addr, out_a, out_b) = finalize_flow(&addrs, &pa, &pb);

            let mut want_addr: Vec<u64> = addrs.clone();
            want_addr.sort_unstable();
            want_addr.dedup();
            let want_a: Vec<u64> = want_addr.iter().map(|&x| x.wrapping_mul(0x9E37_79B9)).collect();
            let want_b: Vec<u32> = want_addr.iter().map(|&x| (x as u32).wrapping_mul(2_654_435_761)).collect();

            prop_assert_eq!(&out_addr, &want_addr, "addresses");
            prop_assert_eq!(&out_a, &want_a, "payload a");
            prop_assert_eq!(&out_b, &want_b, "payload b");
        }
    }

    #[test]
    fn finalize_flow_empty() {
        let (a, pa, pb) = finalize_flow(&[], &[], &[]);
        assert!(a.is_empty() && pa.is_empty() && pb.is_empty());
    }

    #[test]
    fn finalize_flow_all_same_address() {
        let addrs = [7u64, 7, 7, 7];
        let pa = [10u64, 20, 30, 40];
        let pb = [1u32, 2, 3, 4];
        let (a, ra, rb) = finalize_flow(&addrs, &pa, &pb);
        assert_eq!(a, vec![7]);
        assert_eq!(ra.len(), 1);
        assert_eq!(rb.len(), 1);
        // Kept payload must be one of the inputs.
        assert!(pa.contains(&ra[0]) && pb.contains(&rb[0]));
    }

    const DUMP: &str = "tests/fixtures/dump_0_fj-kmeans.hprof";

    // Ground truth from the hprof-analyzer `diagnose` command on dump_0_fj-kmeans.
    const EXPECTED_INSTANCES: u64 = 2_698_510;
    const EXPECTED_OBJ_ARRAYS: u64 = 504_353;
    const EXPECTED_PRIM_ARRAYS: u64 = 27_379;
    const EXPECTED_CLASSES: u64 = 2_646;
    const EXPECTED_GC_ROOTS: u64 = 1_454 + 135 + 101; // 1,690 (JAVA_FRAME/JNI_LOCAL/etc -> thread_local_pairs)

    #[test]
    fn record_counts_match_diagnose() {
        if !std::path::Path::new(DUMP).exists() {
            return;
        }
        let p = Pass1::run(&crate::source::HprofSource::from(DUMP), false).unwrap();
        assert_eq!(p.instance_count, EXPECTED_INSTANCES, "instances");
        assert_eq!(p.obj_array_count, EXPECTED_OBJ_ARRAYS, "obj arrays");
        assert_eq!(p.prim_array_count, EXPECTED_PRIM_ARRAYS, "prim arrays");
        assert_eq!(p.class_dump_count, EXPECTED_CLASSES, "classes");
        assert_eq!(
            p.gc_root_addrs.len() as u64,
            EXPECTED_GC_ROOTS,
            "gc roots (got {})",
            p.gc_root_addrs.len()
        );

        // Record census: per-object dump counters must mirror the validation
        // counters exactly (same records, counted twice for cross-check).
        assert_eq!(p.instance_count, EXPECTED_INSTANCES, "census instances");
        assert_eq!(p.class_dump_count, EXPECTED_CLASSES, "census classes");
        // These record types are always present in a HotSpot dump.
        assert!(p.utf8_records > 0, "utf8 records populated");
        assert!(p.load_class_records > 0, "load_class records populated");
        assert!(p.stack_trace_records > 0, "stack_trace records populated");
        assert!(p.heap_dump_segments > 0, "heap dump segments populated");
        // LOAD_CLASS is emitted once per loaded class, so it must cover at
        // least every CLASS_DUMP we saw.
        assert!(
            p.load_class_records >= p.class_dump_count,
            "load_class ({}) >= class_dump ({})",
            p.load_class_records,
            p.class_dump_count
        );
        // The per-GC-root-tag census must total to every root sub-record seen,
        // which equals the direct GC roots plus the thread-local synthetic ones.
        let census_root_total: u64 = p.gc_root_tag_counts.values().sum();
        assert_eq!(
            census_root_total,
            p.gc_root_addrs.len() as u64 + p.thread_local_pairs.len() as u64,
            "gc_root_tag_counts total"
        );
    }

    #[test]
    fn total_object_count() {
        if !std::path::Path::new(DUMP).exists() {
            return;
        }
        let p = Pass1::run(&crate::source::HprofSource::from(DUMP), false).unwrap();
        // id_map now includes class objects (from CLASS_DUMP records) in addition to instances/arrays
        let expected =
            EXPECTED_INSTANCES + EXPECTED_OBJ_ARRAYS + EXPECTED_PRIM_ARRAYS + p.class_dump_count;
        assert_eq!(
            p.id_map.len() as u64,
            expected,
            "total objects (got {})",
            p.id_map.len()
        );
    }

    #[test]
    fn parallel_arrays_consistent() {
        if !std::path::Path::new(DUMP).exists() {
            return;
        }
        let p = Pass1::run(&crate::source::HprofSource::from(DUMP), false).unwrap();
        assert_eq!(p.id_map.len(), p.class_ids.len(), "class_ids len");
    }

    #[test]
    fn header_fields() {
        if !std::path::Path::new(DUMP).exists() {
            return;
        }
        let p = Pass1::run(&crate::source::HprofSource::from(DUMP), false).unwrap();
        assert_eq!(p.id_size, 8);
        assert!(p.format.starts_with("JAVA PROFILE"));
        assert!(p.has_sticky_class_roots);
        assert!(!p.strings.is_empty());
    }

    #[test]
    fn class_name_resolvable() {
        if !std::path::Path::new(DUMP).exists() {
            return;
        }
        let p = Pass1::run(&crate::source::HprofSource::from(DUMP), false).unwrap();
        // Every class in class_map should have a name_id, and that name_id should be in strings
        let mut resolved = 0usize;
        for ci in p.class_map.values() {
            if p.strings.contains_key(&ci.name_id) {
                resolved += 1;
            }
        }
        // At least 90% of classes should have resolvable names
        let pct = resolved * 100 / p.class_map.len();
        assert!(pct >= 90, "only {pct}% of classes have resolvable names");
    }
}

/// Serializable subset of Pass1 metadata (native only).
///
/// This captures the class/string/stack metadata that is expensive to re-parse
/// from the dump file. The large per-object arrays (class_ids, kind, etc.) are
/// NOT included here — they are stored separately in `arrays.bin` by CacheDir.
/// Cut every superclass cycle in `class_map` by zeroing the `super_id` that
/// closes it, so all super-chain walks terminate. Linear time: each class is
/// walked at most once. Returns the number of cycles broken. A dangling
/// `super_id` (no such class) already terminates walks and is left alone.
pub(crate) fn break_superclass_cycles(class_map: &mut HashMap<u64, ClassInfo>) -> usize {
    // 1 = on the current walk's path, 2 = finished (known to terminate).
    let mut state: HashMap<u64, u8> = HashMap::with_capacity(class_map.len());
    let mut path: Vec<u64> = Vec::new();
    let mut broken = 0usize;
    let starts: Vec<u64> = class_map.keys().copied().collect();
    for start in starts {
        path.clear();
        let mut cur = start;
        loop {
            match state.get(&cur) {
                Some(2) => break,
                Some(_) => {
                    // `cur` is on the current path: the last hop closed a cycle.
                    let closer = *path.last().expect("cycle implies a previous hop");
                    if let Some(ci) = class_map.get_mut(&closer) {
                        ci.super_id = 0;
                    }
                    broken += 1;
                    break;
                }
                None => {}
            }
            let Some(ci) = class_map.get(&cur) else { break };
            state.insert(cur, 1);
            path.push(cur);
            if ci.super_id == 0 {
                break;
            }
            cur = ci.super_id;
        }
        for &c in &path {
            state.insert(c, 2);
        }
    }
    if broken > 0 {
        eprintln!(
            "[warn] {broken} superclass cycle(s) in CLASS_DUMP records (corrupt dump); \
             cut to keep class hierarchy walks finite"
        );
    }
    broken
}

#[cfg(feature = "native")]
#[derive(serde::Serialize, serde::Deserialize)]
#[allow(dead_code)]
pub struct Pass1Snapshot {
    /// Class-object address → per-class metadata.
    pub class_map: std::collections::HashMap<u64, ClassInfo>,
    /// String id → decoded UTF-8 from STRING_IN_UTF8 records.
    pub strings: std::collections::HashMap<u64, String>,
    /// IdMap internal pages for address→index lookup reconstruction.
    pub id_map_pages: crate::id_map::IdMapPages,
    /// Addresses of direct GC roots.
    pub gc_root_addrs: Vec<u64>,
    /// STACK_FRAME records, keyed by frame_id.
    pub stack_frames: std::collections::HashMap<u64, StackFrame>,
    /// STACK_TRACE records: stack_serial → ordered frame_ids.
    pub stack_traces: std::collections::HashMap<u32, Vec<u64>>,
    /// STACK_TRACE: stack_serial → thread_serial.
    pub stack_trace_thread: std::collections::HashMap<u32, u32>,
    /// LOAD_CLASS serial → class-object address.
    pub class_serial_to_addr: std::collections::HashMap<u32, u64>,
    /// Distinct class-object addresses (class_ids indexes this for instances).
    pub class_addr_table: Vec<u64>,
    /// Object-id byte width from the HPROF header (typically 8).
    pub id_size: u8,
    /// HPROF header base timestamp (millis since Unix epoch).
    pub header_timestamp_ms: u64,
    /// Total dump file size in bytes (for cache validation).
    pub file_size: u64,
}

#[cfg(feature = "native")]
#[allow(dead_code)]
impl Pass1Snapshot {
    /// Build a snapshot from a completed Pass1.
    pub fn from_pass1(p: &Pass1) -> Self {
        Self {
            class_map: p.class_map.clone(),
            strings: p.strings.clone(),
            id_map_pages: p.id_map.to_pages(),
            gc_root_addrs: p.gc_root_addrs.clone(),
            stack_frames: p.stack_frames.clone(),
            stack_traces: p.stack_traces.clone(),
            stack_trace_thread: p.stack_trace_thread.clone(),
            class_serial_to_addr: p.class_serial_to_addr.clone(),
            class_addr_table: p.class_addr_table.clone(),
            id_size: p.id_size,
            header_timestamp_ms: p.header_timestamp_ms,
            file_size: p.file_size,
        }
    }

    /// Rebuild a query-only [`Pass1`] from a cached snapshot plus the per-object
    /// `kind` / `class_ids` tables stored in `arrays.bin`, WITHOUT reading the dump.
    ///
    /// Everything a warm OQL session reads (class table, strings, id map, kinds,
    /// class ids) is real; the validation counters, root bookkeeping and
    /// MAT-only tables that a warm session never consults are left empty.
    pub fn into_query_pass1(self, kind: Vec<u8>, class_ids: Vec<u32>) -> Pass1 {
        Pass1 {
            follower: None,
            class_statics: HashMap::new(),
            static_field_names: HashMap::new(),
            strings: self.strings,
            class_map: self.class_map,
            class_serial_to_addr: self.class_serial_to_addr,
            id_map: crate::id_map::IdMap::from_pages(self.id_map_pages),
            class_ids,
            class_addr_table: self.class_addr_table,
            alloc_stack_serial: Vec::new(),
            kind,
            elem_count: Vec::new(),
            gc_root_addrs: self.gc_root_addrs,
            gc_root_types: Vec::new(),
            thread_serial_to_obj_id: HashMap::new(),
            thread_local_pairs: Vec::new(),
            stack_frames: self.stack_frames,
            stack_traces: self.stack_traces,
            stack_trace_thread: self.stack_trace_thread,
            id_size: self.id_size,
            format: String::new(),
            file_size: self.file_size,
            header_timestamp_ms: self.header_timestamp_ms,
            has_sticky_class_roots: false,
            instance_count: 0,
            obj_array_count: 0,
            prim_array_count: 0,
            class_dump_count: 0,
            utf8_records: 0,
            load_class_records: 0,
            unload_class_records: 0,
            stack_frame_records: 0,
            stack_trace_records: 0,
            heap_dump_segments: 0,
            gc_root_tag_counts: std::collections::HashMap::new(),
            hprof_offsets: Vec::new(),
            record_chunks: Vec::new(),
            truncated_input: false,
            redacted: false,
        }
    }

    /// Resolve an object address to its dense index using the serialized IdMap
    /// pages — the same two-level lookup as `IdMap::index_of`, without
    /// rebuilding the map. Used by `heap inspect` to turn a raw reference
    /// address into a resolved `class@index` display (H6c).
    ///
    /// Offsets inside one block are strictly ascending (block addresses are
    /// ascending and span < BLOCK_SPAN), so a plain binary search per block is
    /// correct; a gap between blocks simply fails the search.
    pub fn addr_to_index(&self, addr: u64) -> Option<usize> {
        let pages = &self.id_map_pages;
        if pages.block_base.is_empty() || addr == 0 || addr < pages.block_base[0] {
            return None;
        }
        let b = pages.block_base.partition_point(|&base| base <= addr) - 1;
        let delta = addr - pages.block_base[b];
        let d = u32::try_from(delta).ok()?;
        let lo = pages.block_start[b] as usize;
        let hi = pages.block_start.get(b + 1).copied().unwrap_or(0) as usize;
        pages.offsets[lo..hi].binary_search(&d).ok().map(|p| lo + p)
    }

    /// Inverse of [`addr_to_index`](Self::addr_to_index): the object address
    /// stored at dense index `i` (same computation as `IdMap::addr_at`, without
    /// rebuilding the map).
    pub fn index_to_addr(&self, i: usize) -> Option<u64> {
        let pages = &self.id_map_pages;
        if pages.offsets.is_empty() {
            return None;
        }
        let b = pages.block_start.partition_point(|&s| (s as usize) <= i) - 1;
        let base = *pages.block_base.get(b)?;
        let off = *pages.offsets.get(i)?;
        Some(base + off as u64)
    }
}
