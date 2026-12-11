//! Pass-2 low-level heap-record scanners + skip/reader helpers.

#![allow(dead_code)]

use std::io::{self, ErrorKind};

use crate::{
    reader::{HEAP_DUMP_END_KIND, HprofReader},
    types::{HprofType, heap, tags},
};

/// Subtract a consumed sub-record byte count from a heap-segment's `remaining`
/// counter, erroring instead of underflowing. A malformed or truncated
/// HEAP_DUMP_SEGMENT can declare a sub-record longer than the bytes actually
/// left in the segment; a plain `remaining -= n` would then wrap the `u64`
/// (panic in debug, a near-`u64::MAX` value in release that keeps the scan
/// loop spinning into out-of-bounds reads / total misparse of the stream).
/// Every scanner in this module routes its byte accounting through this.
#[inline]
pub(crate) fn sub_remaining(remaining: &mut u64, n: u64) -> io::Result<()> {
    *remaining = remaining
        .checked_sub(n)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "heap segment sub-record overrun"))?;
    Ok(())
}

/// Full-file sequential scan invoking `f(addr, elem_bytes)` for each
/// PRIM_ARRAY_DUMP whose array address is in `wanted`. Only wanted arrays'
/// element bytes are materialized; everything else is skipped.  Stops scanning
/// as soon as every address in `wanted` has been found (early exit).
pub(crate) fn scan_prim_arrays<O, F>(
    open: O,
    id_size: u8,
    wanted: &std::collections::HashSet<u64>,
    mut f: F,
) -> io::Result<()>
where
    O: Fn() -> io::Result<HprofReader>,
    F: FnMut(u64, &[u8]),
{
    if wanted.is_empty() {
        return Ok(());
    }
    let ids = id_size as u64;
    let mut r = open()?;
    let mut scratch: Vec<u8> = Vec::with_capacity(256);
    let mut found: std::collections::HashSet<u64> =
        std::collections::HashSet::with_capacity(wanted.len());
    loop {
        let (tag, length) = match r.next_record()? {
            None => break,
            Some(h) => h,
        };
        let result: io::Result<()> = (|| match tag {
            tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => {
                let mut remaining = length;
                while remaining > 0 {
                    let sub_tag = r.u1()?;
                    sub_remaining(&mut remaining, 1)?;
                    match sub_tag {
                        heap::ROOT_SYSTEM_CLASS
                        | heap::ROOT_UNKNOWN
                        | heap::ROOT_MONITOR_USED
                        | heap::ROOT_STICKY_CLASS
                        | heap::ROOT_INTERNED_STRING
                        | heap::ROOT_DEBUGGER
                        | heap::ROOT_VM_INTERNAL
                        | heap::ROOT_FINALIZING
                        | heap::ROOT_REFERENCE_CLEANUP => {
                            r.skip(ids)?;
                            sub_remaining(&mut remaining, ids)?;
                        }
                        heap::ROOT_JNI_GLOBAL => {
                            r.skip(2 * ids)?;
                            sub_remaining(&mut remaining, 2 * ids)?;
                        }
                        heap::ROOT_JNI_LOCAL
                        | heap::ROOT_JAVA_FRAME
                        | heap::ROOT_JNI_MONITOR
                        | heap::ROOT_THREAD_OBJ => {
                            r.skip(ids + 8)?;
                            sub_remaining(&mut remaining, ids + 8)?;
                        }
                        heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                            r.skip(ids + 4)?;
                            sub_remaining(&mut remaining, ids + 4)?;
                        }
                        heap::HEAP_DUMP_INFO => {
                            r.skip(4 + ids)?;
                            sub_remaining(&mut remaining, 4 + ids)?;
                        }
                        heap::CLASS_DUMP => {
                            let consumed = skip_class_dump(&mut r, id_size)?;
                            sub_remaining(&mut remaining, consumed)?;
                        }
                        heap::INSTANCE_DUMP => {
                            r.skip(ids + 4)?;
                            let _class_id = r.id()?;
                            let data_len = r.u4()? as u64;
                            r.skip(data_len)?;
                            sub_remaining(&mut remaining, ids + 4 + ids + 4 + data_len)?;
                        }
                        heap::OBJ_ARRAY_DUMP => {
                            r.skip(ids + 4)?;
                            let count = r.u4()? as u64;
                            r.skip(ids)?;
                            let byte_len = count.saturating_mul(ids);
                            r.skip(byte_len)?;
                            sub_remaining(&mut remaining, ids + 4 + 4 + ids + byte_len)?;
                        }
                        heap::PRIM_ARRAY_NODATA_DUMP => {
                            // Android ART: same header as PRIM_ARRAY_DUMP but no element data.
                            r.skip(ids + 4 + 4 + 1)?;
                            sub_remaining(&mut remaining, ids + 4 + 4 + 1)?;
                        }

                        heap::PRIM_ARRAY_DUMP => {
                            let addr = r.id()?;
                            r.skip(4)?;
                            let count = r.u4()? as u64;
                            let elem_type = r.u1()?;
                            let esz = HprofType::from_code(elem_type)
                                .map(|t| t.byte_size() as u64)
                                .unwrap_or(1);
                            let byte_len = count.saturating_mul(esz);
                            sub_remaining(&mut remaining, ids + 4 + 4 + 1 + byte_len)?;
                            if wanted.contains(&addr) && found.insert(addr) {
                                r.read_bytes_reuse(&mut scratch, byte_len as usize)?;
                                f(addr, &scratch);
                                if found.len() == wanted.len() {
                                    // All wanted arrays found — no need to scan further.
                                    return Err(io::Error::new(
                                        HEAP_DUMP_END_KIND,
                                        "scan_prim_arrays: all wanted found",
                                    ));
                                }
                            } else {
                                r.skip(byte_len)?;
                            }
                        }
                        other => {
                            eprintln!(
                                "[warn] unknown heap sub-tag 0x{other:02x} in thread-name scan — skipping segment remainder ({remaining} bytes)"
                            );
                            r.skip(remaining)?;
                            return Ok(());
                        }
                    }
                }
                Ok(())
            }
            tags::HEAP_DUMP_END => Err(io::Error::new(HEAP_DUMP_END_KIND, "heap_dump_end")),
            _ => r.skip(length),
        })();
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == HEAP_DUMP_END_KIND => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof || e.kind() == ErrorKind::InvalidData =>
            {
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A single materialized heap object record, passed to the [`scan_all_records`]
/// callback. Borrows the reused scratch buffer, so it is valid only for the
/// duration of one callback invocation.
pub(crate) enum Record<'a> {
    /// INSTANCE_DUMP: `(obj_addr, class_id, &blob)`.
    Instance(u64, u64, &'a [u8]),
    /// PRIM_ARRAY_DUMP: `(addr, elem_type_code, count, &raw_bytes)`.
    PrimArray(u64, u8, u64, &'a [u8]),
    /// OBJ_ARRAY_DUMP: `(addr, array_class_id, count, &elem_ref_bytes)`.
    ObjArray(u64, u64, u64, &'a [u8]),
}

/// Single full-file sequential scan over all heap object records. For every
/// INSTANCE_DUMP / PRIM_ARRAY_DUMP / OBJ_ARRAY_DUMP sub-record it invokes `f`
/// once with the matching [`Record`] variant. Fuses what were three separate
/// full-file scans (instances, primitive arrays, object arrays) into ONE read.
///
/// A single callback (rather than three) is deliberate: the three fused scan
/// bodies mutate overlapping accumulator state, and three separate `FnMut`
/// arguments cannot each hold a `&mut` to the same variable at once.
///
/// The skip skeleton + byte accounting are identical to the three single-record
/// scanners; only ONE record's bytes are materialized at a time (three separate
/// reused scratch buffers, each holding one record), so peak RSS is unchanged
/// versus running the three scans back-to-back — but the file is read ONCE
/// instead of three times.
///
/// Callers that have a cross-record ordering dependency (e.g. an obj-array whose
/// owning collection instance may appear later in the file) must NOT resolve it
/// inline here; collect the raw per-record data and resolve it in a cheap
/// in-memory post-pass. HPROF gives no record-ordering guarantee.
pub(crate) fn scan_all_records<O, F>(open: O, id_size: u8, mut f: F) -> io::Result<()>
where
    O: Fn() -> io::Result<HprofReader>,
    F: FnMut(Record<'_>),
{
    let ids = id_size as u64;
    let mut r = open()?;
    // One reused scratch per record kind; only one is live at any instant.
    let mut inst_scratch: Vec<u8> = Vec::with_capacity(256);
    let mut prim_scratch: Vec<u8> = Vec::with_capacity(256);
    let mut obj_scratch: Vec<u8> = Vec::with_capacity(256);
    loop {
        let (tag, length) = match r.next_record()? {
            None => break,
            Some(h) => h,
        };
        let result: io::Result<()> = (|| match tag {
            tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => {
                let mut remaining = length;
                while remaining > 0 {
                    let sub_tag = r.u1()?;
                    sub_remaining(&mut remaining, 1)?;
                    match sub_tag {
                        heap::ROOT_SYSTEM_CLASS
                        | heap::ROOT_UNKNOWN
                        | heap::ROOT_MONITOR_USED
                        | heap::ROOT_STICKY_CLASS
                        | heap::ROOT_INTERNED_STRING
                        | heap::ROOT_DEBUGGER
                        | heap::ROOT_VM_INTERNAL
                        | heap::ROOT_FINALIZING
                        | heap::ROOT_REFERENCE_CLEANUP => {
                            r.skip(ids)?;
                            sub_remaining(&mut remaining, ids)?;
                        }
                        heap::ROOT_JNI_GLOBAL => {
                            r.skip(2 * ids)?;
                            sub_remaining(&mut remaining, 2 * ids)?;
                        }
                        heap::ROOT_JNI_LOCAL
                        | heap::ROOT_JAVA_FRAME
                        | heap::ROOT_JNI_MONITOR
                        | heap::ROOT_THREAD_OBJ => {
                            r.skip(ids + 8)?;
                            sub_remaining(&mut remaining, ids + 8)?;
                        }
                        heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                            r.skip(ids + 4)?;
                            sub_remaining(&mut remaining, ids + 4)?;
                        }
                        heap::HEAP_DUMP_INFO => {
                            r.skip(4 + ids)?;
                            sub_remaining(&mut remaining, 4 + ids)?;
                        }
                        heap::CLASS_DUMP => {
                            let consumed = skip_class_dump(&mut r, id_size)?;
                            sub_remaining(&mut remaining, consumed)?;
                        }
                        heap::INSTANCE_DUMP => {
                            let addr = r.id()?;
                            r.skip(4)?;
                            let class_id = r.id()?;
                            let data_len = r.u4()? as u64;
                            sub_remaining(&mut remaining, ids + 4 + ids + 4 + data_len)?;
                            r.read_bytes_reuse(&mut inst_scratch, data_len as usize)?;
                            f(Record::Instance(addr, class_id, &inst_scratch));
                        }
                        heap::OBJ_ARRAY_DUMP => {
                            let addr = r.id()?;
                            r.skip(4)?; // stack serial
                            let count = r.u4()? as u64;
                            let array_class_id = r.id()?; // array class id
                            let byte_len = count.saturating_mul(ids);
                            sub_remaining(&mut remaining, ids + 4 + 4 + ids + byte_len)?;
                            r.read_bytes_reuse(&mut obj_scratch, byte_len as usize)?;
                            f(Record::ObjArray(addr, array_class_id, count, &obj_scratch));
                        }
                        heap::PRIM_ARRAY_NODATA_DUMP => {
                            // Android ART: same header as PRIM_ARRAY_DUMP but no element data.
                            r.skip(ids + 4 + 4 + 1)?;
                            sub_remaining(&mut remaining, ids + 4 + 4 + 1)?;
                        }

                        heap::PRIM_ARRAY_DUMP => {
                            let addr = r.id()?;
                            r.skip(4)?;
                            let count = r.u4()? as u64;
                            let elem_type = r.u1()?;
                            let esz = HprofType::from_code(elem_type)
                                .map(|t| t.byte_size() as u64)
                                .unwrap_or(1);
                            let byte_len = count.saturating_mul(esz);
                            sub_remaining(&mut remaining, ids + 4 + 4 + 1 + byte_len)?;
                            r.read_bytes_reuse(&mut prim_scratch, byte_len as usize)?;
                            f(Record::PrimArray(addr, elem_type, count, &prim_scratch));
                        }
                        other => {
                            eprintln!(
                                "[warn] unknown heap sub-tag 0x{other:02x} in fused record scan — skipping segment remainder ({remaining} bytes)"
                            );
                            r.skip(remaining)?;
                            return Ok(());
                        }
                    }
                }
                Ok(())
            }
            tags::HEAP_DUMP_END => Err(io::Error::new(HEAP_DUMP_END_KIND, "heap_dump_end")),
            _ => r.skip(length),
        })();
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == HEAP_DUMP_END_KIND => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof || e.kind() == ErrorKind::InvalidData =>
            {
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Full-file sequential scan invoking `f(class_obj_id, &statics)` for every
/// CLASS_DUMP sub-record, where `statics` is the captured list of static fields
/// as `(name_id, type_code, value)`. Object-typed values are id_size-wide refs;
/// primitive values are zero-extended into the u64. Only the (bounded) static
/// header of each class is materialized — instance-field descriptors are
/// skipped — so RSS stays O(#static-fields-of-one-class) inside the closure.
pub(crate) fn scan_class_dumps<O, F>(open: O, id_size: u8, mut f: F) -> io::Result<()>
where
    O: Fn() -> io::Result<HprofReader>,
    F: FnMut(u64, &[(u64, u8, u64)]),
{
    let ids = id_size as u64;
    let mut r = open()?;
    let mut statics: Vec<(u64, u8, u64)> = Vec::new();
    let mut vbuf: Vec<u8> = Vec::with_capacity(8);
    loop {
        let (tag, length) = match r.next_record()? {
            None => break,
            Some(h) => h,
        };
        let result: io::Result<()> = (|| match tag {
            tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => {
                let mut remaining = length;
                while remaining > 0 {
                    let sub_tag = r.u1()?;
                    sub_remaining(&mut remaining, 1)?;
                    match sub_tag {
                        heap::ROOT_SYSTEM_CLASS
                        | heap::ROOT_UNKNOWN
                        | heap::ROOT_MONITOR_USED
                        | heap::ROOT_STICKY_CLASS
                        | heap::ROOT_INTERNED_STRING
                        | heap::ROOT_DEBUGGER
                        | heap::ROOT_VM_INTERNAL
                        | heap::ROOT_FINALIZING
                        | heap::ROOT_REFERENCE_CLEANUP => {
                            r.skip(ids)?;
                            sub_remaining(&mut remaining, ids)?;
                        }
                        heap::ROOT_JNI_GLOBAL => {
                            r.skip(2 * ids)?;
                            sub_remaining(&mut remaining, 2 * ids)?;
                        }
                        heap::ROOT_JNI_LOCAL
                        | heap::ROOT_JAVA_FRAME
                        | heap::ROOT_JNI_MONITOR
                        | heap::ROOT_THREAD_OBJ => {
                            r.skip(ids + 8)?;
                            sub_remaining(&mut remaining, ids + 8)?;
                        }
                        heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                            r.skip(ids + 4)?;
                            sub_remaining(&mut remaining, ids + 4)?;
                        }
                        heap::HEAP_DUMP_INFO => {
                            r.skip(4 + ids)?;
                            sub_remaining(&mut remaining, 4 + ids)?;
                        }
                        heap::CLASS_DUMP => {
                            let mut consumed = 0u64;
                            let class_obj_id = r.id()?;
                            r.skip(4)?; // stack serial
                            r.skip(ids * 6)?; // super, loader, signer, protdomain, r1, r2
                            r.skip(4)?; // instance size
                            consumed += ids + 4 + ids * 6 + 4;
                            // Constant pool: u2 count, entries (u2 idx, u1 type, value).
                            let cp_count = r.u2()?;
                            consumed += 2;
                            for _ in 0..cp_count {
                                r.skip(2)?;
                                let type_code = r.u1()?;
                                let vs = value_size(type_code, id_size);
                                r.skip(vs)?;
                                consumed += 2 + 1 + vs;
                            }
                            // Static fields: u2 count, entries (name_id, u1 type, value).
                            statics.clear();
                            let static_count = r.u2()?;
                            consumed += 2;
                            for _ in 0..static_count {
                                let name_id = r.id()?;
                                let type_code = r.u1()?;
                                let vs = value_size(type_code, id_size);
                                let value = if vs == 0 {
                                    0
                                } else {
                                    r.read_bytes_reuse(&mut vbuf, vs as usize)?;
                                    // Big-endian value; only OBJECT (id-wide)
                                    // values are consumed downstream, but decode
                                    // any width uniformly into the low bytes.
                                    let mut acc = 0u64;
                                    for &b in vbuf.iter() {
                                        acc = (acc << 8) | b as u64;
                                    }
                                    acc
                                };
                                consumed += ids + 1 + vs;
                                statics.push((name_id, type_code, value));
                            }
                            // Instance fields: u2 count, entries (name_id, u1 type).
                            let inst_count = r.u2()?;
                            consumed += 2;
                            for _ in 0..inst_count {
                                r.skip(ids)?;
                                r.skip(1)?;
                                consumed += ids + 1;
                            }
                            f(class_obj_id, &statics);
                            sub_remaining(&mut remaining, consumed)?;
                        }
                        heap::INSTANCE_DUMP => {
                            r.skip(ids + 4)?;
                            let _class_id = r.id()?;
                            let data_len = r.u4()? as u64;
                            r.skip(data_len)?;
                            sub_remaining(&mut remaining, ids + 4 + ids + 4 + data_len)?;
                        }
                        heap::OBJ_ARRAY_DUMP => {
                            r.skip(ids + 4)?;
                            let count = r.u4()? as u64;
                            r.skip(ids)?;
                            let byte_len = count.saturating_mul(ids);
                            r.skip(byte_len)?;
                            sub_remaining(&mut remaining, ids + 4 + 4 + ids + byte_len)?;
                        }
                        heap::PRIM_ARRAY_NODATA_DUMP => {
                            // Android ART: same header as PRIM_ARRAY_DUMP but no element data.
                            r.skip(ids + 4 + 4 + 1)?;
                            sub_remaining(&mut remaining, ids + 4 + 4 + 1)?;
                        }

                        heap::PRIM_ARRAY_DUMP => {
                            r.skip(ids + 4)?;
                            let count = r.u4()? as u64;
                            let elem_type = r.u1()?;
                            let esz = HprofType::from_code(elem_type)
                                .map(|t| t.byte_size() as u64)
                                .unwrap_or(1);
                            r.skip(count.saturating_mul(esz))?;
                            sub_remaining(
                                &mut remaining,
                                ids + 4 + 4 + 1 + count.saturating_mul(esz),
                            )?;
                        }
                        other => {
                            eprintln!(
                                "[warn] unknown heap sub-tag 0x{other:02x} in class-dump scan — skipping segment remainder ({remaining} bytes)"
                            );
                            r.skip(remaining)?;
                            return Ok(());
                        }
                    }
                }
                Ok(())
            }
            tags::HEAP_DUMP_END => Err(io::Error::new(HEAP_DUMP_END_KIND, "heap_dump_end")),
            _ => r.skip(length),
        })();
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == HEAP_DUMP_END_KIND => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof || e.kind() == ErrorKind::InvalidData =>
            {
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Skip a CLASS_DUMP sub-record, returning the byte count consumed AFTER the
/// 1-byte sub-tag (which the caller has already read). Mirrors the CLASS_DUMP
/// layout in pass1's `read_class_dump`: fixed header, constant pool, static
/// fields, instance-field descriptors.
pub(crate) fn skip_class_dump(r: &mut HprofReader, id_size: u8) -> io::Result<u64> {
    let ids = id_size as u64;
    let mut consumed = 0u64;
    // class_obj_id, stack_serial(4), super_id, loader_id, signer, protdomain,
    // reserved1, reserved2, instance_size(4)
    r.skip(ids)?; // class_obj_id
    r.skip(4)?; // stack serial
    r.skip(ids * 6)?; // super, loader, signer, protection domain, reserved1, reserved2
    r.skip(4)?; // instance_size
    consumed += ids + 4 + ids * 6 + 4;
    // Constant pool: u2 count, then entries of (u2 index, u1 type, value)
    let cp_count = r.u2()?;
    consumed += 2;
    for _ in 0..cp_count {
        r.skip(2)?; // constant pool index
        let type_code = r.u1()?;
        let vs = value_size(type_code, id_size);
        r.skip(vs)?;
        consumed += 2 + 1 + vs;
    }
    // Static fields: u2 count, then (name_id, u1 type, value)
    let static_count = r.u2()?;
    consumed += 2;
    for _ in 0..static_count {
        r.skip(ids)?; // name_id
        let type_code = r.u1()?;
        let vs = value_size(type_code, id_size);
        r.skip(vs)?;
        consumed += ids + 1 + vs;
    }
    // Instance fields: u2 count, then (name_id, u1 type)
    let inst_count = r.u2()?;
    consumed += 2;
    for _ in 0..inst_count {
        r.skip(ids)?; // name_id
        r.skip(1)?; // type
        consumed += ids + 1;
    }
    Ok(consumed)
}

/// Read a big-endian object reference of `ref_size` (4 or 8) bytes from the
/// front of `data`; returns 0 if the slice is too short.
pub(crate) fn read_ref(data: &[u8], ref_size: usize) -> u64 {
    if ref_size == 4 {
        if data.len() >= 4 {
            u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as u64
        } else {
            0
        }
    } else if data.len() >= 8 {
        u64::from_be_bytes([
            data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
        ])
    } else {
        0
    }
}

/// Read a big-endian HPROF id of `id_size` (4 or 8) bytes from the front of
/// `chunk`; returns 0 if the slice is too short.
pub(crate) fn read_id(chunk: &[u8], id_size: u8) -> u64 {
    if id_size == 4 {
        if chunk.len() >= 4 {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as u64
        } else {
            0
        }
    } else if chunk.len() >= 8 {
        u64::from_be_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ])
    } else {
        0
    }
}

/// Read one id-sized reference directly from the streaming reader.
pub(crate) fn read_id_from_reader(r: &mut HprofReader, _id_size: u8) -> io::Result<u64> {
    r.id()
}

/// On-disk byte width of a static/constant-pool value of the given HPROF type
/// code (Object = `id_size`; unknown code = 0).
pub(crate) fn value_size(type_code: u8, id_size: u8) -> u64 {
    match HprofType::from_code(type_code) {
        Some(HprofType::Object) => id_size as u64,
        Some(t) => t.byte_size() as u64,
        None => 0,
    }
}

/// Single-pass collection of instance blobs and primitive-array blobs for
/// multiple disjoint wanted sets, avoiding repeated full-file scans.
///
/// Returns:
/// - `inst_blobs`: addr → (class_id, blob bytes), for every addr in
///   `wanted_inst` that appears in the dump as an INSTANCE_DUMP.
/// - `prim_blobs`: addr → blob bytes, for every addr in `wanted_prim` that
///   appears as a PRIM_ARRAY_DUMP.
/// - `obj_blobs`: addr → element-ref bytes, for every addr in `wanted_obj`
///   that appears as an OBJ_ARRAY_DUMP.
#[allow(clippy::type_complexity)]
pub(crate) fn collect_blobs<O>(
    open: O,
    id_size: u8,
    wanted_inst: &std::collections::HashSet<u64>,
    wanted_prim: &std::collections::HashSet<u64>,
    wanted_obj: &std::collections::HashSet<u64>,
) -> io::Result<(
    std::collections::HashMap<u64, (u64, Vec<u8>)>,
    std::collections::HashMap<u64, Vec<u8>>,
    std::collections::HashMap<u64, Vec<u8>>,
)>
where
    O: Fn() -> io::Result<HprofReader>,
{
    use crate::types::tags;
    let mut inst_blobs: std::collections::HashMap<u64, (u64, Vec<u8>)> =
        std::collections::HashMap::new();
    let mut prim_blobs: std::collections::HashMap<u64, Vec<u8>> = std::collections::HashMap::new();
    let mut obj_blobs: std::collections::HashMap<u64, Vec<u8>> = std::collections::HashMap::new();

    if wanted_inst.is_empty() && wanted_prim.is_empty() && wanted_obj.is_empty() {
        return Ok((inst_blobs, prim_blobs, obj_blobs));
    }

    let mut r = open()?;
    let mut scratch: Vec<u8> = Vec::with_capacity(256);
    loop {
        let (tag, length) = match r.next_record()? {
            None => break,
            Some(h) => h,
        };
        let result: io::Result<()> = (|| match tag {
            tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => scan_blob_records(
                &mut r,
                id_size,
                length,
                (wanted_inst, wanted_prim, wanted_obj),
                (&mut inst_blobs, &mut prim_blobs, &mut obj_blobs),
                &mut scratch,
            ),
            tags::HEAP_DUMP_END => Err(io::Error::new(HEAP_DUMP_END_KIND, "heap_dump_end")),
            _ => r.skip(length),
        })();
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == HEAP_DUMP_END_KIND => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof || e.kind() == ErrorKind::InvalidData =>
            {
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok((inst_blobs, prim_blobs, obj_blobs))
}

type BlobMaps<'a> = (
    &'a mut std::collections::HashMap<u64, (u64, Vec<u8>)>,
    &'a mut std::collections::HashMap<u64, Vec<u8>>,
    &'a mut std::collections::HashMap<u64, Vec<u8>>,
);
type WantedSets<'a> = (
    &'a std::collections::HashSet<u64>,
    &'a std::collections::HashSet<u64>,
    &'a std::collections::HashSet<u64>,
);

/// The heap sub-records of `remaining` bytes at the reader's position:
/// captures the wanted instance / primitive-array / object-array bodies.
/// Shared by the full scan ([`collect_blobs`]) and the indexed one
/// ([`collect_blobs_indexed`]), so both decode identically.
fn scan_blob_records(
    r: &mut HprofReader,
    id_size: u8,
    mut remaining: u64,
    (wanted_inst, wanted_prim, wanted_obj): WantedSets<'_>,
    (inst_blobs, prim_blobs, obj_blobs): BlobMaps<'_>,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    use crate::types::{HprofType, heap};
    let ids = id_size as u64;
    while remaining > 0 {
        let sub_tag = r.u1()?;
        sub_remaining(&mut remaining, 1)?;
        match sub_tag {
            heap::ROOT_SYSTEM_CLASS
            | heap::ROOT_UNKNOWN
            | heap::ROOT_MONITOR_USED
            | heap::ROOT_STICKY_CLASS
            | heap::ROOT_INTERNED_STRING
            | heap::ROOT_DEBUGGER
            | heap::ROOT_VM_INTERNAL
            | heap::ROOT_FINALIZING
            | heap::ROOT_REFERENCE_CLEANUP => {
                r.skip(ids)?;
                sub_remaining(&mut remaining, ids)?;
            }
            heap::ROOT_JNI_GLOBAL => {
                r.skip(2 * ids)?;
                sub_remaining(&mut remaining, 2 * ids)?;
            }
            heap::ROOT_JNI_LOCAL
            | heap::ROOT_JAVA_FRAME
            | heap::ROOT_JNI_MONITOR
            | heap::ROOT_THREAD_OBJ => {
                r.skip(ids + 8)?;
                sub_remaining(&mut remaining, ids + 8)?;
            }
            heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                r.skip(ids + 4)?;
                sub_remaining(&mut remaining, ids + 4)?;
            }
            heap::HEAP_DUMP_INFO => {
                r.skip(4 + ids)?;
                sub_remaining(&mut remaining, 4 + ids)?;
            }
            heap::CLASS_DUMP => {
                let consumed = skip_class_dump(r, id_size)?;
                sub_remaining(&mut remaining, consumed)?;
            }
            heap::INSTANCE_DUMP => {
                let addr = r.id()?;
                r.skip(4)?;
                let class_id = r.id()?;
                let data_len = r.u4()? as u64;
                sub_remaining(&mut remaining, ids + 4 + ids + 4 + data_len)?;
                if wanted_inst.contains(&addr) {
                    r.read_bytes_reuse(scratch, data_len as usize)?;
                    inst_blobs.insert(addr, (class_id, scratch.clone()));
                } else {
                    r.skip(data_len)?;
                }
            }
            heap::OBJ_ARRAY_DUMP => {
                let addr = r.id()?;
                r.skip(4)?;
                let count = r.u4()? as u64;
                r.skip(ids)?;
                let byte_len = count.saturating_mul(ids);
                sub_remaining(&mut remaining, ids + 4 + 4 + ids + byte_len)?;
                if wanted_obj.contains(&addr) {
                    r.read_bytes_reuse(scratch, byte_len as usize)?;
                    obj_blobs.insert(addr, scratch.clone());
                } else {
                    r.skip(byte_len)?;
                }
            }
            heap::PRIM_ARRAY_NODATA_DUMP => {
                // Android ART: same header as PRIM_ARRAY_DUMP but no element data.
                r.skip(ids + 4 + 4 + 1)?;
                sub_remaining(&mut remaining, ids + 4 + 4 + 1)?;
            }

            heap::PRIM_ARRAY_DUMP => {
                let addr = r.id()?;
                r.skip(4)?;
                let count = r.u4()? as u64;
                let elem_type = r.u1()?;
                let esz = HprofType::from_code(elem_type)
                    .map(|t| t.byte_size() as u64)
                    .unwrap_or(1);
                let byte_len = count.saturating_mul(esz);
                sub_remaining(&mut remaining, ids + 4 + 4 + 1 + byte_len)?;
                if wanted_prim.contains(&addr) {
                    r.read_bytes_reuse(scratch, byte_len as usize)?;
                    prim_blobs.insert(addr, scratch.clone());
                } else {
                    r.skip(byte_len)?;
                }
            }
            other => {
                eprintln!(
                    "[warn] unknown heap sub-tag 0x{other:02x} in collect_blobs — skipping segment remainder ({remaining} bytes)"
                );
                r.skip(remaining)?;
                return Ok(());
            }
        }
    }
    Ok(())
}

/// [`collect_blobs`] over a plain dump with pass 1's record-chunk index:
/// reads only the chunks whose address range covers a wanted address, in
/// file order (so a duplicated address resolves to its last record, as in
/// the full scan). Falls back to the full scan when the selected chunks
/// cover more than 40 % of the heap bytes, where one sequential read is
/// cheaper. `HPROF_NO_CHUNK_INDEX` forces the full scan.
#[allow(clippy::type_complexity)]
pub(crate) fn collect_blobs_indexed<O>(
    open: O,
    source: &crate::source::HprofSource,
    chunks: &[crate::pass1::RecordChunk],
    id_size: u8,
    wanted_inst: &std::collections::HashSet<u64>,
    wanted_prim: &std::collections::HashSet<u64>,
    wanted_obj: &std::collections::HashSet<u64>,
) -> io::Result<(
    std::collections::HashMap<u64, (u64, Vec<u8>)>,
    std::collections::HashMap<u64, Vec<u8>>,
    std::collections::HashMap<u64, Vec<u8>>,
)>
where
    O: Fn() -> io::Result<HprofReader>,
{
    let selected = select_chunks(chunks, [wanted_inst, wanted_prim, wanted_obj]);
    let selected_bytes: u64 = selected.iter().map(|c| c.end - c.pos).sum();
    let total_bytes: u64 = chunks.iter().map(|c| c.end - c.pos).sum();
    if chunks.is_empty()
        || selected_bytes.saturating_mul(10) > total_bytes.saturating_mul(4)
        || std::env::var_os("HPROF_NO_CHUNK_INDEX").is_some()
    {
        return collect_blobs(open, id_size, wanted_inst, wanted_prim, wanted_obj);
    }
    read_chunks(
        source,
        &selected,
        id_size,
        wanted_inst,
        wanted_prim,
        wanted_obj,
    )
}

/// The chunks whose `[min_addr, max_addr]` holds at least one wanted address.
fn select_chunks<'c>(
    chunks: &'c [crate::pass1::RecordChunk],
    wanted: [&std::collections::HashSet<u64>; 3],
) -> Vec<&'c crate::pass1::RecordChunk> {
    let mut want: Vec<u64> = wanted.iter().flat_map(|w| w.iter().copied()).collect();
    want.sort_unstable();
    want.dedup();
    chunks
        .iter()
        .filter(|c| {
            let i = want.partition_point(|&a| a < c.min_addr);
            i < want.len() && want[i] <= c.max_addr
        })
        .collect()
}

/// Scans `selected` (file order) for the wanted blobs.
#[allow(clippy::type_complexity)]
fn read_chunks(
    source: &crate::source::HprofSource,
    selected: &[&crate::pass1::RecordChunk],
    id_size: u8,
    wanted_inst: &std::collections::HashSet<u64>,
    wanted_prim: &std::collections::HashSet<u64>,
    wanted_obj: &std::collections::HashSet<u64>,
) -> io::Result<(
    std::collections::HashMap<u64, (u64, Vec<u8>)>,
    std::collections::HashMap<u64, Vec<u8>>,
    std::collections::HashMap<u64, Vec<u8>>,
)> {
    let mut inst_blobs = std::collections::HashMap::new();
    let mut prim_blobs = std::collections::HashMap::new();
    let mut obj_blobs = std::collections::HashMap::new();
    let mut scratch: Vec<u8> = Vec::with_capacity(256);
    for c in selected.iter() {
        let len = c.end - c.pos;
        let mut r = source.open_raw_range(c.pos, len, id_size)?;
        match scan_blob_records(
            &mut r,
            id_size,
            len,
            (wanted_inst, wanted_prim, wanted_obj),
            (&mut inst_blobs, &mut prim_blobs, &mut obj_blobs),
            &mut scratch,
        ) {
            Ok(()) => {}
            // Same as the full scan: a damaged record ends the scan.
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof || e.kind() == ErrorKind::InvalidData =>
            {
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok((inst_blobs, prim_blobs, obj_blobs))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The indexed collector reads only selected record chunks; it must
    /// return exactly what the full scan returns, for sparse and dense wanted
    /// sets, missing addresses and every blob kind. Forces small chunks so the
    /// fixture has many and the 40 % fallback does not hide the indexed path.
    #[test]
    fn collect_blobs_indexed_matches_full_scan() {
        use std::collections::HashSet;
        for dump in [
            "tests/fixtures/dump_1_mnemonics.hprof",
            "tests/fixtures/dump_4_philosophers.hprof",
        ] {
            let source = crate::source::HprofSource::path(dump);
            assert!(source.is_plain().unwrap());
            let p1 = crate::pass1::Pass1::run(&source, false).unwrap();
            assert!(!p1.record_chunks.is_empty());
            // Chunks are in file order, non-overlapping, non-empty.
            for w in p1.record_chunks.windows(2) {
                assert!(w[0].pos < w[0].end && w[0].end <= w[1].pos, "{w:?}");
            }
            let n = p1.id_map.len();
            let open = || source.open();
            // Every k-th object as inst/prim/obj wants (the collector only
            // captures matching record kinds), plus addresses not in the dump.
            for k in [997usize, 61, 7] {
                let mut wi = HashSet::new();
                let mut wp = HashSet::new();
                let mut wo = HashSet::new();
                for i in (0..n).step_by(k) {
                    let a = p1.id_map.addr_at(i);
                    match i % 3 {
                        0 => wi.insert(a),
                        1 => wp.insert(a),
                        _ => wo.insert(a),
                    };
                }
                for i in (0..n).step_by(k * 3) {
                    wi.insert(p1.id_map.addr_at(i));
                    wp.insert(p1.id_map.addr_at(i));
                    wo.insert(p1.id_map.addr_at(i));
                }
                wi.insert(1);
                wp.insert(u64::MAX - 7);
                let full = collect_blobs(open, p1.id_size, &wi, &wp, &wo).unwrap();
                // The indexed path proper (no 40 % fallback), and the public
                // entry point (which may fall back) must both agree.
                let selected = select_chunks(&p1.record_chunks, [&wi, &wp, &wo]);
                let idx = read_chunks(&source, &selected, p1.id_size, &wi, &wp, &wo).unwrap();
                let via_entry = collect_blobs_indexed(
                    open,
                    &source,
                    &p1.record_chunks,
                    p1.id_size,
                    &wi,
                    &wp,
                    &wo,
                )
                .unwrap();
                assert_eq!(idx, via_entry, "{dump} k={k} entry point");
                assert_eq!(full.0, idx.0, "{dump} k={k} instances");
                assert_eq!(full.1, idx.1, "{dump} k={k} prim arrays");
                assert_eq!(full.2, idx.2, "{dump} k={k} obj arrays");
                assert!(!full.0.is_empty() || !full.1.is_empty());
            }
        }
    }

    #[test]
    fn sub_remaining_errors_on_underflow_instead_of_wrapping() {
        // Normal accounting decrements in place.
        let mut rem = 100u64;
        sub_remaining(&mut rem, 40).unwrap();
        assert_eq!(rem, 60);
        sub_remaining(&mut rem, 60).unwrap();
        assert_eq!(rem, 0);

        // A sub-record claiming more bytes than the segment has left must error
        // (InvalidData), NOT wrap to ~u64::MAX and spin the scan loop into OOB
        // reads. This is the malformed/truncated HEAP_DUMP_SEGMENT case.
        let mut rem = 3u64;
        let err = sub_remaining(&mut rem, 4).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        // On error the counter is left unchanged (no partial mutation).
        assert_eq!(rem, 3);
    }
}
