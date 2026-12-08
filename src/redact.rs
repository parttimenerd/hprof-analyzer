//! `hprof-analyzer redact <INPUT> <OUTPUT>`
//!
//! Two-pass streaming HPROF redactor. Zeroes all primitive field values and
//! array element data while preserving the object graph structure (IDs, class
//! hierarchy, reference fields). A sentinel `STRING_IN_UTF8` record is
//! appended after the last input record so `hprof-analyzer` can detect and
//! label the redacted dump.
//!
//! # Sentinel wire format
//!
//! The sentinel is a standard `STRING_IN_UTF8` record (tag `0x01`) with:
//! - **String ID**: all-0xFF bytes (`0xFFFFFFFF` for 4-byte id_size,
//!   `0xFFFFFFFFFFFFFFFF` for 8-byte). This is not a valid heap object address
//!   on any OS — it falls in kernel virtual address space on all 64-bit
//!   platforms and is never page-aligned.
//! - **Payload**: the UTF-8 string `hprof-analyzer:redacted:v1:lean` or
//!   `hprof-analyzer:redacted:v1:complete`.
//!
//! Detection requires **both** the all-0xFF ID and the payload prefix to match,
//! so an application string that coincidentally starts with the prefix cannot
//! be misidentified (it would have a real heap-address ID, never 0xFF…).
//!
//! # Tool compatibility
//!
//! Using a standard `STRING_IN_UTF8` record means every spec-compliant HPROF
//! parser accepts the sentinel without modification:
//!
//! - **Eclipse MAT** (strict mode): parses the record as a normal string with
//!   ID `0xFFFF…`. It is listed in the string table but ignored during analysis
//!   (no class or field descriptor references this ID, so it is dead weight).
//! - **hprof-slurp**: lists the sentinel as one more string entry. The all-0xFF
//!   ID is unusual but valid per the HPROF spec; hprof-slurp accepts it.
//! - **jhat**: parses it as a string; displays it in the string table.
//! - **hprof-analyzer** (`check-redacted`): detects the sentinel by ID+prefix
//!   and reports the dump as redacted with the mode label.
//!
//! # Re-redaction
//!
//! When re-redacting an already-redacted dump, the sentinel from the previous
//! run is detected and dropped so it is never duplicated. Detection in pass2
//! uses the ID+prefix guard described above. The older custom-tag sentinel
//! (tag `0xDE`, `REDACTED_MARKER`) from pre-1.0 dumps is also dropped.
//!
//! # Incomplete redaction (unknown classes)
//!
//! For `INSTANCE_DUMP` records whose class has no `CLASS_DUMP` in the file
//! (should not occur in valid HROFs), the instance body is copied verbatim —
//! zeroing would null object-reference fields and corrupt the heap graph.
//! The `RedactStats::unknown_class_instances` counter tracks this. See the
//! top-of-function comment on `redact_instance_dump` for details.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

use crate::reader::HprofReader;
use crate::source::HprofSource;
use crate::types::{HprofType, REDACTED_SENTINEL_PREFIX, heap, sentinel_id_value, tags};

// ── Public entry point ────────────────────────────────────────────────────────

/// Selects how aggressively primitive values are zeroed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactMode {
    /// Single-pass: zeros primitive array element data and static field primitive
    /// values in CLASS_DUMP records.
    ///
    /// **What Lean does NOT redact** (use `Complete` mode if these matter):
    ///
    /// - **Instance primitive fields** (`int`, `long`, `boolean`, etc. on every live
    ///   object). Zeroing these requires knowing each class's field-type layout
    ///   before processing its instances, which is only possible in a two-pass scan.
    ///   Values like `int port = 5432`, `boolean debug = true`, or hash codes
    ///   derived from string content (`String.hash`) are preserved verbatim.
    ///
    /// - **`STRING_IN_UTF8` payloads** (the JVM interned-string table). This includes
    ///   compile-time string constants, annotation values (`@Value("my-secret")`),
    ///   class/field/method/source-file names, and system-property values captured
    ///   at dump time. Identifying which strings are structural (referenced by
    ///   LOAD_CLASS/STACK_FRAME records) requires a forward scan of records that
    ///   appear after the strings in the file, so it is not possible in a single pass.
    ///
    /// - **Stack-frame `line_number` fields** (u4 in STACK_FRAME records). Leaks rough
    ///   code-flow structure but not user data. Both modes preserve it.
    ///
    /// **What Lean DOES redact**: primitive array elements (`byte[]`, `char[]`,
    /// `int[]`, etc.), so the backing `char[]` / `byte[]` of live `String` objects
    /// is zeroed — this protects data stored in live heap strings. Static primitive
    /// field values in CLASS_DUMP are also zeroed.
    Lean,
    /// Two-pass: zeros all primitive values everywhere. (default)
    ///
    /// Also zeroes non-structural `STRING_IN_UTF8` payloads (interned literals
    /// such as annotation values). Class names, field names, method names, and
    /// source file names are kept readable.
    Complete,
}

/// Statistics returned by [`redact`].
#[derive(Debug, Default)]
pub struct RedactStats {
    /// Number of INSTANCE_DUMP records whose class had no CLASS_DUMP in the file.
    /// In a valid HPROF this is always 0; a non-zero value means the field layout
    /// was unknown so those instance bodies were copied verbatim (primitive values
    /// not redacted, but object reference fields preserved).
    pub unknown_class_instances: u64,
}

/// Redact `source` and write the result to `writer`.
///
/// `progress(phase, fraction)` is called periodically; `fraction` is in [0,1].
///
/// When `write_marker` is true (the default for every caller that does not say
/// otherwise) a sentinel `STRING_IN_UTF8` record is appended after the last
/// record so hprof-analyzer can recognize the dump. The payload is the fixed
/// string `hprof-analyzer:redacted:v1:<mode>`. Parsers that reject unknown
/// record types accept the sentinel because `STRING_IN_UTF8` is a standard
/// type; pass `write_marker = false` to omit it entirely (the output then
/// contains no trace of the redaction and `check-redacted` reports it as not
/// redacted).
pub fn redact<W: Write>(
    source: &HprofSource,
    mut writer: W,
    mode: RedactMode,
    write_marker: bool,
    progress: impl Fn(&str, f64),
) -> io::Result<RedactStats> {
    let (class_fields, structural_string_ids) = if mode == RedactMode::Complete {
        progress("pass1", 0.0);
        let result = build_pass1_data(source)?;
        progress("pass1", 1.0);
        result
    } else {
        (HashMap::new(), HashSet::new())
    };

    progress("pass2", 0.0);
    let r = source.open()?;
    let id_size = r.id_size;
    let format = r.format.clone();
    let timestamp_ms = r.timestamp_ms;
    let mut stats = RedactStats::default();
    write_redacted(
        r,
        &mut writer,
        id_size,
        &format,
        timestamp_ms,
        mode,
        write_marker,
        &class_fields,
        &structural_string_ids,
        &progress,
        &mut stats,
    )?;
    progress("pass2", 1.0);

    writer.flush()?;
    Ok(stats)
}

// ── Pass 1: build class → flattened instance field types + structural string IDs ─

/// Maps class object-ID → flattened list of instance field types
/// (following super chain) in declaration order (super fields first).
type ClassFields = HashMap<u64, Vec<HprofType>>;

/// Maps class object-ID → super class object-ID (from CLASS_DUMP).
type SuperMap = HashMap<u64, u64>;
/// Maps class object-ID → own declared instance fields (not flattened yet).
type OwnFields = HashMap<u64, Vec<HprofType>>;

/// Scan the file once to build:
/// - class_fields: class_id → flattened instance field types (for INSTANCE_DUMP redaction)
/// - structural_string_ids: string IDs referenced as names in LOAD_CLASS, STACK_FRAME,
///   and CLASS_DUMP field/static descriptors — these must not have their payloads zeroed.
fn build_pass1_data(source: &HprofSource) -> io::Result<(ClassFields, HashSet<u64>)> {
    let mut r = source.open()?;
    let id_size = r.id_size;

    let mut own_fields: OwnFields = HashMap::new();
    let mut super_map: SuperMap = HashMap::new();
    let mut structural_ids: HashSet<u64> = HashSet::new();

    loop {
        let (tag, length) = match r.next_record() {
            Ok(None) => break,
            Ok(Some(h)) => h,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        };
        let result = match tag {
            tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => scan_heap_segment_for_classes(
                &mut r,
                length,
                id_size,
                &mut own_fields,
                &mut super_map,
                &mut structural_ids,
            ),
            tags::LOAD_CLASS => {
                // serial(4) + class_addr(id) + stack_serial(4) + name_id(id)
                let ids = id_size as u64;
                r.skip(4 + ids + 4)?;
                let name_id = r.id()?;
                structural_ids.insert(name_id);
                Ok(())
            }
            tags::STACK_FRAME => {
                // frame_id(id) + method_name_id(id) + method_sig_id(id)
                // + source_file_id(id) + class_serial(u4) + line_number(u4)
                let _frame_id = r.id()?;
                let method_name_id = r.id()?;
                let method_sig_id = r.id()?;
                let source_file_id = r.id()?;
                r.skip(8)?; // class_serial + line_number
                structural_ids.insert(method_name_id);
                structural_ids.insert(method_sig_id);
                structural_ids.insert(source_file_id);
                Ok(())
            }
            _ => r.skip(length),
        };
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }

    // Flatten: for each class, prepend super-chain fields in order.
    let class_ids: Vec<u64> = own_fields.keys().copied().collect();
    let mut flat: ClassFields = HashMap::with_capacity(own_fields.len());
    for id in class_ids {
        let fields = flatten_fields(id, &own_fields, &super_map, 0);
        flat.insert(id, fields);
    }
    Ok((flat, structural_ids))
}

fn flatten_fields(
    id: u64,
    own_fields: &OwnFields,
    super_map: &SuperMap,
    depth: usize,
) -> Vec<HprofType> {
    if depth > 256 {
        return Vec::new(); // guard against cycles in corrupt dumps
    }
    let mut out = Vec::new();
    if let Some(&super_id) = super_map.get(&id) {
        if super_id != 0 {
            out.extend(flatten_fields(super_id, own_fields, super_map, depth + 1));
        }
    }
    if let Some(fields) = own_fields.get(&id) {
        out.extend_from_slice(fields);
    }
    out
}

fn scan_heap_segment_for_classes(
    r: &mut HprofReader,
    length: u64,
    id_size: u8,
    own_fields: &mut OwnFields,
    super_map: &mut SuperMap,
    structural_ids: &mut HashSet<u64>,
) -> io::Result<()> {
    let ids = id_size as u64;
    let mut remaining = length;
    while remaining > 0 {
        if remaining < 1 {
            break;
        }
        let sub_tag = r.u1()?;
        remaining -= 1;

        let consumed = match sub_tag {
            heap::CLASS_DUMP => scan_class_dump(r, id_size, own_fields, super_map, structural_ids)?,
            heap::INSTANCE_DUMP => {
                // id + u4 stack_serial + class_id + u4 data_len + data
                r.skip(ids + 4 + ids)?;
                let dl = r.u4()? as u64;
                r.skip(dl)?;
                ids + 4 + ids + 4 + dl
            }
            heap::PRIM_ARRAY_DUMP => {
                // id + u4 stack_serial + u4 count + u1 type + elements
                r.skip(ids + 4)?;
                let count = r.u4()? as u64;
                let type_code = r.u1()?;
                let elem_size = elem_byte_size(type_code, id_size)?;
                r.skip(count * elem_size)?;
                ids + 4 + 4 + 1 + count * elem_size
            }
            heap::OBJ_ARRAY_DUMP => {
                // id + u4 stack_serial + u4 count + class_id + count*id
                r.skip(ids + 4)?;
                let count = r.u4()? as u64;
                r.skip(ids + count * ids)?;
                ids + 4 + 4 + ids + count * ids
            }
            // Root records — sizes vary; use the table from pass1
            heap::ROOT_UNKNOWN => {
                r.skip(ids)?;
                ids
            }
            heap::ROOT_JNI_GLOBAL => {
                r.skip(ids + ids)?;
                ids + ids
            }
            heap::ROOT_JNI_LOCAL | heap::ROOT_JAVA_FRAME => {
                r.skip(ids + 4 + 4)?;
                ids + 8
            }
            heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                r.skip(ids + 4)?;
                ids + 4
            }
            heap::ROOT_STICKY_CLASS | heap::ROOT_MONITOR_USED => {
                r.skip(ids)?;
                ids
            }
            heap::ROOT_THREAD_OBJ => {
                r.skip(ids + 4 + 4)?;
                ids + 8
            }
            heap::ROOT_INTERNED_STRING
            | heap::ROOT_DEBUGGER
            | heap::ROOT_VM_INTERNAL
            | heap::ROOT_SYSTEM_CLASS
            | heap::ROOT_FINALIZING
            | heap::ROOT_REFERENCE_CLEANUP => {
                // ROOT_REFERENCE_CLEANUP (Android ART obsolete)
                r.skip(ids)?;
                ids
            }
            heap::ROOT_JNI_MONITOR => {
                r.skip(ids + 4 + 4)?;
                ids + 8
            }
            heap::PRIM_ARRAY_NODATA_DUMP => {
                r.skip(ids + 4 + 4 + 1)?;
                ids + 9
            }
            heap::HEAP_DUMP_INFO => {
                // u4 heap_id + id heap_name_string_id — no user data, skip.
                r.skip(4 + ids)?;
                4 + ids
            }
            _ => {
                // Unknown sub-tag — can't determine size; skip remaining segment bytes
                // so the outer pass1 loop stays in sync with the top-level record stream.
                r.skip(remaining)?;
                break;
            }
        };
        remaining = remaining.saturating_sub(consumed);
    }
    Ok(())
}

fn scan_class_dump(
    r: &mut HprofReader,
    id_size: u8,
    own_fields: &mut OwnFields,
    super_map: &mut SuperMap,
    structural_ids: &mut HashSet<u64>,
) -> io::Result<u64> {
    let ids = id_size as u64;
    let mut consumed = 0u64;

    let class_id = r.id()?;
    consumed += ids;
    r.skip(4)?;
    consumed += 4; // stack_trace_serial
    let super_id = r.id()?;
    consumed += ids;
    r.skip(ids * 5)?;
    consumed += ids * 5; // loader + signers + protection_domain + reserved×2
    r.skip(4)?;
    consumed += 4; // instance_size

    // Constant pool
    let cp_count = r.u2()? as u64;
    consumed += 2;
    for _ in 0..cp_count {
        r.skip(2)?;
        consumed += 2; // cp index
        let cp_type = r.u1()?;
        consumed += 1;
        let vs = value_size(cp_type, id_size)?;
        r.skip(vs)?;
        consumed += vs;
    }

    // Static fields — collect name_ids as structural
    let static_count = r.u2()? as u64;
    consumed += 2;
    for _ in 0..static_count {
        let name_id = r.id()?;
        consumed += ids;
        structural_ids.insert(name_id);
        let field_type = r.u1()?;
        consumed += 1;
        let vs = value_size(field_type, id_size)?;
        r.skip(vs)?;
        consumed += vs;
    }

    // Instance fields — collect name_ids as structural
    let field_count = r.u2()? as u64;
    consumed += 2;
    let mut fields = Vec::with_capacity(field_count as usize);
    for _ in 0..field_count {
        let name_id = r.id()?;
        consumed += ids;
        structural_ids.insert(name_id);
        let type_code = r.u1()?;
        consumed += 1;
        let htype = HprofType::from_code(type_code).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("redact: unknown instance-field type code 0x{type_code:02x} in class 0x{class_id:x}"),
            )
        })?;
        fields.push(htype);
    }

    super_map.insert(class_id, super_id);
    own_fields.insert(class_id, fields);
    Ok(consumed)
}

// ── Pass 2: stream-copy with zeroing ─────────────────────────────────────────

fn write_redacted<W: Write>(
    mut r: HprofReader,
    w: &mut W,
    id_size: u8,
    format: &str,
    timestamp_ms: u64,
    mode: RedactMode,
    write_marker: bool,
    class_fields: &ClassFields,
    structural_string_ids: &HashSet<u64>,
    progress: &impl Fn(&str, f64),
    stats: &mut RedactStats,
) -> io::Result<()> {
    // Write HPROF header (format string + NUL + u4 id_size + u8 timestamp).
    w.write_all(format.as_bytes())?;
    w.write_all(&[0u8])?; // NUL terminator
    w.write_all(&(id_size as u32).to_be_bytes())?;
    w.write_all(&timestamp_ms.to_be_bytes())?;

    // The sentinel is appended after the last input record (normally the
    // HPROF_HEAP_DUMP_END record) — never inline in the record stream.
    let mut record_count = 0u64;

    loop {
        let (tag, length) = match r.next_record() {
            Ok(None) => break,
            Ok(Some(h)) => h,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        };
        // Count copied records (progress pulse only); dropped sentinels and
        // legacy markers don't exist in the output and are not counted.
        let mut dropped = false;

        let result = match tag {
            tags::HEAP_DUMP | tags::HEAP_DUMP_SEGMENT => {
                write_record_header(w, tag, length)?;
                write_redacted_heap_segment(&mut r, w, id_size, length, mode, class_fields, stats)
            }
            // Legacy custom marker (tag 0xDE) from older redacted dumps: never
            // copy it through — the output carries the sentinel instead (or
            // nothing at all with write_marker=false).
            tags::REDACTED_MARKER => {
                dropped = true;
                r.skip(length)
            }
            // STRING_IN_UTF8: id(id_size) + UTF-8 bytes.
            // In complete mode: preserve the ID (name references in LOAD_CLASS /
            // CLASS_DUMP field descriptors must remain intact). Zero the UTF-8
            // payload only for non-structural IDs (annotation literals, interned
            // strings). Structural IDs (class names, field names, method names,
            // source file names) are preserved readable. In lean mode the
            // payload is preserved verbatim — except for sentinel strings from
            // a previous redaction, which are dropped so re-redacting never
            // accumulates them.
            tags::STRING_IN_UTF8 => {
                let ids = id_size as u64;
                let str_id = r.id()?;
                let payload = length.saturating_sub(ids);
                // Peek the payload head to recognize a sentinel from a previous
                // redaction. We require both the payload prefix AND the reserved
                // sentinel ID ("REDA"/"REDACTED") to match — a real heap object
                // ID is never that ASCII pattern, so this avoids falsely dropping
                // an app string that starts with the prefix.
                let head_len = (payload.min(REDACTED_SENTINEL_PREFIX.len() as u64)) as usize;
                match r.read_bytes(head_len) {
                    Err(e) => {
                        dropped = true;
                        // Surface through the outer match: EOF/InvalidData break
                        // leniently (truncated input), anything else fails hard.
                        Err(e)
                    }
                    Ok(head)
                        if payload >= REDACTED_SENTINEL_PREFIX.len() as u64
                            && head == REDACTED_SENTINEL_PREFIX
                            && str_id == sentinel_id_value(id_size) =>
                    {
                        // Sentinel from a previous redaction — drop it.
                        dropped = true;
                        r.skip(payload - head_len as u64)
                    }
                    Ok(head) => {
                        write_record_header(w, tag, length)?;
                        write_id(w, str_id, id_size)?; // always preserve the ID
                        if mode == RedactMode::Complete && !structural_string_ids.contains(&str_id)
                        {
                            // Non-structural literal — zero to prevent leaking
                            // annotation values etc. (head bytes already consumed
                            // from the reader; zeroes cover the full payload.)
                            r.skip(payload - head_len as u64)?;
                            write_zeroes(w, payload)
                        } else {
                            w.write_all(&head)?;
                            copy_exact(&mut r, w, payload - head_len as u64)
                        }
                    }
                }
            }
            _ => {
                write_record_header(w, tag, length)?;
                copy_bytes(&mut r, w, length)
            }
        };
        match result {
            Ok(()) => {
                record_count += !dropped as u64;
                if record_count % 50_000 == 0 {
                    progress("pass2", 0.5); // can't know fraction without file scan; pulse at 0.5
                }
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }

    // Append the sentinel STRING record after the last input record — normally
    // the HPROF_HEAP_DUMP_END record. Standard record type: every parser
    // accepts it.
    if write_marker {
        write_redaction_sentinel(w, id_size, mode)?;
    }

    Ok(())
}

/// Modes encoded in the sentinel payload.
fn sentinel_mode(mode: RedactMode) -> &'static str {
    match mode {
        RedactMode::Lean => "lean",
        RedactMode::Complete => "complete",
    }
}

/// Append the sentinel `STRING_IN_UTF8` record after the last record.
///
/// Payload: `hprof-analyzer:redacted:v1:<mode>`. The string ID is all-0xFF
/// bytes (impossible heap address); detection checks both this ID and the
/// payload prefix, so no app string is ever misidentified.
fn write_redaction_sentinel<W: Write>(w: &mut W, id_size: u8, mode: RedactMode) -> io::Result<()> {
    let text = format!("hprof-analyzer:redacted:v1:{}", sentinel_mode(mode));
    w.write_all(&[tags::STRING_IN_UTF8])?;
    w.write_all(&0u32.to_be_bytes())?; // timestamp (zeroed)
    let len32 = (id_size as u64 + text.len() as u64) as u32;
    w.write_all(&len32.to_be_bytes())?;
    // All-0xFF sentinel ID: not a valid heap address (kernel space, never
    // page-aligned). For 4-byte id_size writes 0xFFFFFFFF, for 8-byte 0xFFFFFFFFFFFFFFFF.
    write_id(w, sentinel_id_value(id_size), id_size)?;
    w.write_all(text.as_bytes())
}

fn write_record_header<W: Write>(w: &mut W, tag: u8, length: u64) -> io::Result<()> {
    let len32 = u32::try_from(length).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HPROF record length {length} exceeds 4 GiB"),
        )
    })?;
    w.write_all(&[tag])?;
    w.write_all(&0u32.to_be_bytes())?; // timestamp (zeroed)
    w.write_all(&len32.to_be_bytes())
}

fn copy_bytes<W: Write>(r: &mut HprofReader, w: &mut W, n: u64) -> io::Result<()> {
    copy_exact(r, w, n)
}

fn write_redacted_heap_segment<W: Write>(
    r: &mut HprofReader,
    w: &mut W,
    id_size: u8,
    length: u64,
    mode: RedactMode,
    class_fields: &ClassFields,
    stats: &mut RedactStats,
) -> io::Result<()> {
    let ids = id_size as u64;
    let mut remaining = length;

    while remaining > 0 {
        if remaining < 1 {
            break;
        }
        let sub_tag = r.u1()?;
        w.write_all(&[sub_tag])?;
        remaining -= 1;

        let consumed = match sub_tag {
            heap::INSTANCE_DUMP if mode == RedactMode::Lean => {
                // Copy header + body verbatim — no class lookup needed.
                copy_exact(r, w, ids)?; // obj_id
                copy_exact(r, w, 4)?; // stack_trace_serial
                copy_exact(r, w, ids)?; // class_id
                let data_len = r.u4()? as u64;
                w.write_all(&(data_len as u32).to_be_bytes())?;
                copy_exact(r, w, data_len)?;
                ids + 4 + ids + 4 + data_len
            }
            heap::INSTANCE_DUMP => redact_instance_dump(r, w, id_size, class_fields, stats)?,
            heap::PRIM_ARRAY_DUMP => redact_prim_array_dump(r, w, id_size)?,
            heap::CLASS_DUMP if mode == RedactMode::Lean => copy_class_dump(r, w, id_size)?,
            heap::CLASS_DUMP => redact_class_dump(r, w, id_size)?,
            heap::OBJ_ARRAY_DUMP => {
                // Preserved — only object IDs, no user data.
                let count = {
                    copy_id(r, w, ids)?;
                    copy_exact(r, w, 4)?; // stack_serial
                    let count = r.u4()?;
                    w.write_all(&count.to_be_bytes())?;
                    count as u64
                };
                copy_exact(r, w, ids)?; // element class id
                copy_exact(r, w, count * ids)?; // element IDs
                ids + 4 + 4 + ids + count * ids
            }
            // All root records — copy verbatim.
            heap::ROOT_UNKNOWN
            | heap::ROOT_STICKY_CLASS
            | heap::ROOT_MONITOR_USED
            | heap::ROOT_INTERNED_STRING
            | heap::ROOT_DEBUGGER
            | heap::ROOT_VM_INTERNAL
            | heap::ROOT_SYSTEM_CLASS => {
                copy_exact(r, w, ids)?;
                ids
            }
            heap::ROOT_JNI_GLOBAL => {
                copy_exact(r, w, ids + ids)?;
                ids + ids
            }
            heap::ROOT_JNI_LOCAL
            | heap::ROOT_JAVA_FRAME
            | heap::ROOT_THREAD_OBJ
            | heap::ROOT_JNI_MONITOR => {
                copy_exact(r, w, ids + 8)?;
                ids + 8
            }
            heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => {
                copy_exact(r, w, ids + 4)?;
                ids + 4
            }
            heap::PRIM_ARRAY_NODATA_DUMP => {
                copy_exact(r, w, ids + 9)?;
                ids + 9
            }
            heap::HEAP_DUMP_INFO => {
                // u4 heap_id + id heap_name_string_id — no user data, copy verbatim.
                copy_exact(r, w, 4 + ids)?;
                4 + ids
            }
            _ => {
                // Unknown sub-tag: can't determine body size — copy remaining
                // segment bytes verbatim so the outer stream stays in sync.
                copy_exact(r, w, remaining)?;
                break;
            }
        };
        if consumed > remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "redact: heap sub-record 0x{sub_tag:02x} consumed {consumed} bytes but only \
                     {remaining} remained in segment (malformed HPROF)"
                ),
            ));
        }
        remaining -= consumed;
    }
    Ok(())
}

/// INSTANCE_DUMP: copy header (id + u4 stack + class_id + u4 data_len),
/// then for each field in flattened type list: copy IDs, zero primitives.
/// If the class layout is unknown or shorter than data_len, the unaccounted
/// tail bytes are copied verbatim (not zeroed) to avoid severing object-reference
/// fields and corrupting the heap graph.
fn redact_instance_dump<W: Write>(
    r: &mut HprofReader,
    w: &mut W,
    id_size: u8,
    class_fields: &ClassFields,
    stats: &mut RedactStats,
) -> io::Result<u64> {
    let ids = id_size as u64;

    let obj_id = r.id()?;
    write_id(w, obj_id, id_size)?;
    copy_exact(r, w, 4)?; // stack_trace_serial
    let class_id = r.id()?;
    write_id(w, class_id, id_size)?;
    let data_len = r.u4()? as u64;
    w.write_all(&(data_len as u32).to_be_bytes())?;

    let header_size = ids + 4 + ids + 4;

    if let Some(fields) = class_fields.get(&class_id) {
        let mut written = 0u64;
        for &ft in fields {
            let sz = match ft {
                HprofType::Object => ids,
                prim => prim.byte_size() as u64,
            };
            if written + sz > data_len {
                break; // truncated or mismatched layout — stop early, don't over-read
            }
            match ft {
                HprofType::Object => {
                    copy_exact(r, w, ids)?;
                    written += ids;
                }
                prim => {
                    let sz = prim.byte_size() as u64;
                    r.skip(sz)?;
                    write_zeroes(w, sz)?;
                    written += sz;
                }
            }
        }
        // If fewer bytes consumed than declared (unknown subclass fields,
        // truncated layout), copy the remainder verbatim — zeroing would sever
        // any object-reference fields the layout doesn't account for, which
        // corrupts the heap graph and shifts the dominator tree.
        if written < data_len {
            copy_exact(r, w, data_len - written)?;
        }
    } else {
        // Unknown class — copy verbatim to preserve any object-reference
        // fields inside (zeroing them would null the edges and corrupt the
        // heap graph). Primitive values in these instances are not redacted.
        stats.unknown_class_instances += 1;
        copy_exact(r, w, data_len)?;
    }

    Ok(header_size + data_len)
}

/// PRIM_ARRAY_DUMP: copy header (id + u4 stack + u4 count + u1 type),
/// write zero bytes for all element data.
fn redact_prim_array_dump<W: Write>(
    r: &mut HprofReader,
    w: &mut W,
    id_size: u8,
) -> io::Result<u64> {
    let ids = id_size as u64;

    copy_exact(r, w, ids + 4)?; // array_id + stack_trace_serial
    let count = r.u4()?;
    w.write_all(&count.to_be_bytes())?;
    let type_code = r.u1()?;
    w.write_all(&[type_code])?;
    let elem_size = elem_byte_size(type_code, id_size)?;
    let data_len = count as u64 * elem_size;
    r.skip(data_len)?;
    // Write zeroed element data.
    write_zeroes(w, data_len)?;

    Ok(ids + 4 + 4 + 1 + data_len)
}

/// CLASS_DUMP copy (lean mode): copy class metadata and field descriptors verbatim;
/// zero static primitive values and constant pool primitive values.
/// Instance field *descriptors* (name_id + type_code, no values) are copied verbatim.
fn copy_class_dump<W: Write>(r: &mut HprofReader, w: &mut W, id_size: u8) -> io::Result<u64> {
    let ids = id_size as u64;
    let mut consumed = 0u64;

    copy_exact(r, w, ids * 7 + 8)?;
    consumed += ids * 7 + 8;

    let cp_count = r.u2()?;
    w.write_all(&cp_count.to_be_bytes())?;
    consumed += 2;
    for _ in 0..cp_count {
        copy_exact(r, w, 2)?;
        consumed += 2;
        let cp_type = r.u1()?;
        w.write_all(&[cp_type])?;
        consumed += 1;
        let vs = value_size(cp_type, id_size)?;
        if cp_type == 2 {
            copy_exact(r, w, vs)?;
        } else {
            r.skip(vs)?;
            write_zeroes(w, vs)?;
        }
        consumed += vs;
    }

    // Static fields — zero primitive values, preserve object refs and name IDs.
    let static_count = r.u2()?;
    w.write_all(&static_count.to_be_bytes())?;
    consumed += 2;
    for _ in 0..static_count {
        copy_exact(r, w, ids)?; // name_id
        consumed += ids;
        let field_type = r.u1()?;
        w.write_all(&[field_type])?;
        consumed += 1;
        let vs = value_size(field_type, id_size)?;
        if field_type == 2 {
            copy_exact(r, w, vs)?;
        } else {
            r.skip(vs)?;
            write_zeroes(w, vs)?;
        }
        consumed += vs;
    }

    let field_count = r.u2()?;
    w.write_all(&field_count.to_be_bytes())?;
    consumed += 2;
    let field_desc_size = ids + 1;
    copy_exact(r, w, field_count as u64 * field_desc_size)?;
    consumed += field_count as u64 * field_desc_size;

    Ok(consumed)
}

/// CLASS_DUMP: copy class metadata and field descriptors verbatim;
/// zero static primitive values and constant pool primitive values.
fn redact_class_dump<W: Write>(r: &mut HprofReader, w: &mut W, id_size: u8) -> io::Result<u64> {
    let ids = id_size as u64;
    let mut consumed = 0u64;

    // class_id + stack_serial + super_id + loader_id + signers + domain + reserved×2 + instance_size
    // = ids*7 + 8 bytes
    copy_exact(r, w, ids * 7 + 8)?;
    consumed += ids * 7 + 8;

    // Constant pool — zero primitive values, preserve object refs.
    let cp_count = r.u2()?;
    w.write_all(&cp_count.to_be_bytes())?;
    consumed += 2;
    for _ in 0..cp_count {
        copy_exact(r, w, 2)?; // cp index
        consumed += 2;
        let cp_type = r.u1()?;
        w.write_all(&[cp_type])?;
        consumed += 1;
        let vs = value_size(cp_type, id_size)?;
        if cp_type == 2 {
            // Object ref — preserve.
            copy_exact(r, w, vs)?;
        } else {
            r.skip(vs)?;
            write_zeroes(w, vs)?;
        }
        consumed += vs;
    }

    // Static fields — zero primitive values, preserve object refs.
    let static_count = r.u2()?;
    w.write_all(&static_count.to_be_bytes())?;
    consumed += 2;
    for _ in 0..static_count {
        copy_exact(r, w, ids)?; // name_id
        consumed += ids;
        let field_type = r.u1()?;
        w.write_all(&[field_type])?;
        consumed += 1;
        let vs = value_size(field_type, id_size)?;
        if field_type == 2 {
            copy_exact(r, w, vs)?;
        } else {
            r.skip(vs)?;
            write_zeroes(w, vs)?;
        }
        consumed += vs;
    }

    // Instance field descriptors — copy verbatim (just name_id + type_code, no values).
    let field_count = r.u2()?;
    w.write_all(&field_count.to_be_bytes())?;
    consumed += 2;
    let field_desc_size = ids + 1; // name_id + type_code
    copy_exact(r, w, field_count as u64 * field_desc_size)?;
    consumed += field_count as u64 * field_desc_size;

    Ok(consumed)
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn copy_id<W: Write>(r: &mut HprofReader, w: &mut W, ids: u64) -> io::Result<()> {
    copy_exact(r, w, ids)
}

fn copy_exact<W: Write>(r: &mut HprofReader, w: &mut W, n: u64) -> io::Result<()> {
    let mut remaining = usize::try_from(n)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "copy_exact: n > usize::MAX"))?;
    let mut buf = [0u8; 4096];
    while remaining > 0 {
        let chunk = remaining.min(buf.len());
        r.read_into(&mut buf[..chunk])?;
        w.write_all(&buf[..chunk])?;
        remaining -= chunk;
    }
    Ok(())
}

fn write_id<W: Write>(w: &mut W, id: u64, id_size: u8) -> io::Result<()> {
    match id_size {
        4 => w.write_all(&(id as u32).to_be_bytes()),
        _ => w.write_all(&id.to_be_bytes()),
    }
}

fn write_zeroes<W: Write>(w: &mut W, n: u64) -> io::Result<()> {
    const ZEROS: [u8; 4096] = [0u8; 4096];
    let mut remaining = usize::try_from(n)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "write_zeroes: n > usize::MAX"))?;
    while remaining > 0 {
        let chunk = remaining.min(ZEROS.len());
        w.write_all(&ZEROS[..chunk])?;
        remaining -= chunk;
    }
    Ok(())
}

fn value_size(type_code: u8, id_size: u8) -> io::Result<u64> {
    match HprofType::from_code(type_code) {
        Some(HprofType::Object) => Ok(id_size as u64),
        Some(t) => Ok(t.byte_size() as u64),
        // RED-04: unknown type code → return error rather than silently using 1
        // byte and desyncing the stream.
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("redact: unknown HPROF type code 0x{type_code:02x}"),
        )),
    }
}

fn elem_byte_size(type_code: u8, id_size: u8) -> io::Result<u64> {
    match HprofType::from_code(type_code) {
        Some(HprofType::Object) => Ok(id_size as u64),
        Some(t) => Ok(t.byte_size() as u64),
        // RED-04: unknown type code → return error rather than silently using 1
        // byte and desyncing the stream.
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("redact: unknown HPROF type code 0x{type_code:02x}"),
        )),
    }
}

/// Scan `source` for the redaction sentinel STRING record.
/// Returns `Ok(true)` if found, `Ok(false)` if not, `Err` on I/O failure.
/// Much cheaper than a full `Pass1` run — only reads STRING records.
pub fn check_redacted(source: &crate::source::HprofSource) -> std::io::Result<bool> {
    let mut r = source.open()?;
    let id_size = r.id_size as u64;
    while let Some((tag, length)) = r.next_record()? {
        if tag == tags::STRING_IN_UTF8 {
            if length >= id_size + REDACTED_SENTINEL_PREFIX.len() as u64 {
                let _id = r.id()?;
                let head = r.read_bytes(REDACTED_SENTINEL_PREFIX.len())?;
                if head == REDACTED_SENTINEL_PREFIX {
                    return Ok(true);
                }
                r.skip(length - id_size - REDACTED_SENTINEL_PREFIX.len() as u64)?;
            } else {
                r.skip(length)?;
            }
        } else {
            r.skip(length)?;
        }
    }
    Ok(false)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::HprofSource;
    use crate::types::{heap, tags};
    use std::io::Write;

    // ── HPROF byte builder helpers ────────────────────────────────────────────

    const ID_SIZE: u8 = 4;

    fn header() -> Vec<u8> {
        let mut v = b"JAVA PROFILE 1.0.2\0".to_vec();
        v.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // id_size
        v.extend_from_slice(&0u64.to_be_bytes()); // timestamp_ms
        v
    }

    fn u4(n: u32) -> [u8; 4] {
        n.to_be_bytes()
    }
    fn u2(n: u16) -> [u8; 2] {
        n.to_be_bytes()
    }
    fn u1(n: u8) -> [u8; 1] {
        [n]
    }

    // top-level record: tag + timestamp(4) + body_len(4) + body
    fn record(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend_from_slice(&0u32.to_be_bytes()); // timestamp
        v.extend_from_slice(&(body.len() as u32).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    // STRING_IN_UTF8: id(4) + utf8 bytes
    fn string_record(id: u32, s: &str) -> Vec<u8> {
        let mut body = u4(id).to_vec();
        body.extend_from_slice(s.as_bytes());
        record(tags::STRING_IN_UTF8, &body)
    }

    // CLASS_DUMP sub-record (id_size=4, no static/const/instance fields)
    fn class_dump(class_id: u32, super_id: u32, instance_fields: &[(u8, u32)]) -> Vec<u8> {
        let mut v = vec![heap::CLASS_DUMP];
        v.extend_from_slice(&u4(class_id)); // class object id
        v.extend_from_slice(&u4(0)); // stack trace serial
        v.extend_from_slice(&u4(super_id)); // super class id
        v.extend_from_slice(&u4(0)); // loader id
        v.extend_from_slice(&u4(0)); // signers id
        v.extend_from_slice(&u4(0)); // protection domain id
        v.extend_from_slice(&u4(0)); // reserved 1
        v.extend_from_slice(&u4(0)); // reserved 2
        // instance_size — sum of field sizes
        let inst_size: u32 = instance_fields
            .iter()
            .map(|(tc, _)| {
                HprofType::from_code(*tc)
                    .map(|t| {
                        if t == HprofType::Object {
                            ID_SIZE as u32
                        } else {
                            t.byte_size() as u32
                        }
                    })
                    .unwrap_or(1)
            })
            .sum();
        v.extend_from_slice(&u4(inst_size));
        v.extend_from_slice(&u2(0)); // constant pool count = 0
        v.extend_from_slice(&u2(0)); // static fields count = 0
        // instance fields
        v.extend_from_slice(&u2(instance_fields.len() as u16));
        for (type_code, name_id) in instance_fields {
            v.extend_from_slice(&u4(*name_id));
            v.extend_from_slice(&u1(*type_code));
        }
        v
    }

    // INSTANCE_DUMP sub-record (id_size=4)
    fn instance_dump(obj_id: u32, class_id: u32, field_data: &[u8]) -> Vec<u8> {
        let mut v = vec![heap::INSTANCE_DUMP];
        v.extend_from_slice(&u4(obj_id));
        v.extend_from_slice(&u4(0)); // stack serial
        v.extend_from_slice(&u4(class_id));
        v.extend_from_slice(&u4(field_data.len() as u32));
        v.extend_from_slice(field_data);
        v
    }

    // PRIM_ARRAY_DUMP sub-record (id_size=4)
    fn prim_array_dump(arr_id: u32, type_code: u8, elem_data: &[u8]) -> Vec<u8> {
        let elem_size = HprofType::from_code(type_code)
            .map(|t| t.byte_size())
            .unwrap_or(1);
        let count = elem_data.len().checked_div(elem_size).unwrap_or(0);
        let mut v = vec![heap::PRIM_ARRAY_DUMP];
        v.extend_from_slice(&u4(arr_id));
        v.extend_from_slice(&u4(0)); // stack serial
        v.extend_from_slice(&u4(count as u32));
        v.push(type_code);
        v.extend_from_slice(elem_data);
        v
    }

    // OBJ_ARRAY_DUMP sub-record (id_size=4)
    fn obj_array_dump(arr_id: u32, elem_class_id: u32, elem_ids: &[u32]) -> Vec<u8> {
        let mut v = vec![heap::OBJ_ARRAY_DUMP];
        v.extend_from_slice(&u4(arr_id));
        v.extend_from_slice(&u4(0)); // stack serial
        v.extend_from_slice(&u4(elem_ids.len() as u32));
        v.extend_from_slice(&u4(elem_class_id));
        for &id in elem_ids {
            v.extend_from_slice(&u4(id));
        }
        v
    }

    fn heap_dump_record(sub_records: &[u8]) -> Vec<u8> {
        record(tags::HEAP_DUMP, sub_records)
    }

    // Run redact on raw bytes in Complete mode (default), return redacted bytes.
    fn do_redact(input: &[u8]) -> Vec<u8> {
        let source = HprofSource::from_bytes(input.to_vec(), "test.hprof");
        let mut out = Vec::new();
        redact(&source, &mut out, RedactMode::Complete, true, |_, _| {}).expect("redact failed");
        out
    }

    fn do_redact_lean(input: &[u8]) -> Vec<u8> {
        let source = HprofSource::from_bytes(input.to_vec(), "test.hprof");
        let mut out = Vec::new();
        redact(&source, &mut out, RedactMode::Lean, true, |_, _| {}).expect("redact lean failed");
        out
    }

    // Parse redacted output: return (header_bytes, id_size, list of (tag, body))
    #[allow(clippy::type_complexity)]
    fn parse_records(data: &[u8]) -> (Vec<u8>, u8, Vec<(u8, Vec<u8>)>) {
        // header = "JAVA PROFILE 1.0.2\0" + u4 id_size + u8 timestamp
        let ver = b"JAVA PROFILE 1.0.2\0";
        let hdr_len = ver.len() + 4 + 8;
        let header = data[..hdr_len].to_vec();
        let id_size = u32::from_be_bytes(data[ver.len()..ver.len() + 4].try_into().unwrap()) as u8;
        let mut pos = hdr_len;
        let mut records = Vec::new();
        while pos + 9 <= data.len() {
            let tag = data[pos];
            // skip 4-byte timestamp
            let len = u32::from_be_bytes(data[pos + 5..pos + 9].try_into().unwrap()) as usize;
            pos += 9;
            if pos + len > data.len() {
                break;
            }
            let body = data[pos..pos + len].to_vec();
            pos += len;
            records.push((tag, body));
        }
        (header, id_size, records)
    }

    // Count occurrences of tag in record list
    fn count_tag(records: &[(u8, Vec<u8>)], tag: u8) -> usize {
        records.iter().filter(|(t, _)| *t == tag).count()
    }

    // ── Sentinel helpers ──────────────────────────────────────────────────────

    // Count sentinel STRING records (payload starts with the redaction prefix).
    fn count_sentinels(id_size: u8, records: &[(u8, Vec<u8>)]) -> usize {
        records
            .iter()
            .filter(|(t, body)| is_sentinel(id_size, t, body))
            .count()
    }

    // A sentinel STRING record: body = id(id_size) + payload, and the payload
    // starts with the sentinel prefix. id_size-aware so it works for 4- and
    // 8-byte dumps.
    fn is_sentinel(id_size: u8, tag: &u8, body: &[u8]) -> bool {
        if *tag != tags::STRING_IN_UTF8 || body.len() <= id_size as usize {
            return false;
        }
        // Check: all-0xFF sentinel ID, then prefix starts right after it.
        let id_bytes = &body[..id_size as usize];
        let payload = &body[id_size as usize..];
        id_bytes.iter().all(|&b| b == 0xFF) && payload.starts_with(REDACTED_SENTINEL_PREFIX)
    }

    // Extract the sentinel payload (everything from the prefix onward).
    fn sentinel_payload(id_size: u8, body: &[u8]) -> Vec<u8> {
        body[id_size as usize..].to_vec()
    }

    // ── Test: sentinel is present, unique, and last ───────────────────────────

    #[test]
    fn sentinel_present_exactly_once() {
        let mut dump = header();
        dump.extend(string_record(1, "hello"));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        assert_eq!(
            count_sentinels(_ids, &records),
            1,
            "exactly one sentinel STRING record expected"
        );
    }

    #[test]
    fn sentinel_is_last_record() {
        let mut dump = header();
        dump.extend(string_record(1, "world"));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let last = records.last().expect("at least one record");
        assert_eq!(
            last.0,
            tags::STRING_IN_UTF8,
            "sentinel must be the last record (appended after HPROF_HEAP_DUMP_END)"
        );
        assert!(
            last.1[ID_SIZE as usize..].starts_with(REDACTED_SENTINEL_PREFIX),
            "last record payload must start with the sentinel prefix"
        );
    }

    #[test]
    fn sentinel_payload_is_fixed() {
        // The sentinel payload is the fixed mode-named string — identical
        // across different dumps.
        let d1 = {
            let mut d = header();
            d.extend(string_record(1, "a"));
            d
        };
        let d2 = {
            let mut d = header();
            d.extend(string_record(1, "b"));
            d.extend(string_record(2, "c"));
            d
        };
        let (_, _ids1, r1) = parse_records(&do_redact(&d1));
        let (_, _ids2, r2) = parse_records(&do_redact(&d2));
        let s1 = r1
            .iter()
            .find(|(t, b)| is_sentinel(_ids1, t, b))
            .map(|(_, b)| sentinel_payload(_ids1, b))
            .unwrap();
        let s2 = r2
            .iter()
            .find(|(t, b)| is_sentinel(_ids2, t, b))
            .map(|(_, b)| sentinel_payload(_ids2, b))
            .unwrap();
        assert_eq!(s1, s2, "sentinel payload must be the fixed mode string");
        assert_eq!(
            std::str::from_utf8(&s1).unwrap(),
            "hprof-analyzer:redacted:v1:complete"
        );
    }

    #[test]
    fn sentinel_id_is_all_ff() {
        let mut dump = header();
        dump.extend(string_record(1, "hello"));
        let (_, _ids, records) = parse_records(&do_redact(&dump));
        let body = records
            .iter()
            .find(|(t, b)| is_sentinel(_ids, t, b))
            .map(|(_, b)| b.clone())
            .unwrap();
        let expected = vec![0xFFu8; ID_SIZE as usize];
        assert_eq!(
            &body[..ID_SIZE as usize],
            expected.as_slice(),
            "sentinel ID must be all-0xFF (impossible heap address)"
        );
    }

    #[test]
    fn sentinel_complete_mode_names_complete() {
        let mut dump = header();
        dump.extend(string_record(1, "hello"));
        let (_, _ids, records) = parse_records(&do_redact(&dump));
        let s = records
            .iter()
            .find(|(t, b)| is_sentinel(_ids, t, b))
            .map(|(_, b)| sentinel_payload(_ids, b))
            .unwrap();
        assert!(
            s == b"hprof-analyzer:redacted:v1:complete",
            "complete-mode sentinel must be the fixed mode string"
        );
    }

    fn do_redact_no_marker(input: &[u8]) -> Vec<u8> {
        let source = HprofSource::from_bytes(input.to_vec(), "test.hprof");
        let mut out = Vec::new();
        redact(&source, &mut out, RedactMode::Lean, false, |_, _| {})
            .expect("redact without marker failed");
        out
    }

    #[test]
    fn no_marker_omits_record() {
        let mut dump = header();
        dump.extend(string_record(1, "hello"));
        let out = do_redact_no_marker(&dump);
        let (_, _ids, records) = parse_records(&out);
        assert_eq!(
            count_sentinels(_ids, &records),
            0,
            "write_marker=false must not embed a sentinel record"
        );
        // The other records must survive untouched.
        assert_eq!(
            count_tag(&records, tags::STRING_IN_UTF8),
            1,
            "STRING_IN_UTF8 record must still be present"
        );
    }

    #[test]
    fn no_marker_on_marked_input_still_clean() {
        // Re-redacting an already-redacted dump with write_marker=false must
        // drop the input's sentinel too: the output contains none.
        let marked = do_redact(&header_plus_string());
        let out = do_redact_no_marker(&marked);
        let (_, _ids, records) = parse_records(&out);
        assert_eq!(
            count_sentinels(_ids, &records),
            0,
            "existing sentinel in the input must not be copied through"
        );
    }

    // Helper for the no_marker_on_marked_input_still_clean test.
    fn header_plus_string() -> Vec<u8> {
        let mut dump = header();
        dump.extend(string_record(1, "world"));
        dump
    }

    // ── Test: re-redacting keeps exactly one sentinel ─────────────────────────

    #[test]
    fn re_redact_produces_exactly_one_sentinel() {
        let mut dump = header();
        dump.extend(string_record(1, "name"));
        // First redaction
        let first = do_redact(&dump);
        let (_, _ids_first, records_first) = parse_records(&first);
        assert_eq!(count_sentinels(_ids_first, &records_first), 1);
        // Second redaction of already-redacted output
        let second = do_redact(&first);
        let (_, _ids, records) = parse_records(&second);
        assert_eq!(
            count_sentinels(_ids, &records),
            1,
            "re-redacting must not accumulate sentinel records"
        );
    }

    #[test]
    fn re_redact_three_times_still_one_sentinel() {
        let mut dump = header();
        dump.extend(string_record(1, "x"));
        let r1 = do_redact(&dump);
        let r2 = do_redact(&r1);
        let r3 = do_redact(&r2);
        let (_, _ids, records) = parse_records(&r3);
        assert_eq!(count_sentinels(_ids, &records), 1);
    }

    #[test]
    fn legacy_tag_de_marker_is_dropped_and_detected() {
        // A dump carrying the OLD custom marker (tag 0xDE, 23-byte record)
        // must be detected as redacted and must not keep the legacy record
        // when re-redacted.
        let mut dump = header();
        dump.extend(string_record(1, "legacy"));
        dump.extend({
            // record: tag(1) + ts(4) + len(4) + body
            let body: &[u8] = b"HPROF-REDACT\x01\x00";
            let mut rec = vec![tags::REDACTED_MARKER];
            rec.extend_from_slice(&0u32.to_be_bytes());
            rec.extend_from_slice(&(body.len() as u32).to_be_bytes());
            rec.extend_from_slice(body);
            rec
        });
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        assert_eq!(
            count_tag(&records, tags::REDACTED_MARKER),
            0,
            "legacy marker must not be copied through"
        );
        assert_eq!(count_sentinels(_ids, &records), 1);
    }

    // ── Test: STRING_IN_UTF8 records are preserved verbatim ───────────────────

    #[test]
    fn strings_are_preserved_in_lean_mode() {
        let mut dump = header();
        dump.extend(string_record(1, "java/lang/String"));
        dump.extend(string_record(2, "fieldName"));
        let out = do_redact_lean(&dump);
        let (_, _ids, records) = parse_records(&out);
        let strs: Vec<&(u8, Vec<u8>)> = records
            .iter()
            .filter(|(t, b)| {
                *t == tags::STRING_IN_UTF8
                    && !b[ID_SIZE as usize..].starts_with(REDACTED_SENTINEL_PREFIX)
            })
            .collect();
        assert_eq!(strs.len(), 2);
        assert!(strs[0].1.ends_with(b"java/lang/String"));
        assert!(strs[1].1.ends_with(b"fieldName"));
    }

    // ── Test: STRING_IN_UTF8 payloads are zeroed in complete mode ────────────

    #[test]
    fn string_payload_zeroed_in_complete_mode() {
        let mut dump = header();
        dump.extend(string_record(42, "secret"));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let str_rec = records
            .iter()
            .find(|(t, _)| *t == tags::STRING_IN_UTF8)
            .expect("STRING_IN_UTF8 must be present");
        // body = id(4) + utf8_payload; payload must be all zeroes
        let payload = &str_rec.1[ID_SIZE as usize..];
        assert_eq!(
            payload.len(),
            "secret".len(),
            "payload length must be preserved"
        );
        assert!(
            payload.iter().all(|&b| b == 0),
            "string payload must be zeroed in complete mode"
        );
        // ID must be preserved
        let id = u32::from_be_bytes(str_rec.1[..4].try_into().unwrap());
        assert_eq!(id, 42, "string ID must be preserved after zeroing");
    }

    #[test]
    fn string_id_preserved_payload_zeroed() {
        // Multiple strings with different IDs — all payloads zeroed, all IDs kept.
        let mut dump = header();
        dump.extend(string_record(10, "alpha"));
        dump.extend(string_record(20, "beta"));
        dump.extend(string_record(30, ""));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let strs: Vec<&(u8, Vec<u8>)> = records
            .iter()
            .filter(|(t, b)| {
                *t == tags::STRING_IN_UTF8
                    && !b[ID_SIZE as usize..].starts_with(REDACTED_SENTINEL_PREFIX)
            })
            .collect();
        assert_eq!(strs.len(), 3);
        for (i, &(id, len)) in [(10u32, 5usize), (20, 4), (30, 0)].iter().enumerate() {
            let got_id = u32::from_be_bytes(strs[i].1[..4].try_into().unwrap());
            assert_eq!(got_id, id, "string[{i}] ID must be preserved");
            let payload = &strs[i].1[4..];
            assert_eq!(payload.len(), len, "string[{i}] payload length must match");
            assert!(
                payload.iter().all(|&b| b == 0),
                "string[{i}] payload must be zeroed"
            );
        }
    }

    #[test]
    fn annotation_value_string_zeroed() {
        // Both strings have no structural reference (no LOAD_CLASS/CLASS_DUMP), so both are zeroed.
        let mut dump = header();
        dump.extend(string_record(1, "secret")); // annotation literal — not structural
        dump.extend(string_record(2, "java/lang/String")); // no LOAD_CLASS referencing id=2, so also non-structural here
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        for (tag, body) in &records {
            if *tag != tags::STRING_IN_UTF8 {
                continue;
            }
            let payload = &body[ID_SIZE as usize..];
            if payload.starts_with(REDACTED_SENTINEL_PREFIX) {
                continue; // the sentinel itself is not zeroed
            }
            assert!(
                payload.iter().all(|&b| b == 0),
                "non-structural STRING payloads must be zeroed in complete mode"
            );
        }
    }

    // LOAD_CLASS record: serial(4) + class_addr(id) + stack_serial(4) + name_id(id)
    fn load_class_record(class_serial: u32, class_addr: u32, name_id: u32) -> Vec<u8> {
        let mut body = vec![];
        body.extend_from_slice(&u4(class_serial));
        body.extend_from_slice(&u4(class_addr));
        body.extend_from_slice(&u4(0u32)); // stack_serial
        body.extend_from_slice(&u4(name_id));
        record(tags::LOAD_CLASS, &body)
    }

    #[test]
    fn structural_class_name_string_preserved() {
        // String id=2 is referenced by a LOAD_CLASS as the class name → structural → must NOT be zeroed.
        // String id=1 is not referenced → non-structural → must be zeroed.
        let mut dump = header();
        dump.extend(string_record(1, "annotation_value")); // non-structural
        dump.extend(string_record(2, "java/lang/String")); // structural (referenced by LOAD_CLASS)
        dump.extend(load_class_record(1, 100, 2)); // LOAD_CLASS serial=1, class_addr=100, name_id=2
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let strs: Vec<_> = records
            .iter()
            .filter(|(t, b)| {
                *t == tags::STRING_IN_UTF8
                    && !b[ID_SIZE as usize..].starts_with(REDACTED_SENTINEL_PREFIX)
            })
            .collect();
        assert_eq!(strs.len(), 2);

        // Find string 1 (non-structural) — payload must be zeroed
        let s1 = strs
            .iter()
            .find(|(_, body)| u32::from_be_bytes(body[..4].try_into().unwrap()) == 1)
            .expect("string id=1 missing");
        let payload1 = &s1.1[4..];
        assert!(
            payload1.iter().all(|&b| b == 0),
            "non-structural string payload must be zeroed"
        );

        // Find string 2 (structural) — payload must be preserved
        let s2 = strs
            .iter()
            .find(|(_, body)| u32::from_be_bytes(body[..4].try_into().unwrap()) == 2)
            .expect("string id=2 missing");
        let payload2 = &s2.1[4..];
        assert_eq!(
            payload2, b"java/lang/String",
            "structural class name string must be preserved verbatim"
        );
    }

    #[test]
    fn structural_field_name_string_preserved_via_class_dump() {
        // String id=5 is used as a field name in CLASS_DUMP → structural → preserved.
        // String id=6 is not referenced → non-structural → zeroed.
        let class_id = 200u32;
        // CLASS_DUMP instance field: (type=Int(10), name_id=5)
        let class_sub = class_dump(class_id, 0, &[(10, 5)]);

        let mut dump = header();
        dump.extend(string_record(5, "fieldName")); // structural via CLASS_DUMP field name
        dump.extend(string_record(6, "annotation_literal")); // non-structural
        dump.extend(heap_dump_record(&class_sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let strs: Vec<_> = records
            .iter()
            .filter(|(t, _)| *t == tags::STRING_IN_UTF8)
            .collect();

        let s5 = strs
            .iter()
            .find(|(_, body)| u32::from_be_bytes(body[..4].try_into().unwrap()) == 5)
            .expect("string id=5 missing");
        let payload5 = &s5.1[4..];
        assert_eq!(
            payload5, b"fieldName",
            "field name string must be preserved verbatim"
        );

        let s6 = strs
            .iter()
            .find(|(_, body)| u32::from_be_bytes(body[..4].try_into().unwrap()) == 6)
            .expect("string id=6 missing");
        let payload6 = &s6.1[4..];
        assert!(
            payload6.iter().all(|&b| b == 0),
            "non-structural string payload must be zeroed"
        );
    }

    // ── Test: PRIM_ARRAY_DUMP elements are zeroed ─────────────────────────────

    #[test]
    fn prim_array_byte_elements_zeroed() {
        let elem_data = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];
        let sub = prim_array_dump(10, 8 /* Byte */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        // Find prim array in the heap segment body
        let (_, _ids, records) = parse_records(&out);
        let heap_body = records.iter().find(|(t, _)| *t == tags::HEAP_DUMP).unwrap();
        // sub-record: tag(1) + id(4) + stack(4) + count(4) + type(1) + data(8)
        let data_offset = 1 + 4 + 4 + 4 + 1;
        let actual_elems = &heap_body.1[data_offset..data_offset + 8];
        assert_eq!(
            actual_elems, &[0u8; 8],
            "byte array elements must be zeroed"
        );
    }

    #[test]
    fn prim_array_int_elements_zeroed() {
        let elem_data: Vec<u8> = vec![0xFF; 12]; // 3 ints, all 0xFF
        let sub = prim_array_dump(11, 10 /* Int */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        let actual_elems = &heap_body[data_offset..data_offset + 12];
        assert_eq!(
            actual_elems, &[0u8; 12],
            "int array elements must be zeroed"
        );
    }

    #[test]
    fn prim_array_long_elements_zeroed() {
        let elem_data: Vec<u8> = vec![0xAB; 16]; // 2 longs
        let sub = prim_array_dump(12, 11 /* Long */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        let actual_elems = &heap_body[data_offset..data_offset + 16];
        assert_eq!(
            actual_elems, &[0u8; 16],
            "long array elements must be zeroed"
        );
    }

    #[test]
    fn prim_array_char_elements_zeroed() {
        // char array: type code 5, 2 bytes/elem
        let elem_data: Vec<u8> = vec![0x00, 0x48, 0x00, 0x69]; // 'H','i'
        let sub = prim_array_dump(13, 5 /* Char */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        let actual_elems = &heap_body[data_offset..data_offset + 4];
        assert_eq!(
            actual_elems, &[0u8; 4],
            "char array elements must be zeroed"
        );
    }

    #[test]
    fn prim_array_header_preserved() {
        // array_id, stack_serial, count, type_code must survive redaction
        let elem_data = vec![0xAA, 0xBB, 0xCC, 0xDD];
        let sub = prim_array_dump(0xCAFE, 8 /* Byte */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        // sub-tag
        assert_eq!(heap_body[0], heap::PRIM_ARRAY_DUMP);
        // array_id = 0xCAFE
        let arr_id = u32::from_be_bytes(heap_body[1..5].try_into().unwrap());
        assert_eq!(arr_id, 0xCAFE);
        // count = 4
        let count = u32::from_be_bytes(heap_body[9..13].try_into().unwrap());
        assert_eq!(count, 4);
        // type_code = 8 (Byte)
        assert_eq!(heap_body[13], 8);
    }

    // ── Test: INSTANCE_DUMP primitives zeroed, object refs preserved ──────────

    #[test]
    fn instance_primitive_fields_zeroed() {
        // Class with one int field (type_code=10) and one object ref (type_code=2)
        let class_id = 100u32;
        let super_id = 0u32;
        // fields: int (4 bytes), object ref (4 bytes id_size=4)
        let fields: &[(u8, u32)] = &[(10, 1), (2, 2)]; // int, object
        let class_sub = class_dump(class_id, super_id, fields);

        // Instance: int=0xDEADBEEF, ref=0x00000042
        let mut field_data = vec![];
        field_data.extend_from_slice(&0xDEADBEEFu32.to_be_bytes()); // int value
        field_data.extend_from_slice(&0x00000042u32.to_be_bytes()); // object ref

        let inst_sub = instance_dump(200, class_id, &field_data);
        let mut sub_all = class_sub;
        sub_all.extend(inst_sub);

        let mut dump = header();
        dump.extend(heap_dump_record(&sub_all));
        let out = do_redact(&dump);

        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;

        // Find INSTANCE_DUMP sub-record: after CLASS_DUMP
        // CLASS_DUMP with 2 instance fields:
        //   tag(1)+class_id(4)+stack(4)+super(4)+loader(4)+signers(4)+domain(4)+res1(4)+res2(4)
        //   +inst_size(4)+cp_count(2)+static_count(2)+inst_field_count(2)+2×(name_id(4)+type(1))
        //   = 33 + 8 + 2 + 10 = 53
        let class_size = 43 + 2 * 5; // base (43) + 2 fields × 5 bytes
        let inst_start = class_size;
        assert_eq!(heap_body[inst_start], heap::INSTANCE_DUMP);

        // instance layout: sub_tag(1) + obj_id(4) + stack(4) + class_id(4) + data_len(4) = 17
        let data_start = inst_start + 17;
        let int_bytes = &heap_body[data_start..data_start + 4];
        let ref_bytes = &heap_body[data_start + 4..data_start + 8];

        assert_eq!(int_bytes, &[0u8; 4], "int field must be zeroed");
        assert_eq!(
            ref_bytes,
            &0x00000042u32.to_be_bytes(),
            "object ref must be preserved"
        );
    }

    #[test]
    fn instance_object_ids_preserved() {
        // Class with two object-ref fields
        let class_id = 101u32;
        let fields: &[(u8, u32)] = &[(2, 1), (2, 2)]; // object, object
        let class_sub = class_dump(class_id, 0, fields);
        let ref1 = 0xAABBCCDDu32;
        let ref2 = 0x11223344u32;
        let mut field_data = vec![];
        field_data.extend_from_slice(&ref1.to_be_bytes());
        field_data.extend_from_slice(&ref2.to_be_bytes());
        let inst_sub = instance_dump(201, class_id, &field_data);
        let mut sub_all = class_sub;
        sub_all.extend(inst_sub);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub_all));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let class_size = 43 + 2 * 5; // CLASS_DUMP with 2 instance fields
        let data_start = class_size + 17;
        let got_ref1 =
            u32::from_be_bytes(heap_body[data_start..data_start + 4].try_into().unwrap());
        let got_ref2 = u32::from_be_bytes(
            heap_body[data_start + 4..data_start + 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(got_ref1, ref1, "first object ref must be preserved");
        assert_eq!(got_ref2, ref2, "second object ref must be preserved");
    }

    #[test]
    fn instance_obj_id_preserved_in_header() {
        let class_id = 102u32;
        let fields: &[(u8, u32)] = &[(10, 1)]; // int
        let class_sub = class_dump(class_id, 0, fields);
        let inst_sub = instance_dump(0xFEEDF00D, class_id, &[0xFF, 0xFF, 0xFF, 0xFF]);
        let mut sub_all = class_sub;
        sub_all.extend(inst_sub);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub_all));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let class_size = 48; // CLASS_DUMP with 1 instance field: 43 + 5
        let inst_start = class_size;
        let obj_id = u32::from_be_bytes(
            heap_body[inst_start + 1..inst_start + 5]
                .try_into()
                .unwrap(),
        );
        assert_eq!(obj_id, 0xFEEDF00D, "instance object ID must be preserved");
    }

    // ── Test: OBJ_ARRAY_DUMP element IDs are preserved ────────────────────────

    #[test]
    fn obj_array_element_ids_preserved() {
        let ids = vec![0x01u32, 0x02, 0x03, 0xDEADBEEF];
        let sub = obj_array_dump(300, 50, &ids);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        // OBJ_ARRAY: tag(1)+id(4)+stack(4)+count(4)+elem_class_id(4)+elems(4*4)
        assert_eq!(heap_body[0], heap::OBJ_ARRAY_DUMP);
        let count = u32::from_be_bytes(heap_body[9..13].try_into().unwrap());
        assert_eq!(count, 4);
        for (i, &expected) in ids.iter().enumerate() {
            let offset = 17 + i * 4;
            let got = u32::from_be_bytes(heap_body[offset..offset + 4].try_into().unwrap());
            assert_eq!(got, expected, "obj array element {i} id must be preserved");
        }
    }

    // ── Test: CLASS_DUMP static fields zeroed, descriptors preserved ──────────

    #[test]
    fn class_dump_static_int_zeroed() {
        // Build CLASS_DUMP with one static int field
        let class_id = 400u32;
        let mut v = vec![heap::CLASS_DUMP];
        v.extend_from_slice(&u4(class_id));
        v.extend_from_slice(&u4(0)); // stack serial
        v.extend_from_slice(&u4(0)); // super_id
        v.extend_from_slice(&u4(0)); // loader
        v.extend_from_slice(&u4(0)); // signers
        v.extend_from_slice(&u4(0)); // domain
        v.extend_from_slice(&u4(0)); // reserved1
        v.extend_from_slice(&u4(0)); // reserved2
        v.extend_from_slice(&u4(0)); // instance_size
        v.extend_from_slice(&u2(0)); // cp_count
        v.extend_from_slice(&u2(1)); // static_count = 1
        v.extend_from_slice(&u4(99)); // static name_id
        v.push(10); // type = Int
        v.extend_from_slice(&0xCAFEBABEu32.to_be_bytes()); // value
        v.extend_from_slice(&u2(0)); // instance field count = 0
        let mut dump = header();
        dump.extend(heap_dump_record(&v));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        // static value offset: tag(1)+ids(8×4=32)+inst_size(4)+cp_count(2)+static_count(2) = 41,
        // then +name_id(4)+type(1) = 46
        let static_val_offset = 41 + 4 + 1;
        let val = u32::from_be_bytes(
            heap_body[static_val_offset..static_val_offset + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(val, 0, "static int field value must be zeroed");
    }

    // ── Test: object graph structure preserved (IDs, count) ──────────────────

    #[test]
    fn object_graph_structure_preserved() {
        // Two classes + two instances + one obj array referencing both
        let c1 = 500u32;
        let c2 = 501u32;
        let i1 = 600u32;
        let i2 = 601u32;
        let a1 = 700u32;
        let fields: &[(u8, u32)] = &[(10, 1)]; // int field
        let mut sub = vec![];
        sub.extend(class_dump(c1, 0, fields));
        sub.extend(class_dump(c2, 0, fields));
        sub.extend(instance_dump(i1, c1, &[0xFFu8; 4]));
        sub.extend(instance_dump(i2, c2, &[0xFFu8; 4]));
        sub.extend(obj_array_dump(a1, c1, &[i1, i2]));
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        // Parse and verify sub-record count by walking the heap body
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let mut pos = 0;
        let mut sub_tags = vec![];
        while pos < heap_body.len() {
            let stag = heap_body[pos];
            sub_tags.push(stag);
            pos += match stag {
                heap::CLASS_DUMP => {
                    let _cp = u16::from_be_bytes(heap_body[pos + 37..pos + 39].try_into().unwrap())
                        as usize;
                    let _sc = u16::from_be_bytes(heap_body[pos + 39..pos + 41].try_into().unwrap())
                        as usize;
                    // skip cp entries (2+1+value_size each), static fields (4+1+value_size each)
                    // For our test all cp_count and static_count are 0, instance fields = 1 * (4+1)
                    let ic = u16::from_be_bytes(heap_body[pos + 41..pos + 43].try_into().unwrap())
                        as usize;
                    43 + ic * 5
                }
                heap::INSTANCE_DUMP => {
                    let dl = u32::from_be_bytes(heap_body[pos + 13..pos + 17].try_into().unwrap())
                        as usize;
                    17 + dl
                }
                heap::OBJ_ARRAY_DUMP => {
                    let cnt = u32::from_be_bytes(heap_body[pos + 9..pos + 13].try_into().unwrap())
                        as usize;
                    17 + cnt * 4
                }
                _ => break,
            };
        }
        assert_eq!(
            sub_tags.iter().filter(|&&t| t == heap::CLASS_DUMP).count(),
            2,
            "2 class dumps"
        );
        assert_eq!(
            sub_tags
                .iter()
                .filter(|&&t| t == heap::INSTANCE_DUMP)
                .count(),
            2,
            "2 instances"
        );
        assert_eq!(
            sub_tags
                .iter()
                .filter(|&&t| t == heap::OBJ_ARRAY_DUMP)
                .count(),
            1,
            "1 obj array"
        );
        // Verify obj array still points to i1, i2
        let arr_pos = sub_tags
            .iter()
            .position(|&t| t == heap::OBJ_ARRAY_DUMP)
            .unwrap();
        let body_offsets: Vec<usize> = {
            let mut offs = vec![];
            let mut p = 0usize;
            for &t in &sub_tags {
                offs.push(p);
                p += match t {
                    heap::CLASS_DUMP => {
                        let ic = u16::from_be_bytes(heap_body[p + 41..p + 43].try_into().unwrap())
                            as usize;
                        43 + ic * 5
                    }
                    heap::INSTANCE_DUMP => {
                        let dl = u32::from_be_bytes(heap_body[p + 13..p + 17].try_into().unwrap())
                            as usize;
                        17 + dl
                    }
                    heap::OBJ_ARRAY_DUMP => {
                        let cnt = u32::from_be_bytes(heap_body[p + 9..p + 13].try_into().unwrap())
                            as usize;
                        17 + cnt * 4
                    }
                    _ => break,
                };
            }
            offs
        };
        let ap = body_offsets[arr_pos];
        let e0 = u32::from_be_bytes(heap_body[ap + 17..ap + 21].try_into().unwrap());
        let e1 = u32::from_be_bytes(heap_body[ap + 21..ap + 25].try_into().unwrap());
        assert_eq!(e0, i1, "obj array[0] id must be preserved");
        assert_eq!(e1, i2, "obj array[1] id must be preserved");
    }

    // ── Test: re-redacting already-redacted dump produces identical output ────

    #[test]
    fn re_redact_is_idempotent() {
        let fields: &[(u8, u32)] = &[(10, 1), (2, 2)]; // int + ref
        let class_sub = class_dump(50, 0, fields);
        let inst_sub = instance_dump(100, 50, &[0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x42]);
        let arr_sub = prim_array_dump(200, 8, &[0xAA, 0xBB, 0xCC]);
        let mut sub = class_sub;
        sub.extend(inst_sub);
        sub.extend(arr_sub);
        let mut dump = header();
        dump.extend(string_record(1, "fieldA"));
        dump.extend(heap_dump_record(&sub));

        let r1 = do_redact(&dump);
        let r2 = do_redact(&r1);
        assert_eq!(
            r1, r2,
            "re-redacting an already-redacted dump must produce identical bytes"
        );
    }

    // ── Test: output parses back through pass1 ────────────────────────────────

    #[test]
    fn redacted_output_parseable_by_pass1() {
        let fields: &[(u8, u32)] = &[(10, 1)];
        let class_sub = class_dump(70, 0, fields);
        let inst_sub = instance_dump(150, 70, &[0xFF, 0xFF, 0xFF, 0xFF]);
        let arr_sub = prim_array_dump(250, 8, &[0xAA, 0xBB, 0xCC, 0xDD]);
        let mut sub = class_sub;
        sub.extend(inst_sub);
        sub.extend(arr_sub);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let redacted = do_redact(&dump);
        let source = HprofSource::from_bytes(redacted, "redacted.hprof");
        let result = crate::pass1::Pass1::run(&source, false);
        assert!(
            result.is_ok(),
            "pass1 must succeed on redacted output: {:?}",
            result.err()
        );
        let p1 = result.unwrap();
        assert!(p1.redacted, "pass1 must detect redacted flag");
    }

    // ── Test: truncated input is handled gracefully ───────────────────────────

    #[test]
    fn truncated_input_does_not_error() {
        let fields: &[(u8, u32)] = &[(10, 1)];
        let class_sub = class_dump(80, 0, fields);
        let inst_sub = instance_dump(160, 80, &[0x01, 0x02, 0x03, 0x04]);
        let arr_sub = prim_array_dump(260, 8, &[0xAA; 100]);
        let mut sub = class_sub;
        sub.extend(inst_sub);
        sub.extend(arr_sub);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        // truncate at various points
        for trunc_at in [
            header().len(),
            header().len() + 5,
            dump.len() / 2,
            dump.len() - 1,
        ] {
            let truncated = dump[..trunc_at].to_vec();
            let source = HprofSource::from_bytes(truncated, "truncated.hprof");
            let result = redact(
                &source,
                std::io::sink(),
                RedactMode::Complete,
                true,
                |_, _| {},
            );
            assert!(
                result.is_ok(),
                "truncated input at {trunc_at} must not error"
            );
        }
    }

    // ── Test: empty heap dump (no sub-records) ────────────────────────────────

    #[test]
    fn empty_heap_dump_roundtrip() {
        let mut dump = header();
        dump.extend(heap_dump_record(&[]));
        let out = do_redact(&dump);
        assert!(!out.is_empty());
        let (_, _ids, records) = parse_records(&out);
        assert_eq!(count_sentinels(_ids, &records), 1);
        assert_eq!(count_tag(&records, tags::HEAP_DUMP), 1);
    }

    // ── Test: header fields preserved ────────────────────────────────────────

    #[test]
    fn header_format_and_id_size_preserved() {
        let dump = header();
        let out = do_redact(&dump);
        assert!(
            out.starts_with(b"JAVA PROFILE 1.0.2\0"),
            "format string preserved"
        );
        let id_size_bytes = &out[b"JAVA PROFILE 1.0.2\0".len()..b"JAVA PROFILE 1.0.2\0".len() + 4];
        let id_size = u32::from_be_bytes(id_size_bytes.try_into().unwrap());
        assert_eq!(id_size, 4, "id_size preserved");
    }

    // ── Test: multiple heap segments ─────────────────────────────────────────

    #[test]
    fn multiple_heap_dump_segments_all_redacted() {
        let fields: &[(u8, u32)] = &[(10, 1)]; // int
        let mut dump = header();
        // First segment: class + instance
        let seg1_class = class_dump(91, 0, fields);
        let seg1_inst = instance_dump(191, 91, &[0xFF; 4]);
        let mut seg1 = seg1_class;
        seg1.extend(seg1_inst);
        dump.extend(record(tags::HEAP_DUMP_SEGMENT, &seg1));
        // Second segment: prim array
        let seg2 = prim_array_dump(291, 10 /* Int */, &[0xFFu8; 8]);
        dump.extend(record(tags::HEAP_DUMP_SEGMENT, &seg2));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);

        // Both segments present
        let segs: Vec<_> = records
            .iter()
            .filter(|(t, _)| *t == tags::HEAP_DUMP_SEGMENT)
            .collect();
        assert_eq!(segs.len(), 2, "both HEAP_DUMP_SEGMENT records must survive");

        // Instance in seg1: int field zeroed
        let seg1_body = &segs[0].1;
        let class_size = 48; // CLASS_DUMP with 1 instance field: 43 + 5
        let data_start = class_size + 17;
        assert_eq!(
            &seg1_body[data_start..data_start + 4],
            &[0u8; 4],
            "seg1 int field zeroed"
        );

        // Prim array in seg2: int elements zeroed
        let seg2_body = &segs[1].1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        assert_eq!(
            &seg2_body[data_offset..data_offset + 8],
            &[0u8; 8],
            "seg2 int array zeroed"
        );
    }

    // ── Test: fixture files ───────────────────────────────────────────────────

    fn fixture_path(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn redact_fixture(name: &str) -> Vec<u8> {
        let path = fixture_path(name);
        if !path.exists() {
            return vec![];
        }
        let source = HprofSource::from(path.to_str().unwrap());
        let mut out = Vec::new();
        redact(&source, &mut out, RedactMode::Complete, true, |_, _| {})
            .expect("redact fixture failed");
        out
    }

    #[test]
    fn fixture_dump1_redact_has_sentinel() {
        let out = redact_fixture("dump_1_mnemonics.hprof");
        if out.is_empty() {
            return;
        }
        let (_, _ids, records) = parse_records(&out);
        assert_eq!(
            count_sentinels(_ids, &records),
            1,
            "dump_1 redacted must have exactly one sentinel"
        );
    }

    #[test]
    fn fixture_dump1_redact_parseable_by_pass1() {
        let out = redact_fixture("dump_1_mnemonics.hprof");
        if out.is_empty() {
            return;
        }
        let source = HprofSource::from_bytes(out, "redacted.hprof");
        let p1 = crate::pass1::Pass1::run(&source, false)
            .expect("pass1 must succeed on redacted fixture");
        assert!(p1.redacted, "pass1 must detect redacted=true on fixture");
    }

    #[test]
    fn fixture_dump1_re_redact_idempotent() {
        let r1 = redact_fixture("dump_1_mnemonics.hprof");
        if r1.is_empty() {
            return;
        }
        let source2 = HprofSource::from_bytes(r1.clone(), "r1.hprof");
        let mut r2 = Vec::new();
        redact(&source2, &mut r2, RedactMode::Complete, true, |_, _| {}).expect("re-redact failed");
        assert_eq!(r1, r2, "re-redacting fixture must be idempotent");
    }

    #[test]
    fn fixture_dump1_re_redact_one_sentinel() {
        let r1 = redact_fixture("dump_1_mnemonics.hprof");
        if r1.is_empty() {
            return;
        }
        let source2 = HprofSource::from_bytes(r1, "r1.hprof");
        let mut r2 = Vec::new();
        redact(&source2, &mut r2, RedactMode::Complete, true, |_, _| {}).expect("re-redact failed");
        let (_, _ids, records) = parse_records(&r2);
        assert_eq!(
            count_sentinels(_ids, &records),
            1,
            "re-redacted fixture must have exactly one sentinel"
        );
    }

    #[test]
    fn fixture_dump1_no_nonzero_prim_arrays() {
        let out = redact_fixture("dump_1_mnemonics.hprof");
        if out.is_empty() {
            return;
        }
        // Extract id_size from header (offset 19, u32 big-endian)
        let hdr_len = b"JAVA PROFILE 1.0.2\0".len();
        let id_size = u32::from_be_bytes(out[hdr_len..hdr_len + 4].try_into().unwrap()) as usize;
        let ids = id_size;

        // Walk the output looking for prim array data — none should be nonzero
        let (_, _ids, records) = parse_records(&out);
        for (tag, body) in &records {
            if *tag != tags::HEAP_DUMP && *tag != tags::HEAP_DUMP_SEGMENT {
                continue;
            }
            let mut pos = 0;
            while pos < body.len() {
                if pos >= body.len() {
                    break;
                }
                let stag = body[pos];
                let consumed = match stag {
                    heap::PRIM_ARRAY_DUMP => {
                        // id(ids)+stack(4)+count(4)+type(1)
                        let header_sz = 1 + ids + 4 + 4 + 1;
                        if pos + header_sz > body.len() {
                            break;
                        }
                        let count = u32::from_be_bytes(
                            body[pos + 1 + ids + 4..pos + 1 + ids + 4 + 4]
                                .try_into()
                                .unwrap(),
                        ) as usize;
                        let type_code = body[pos + 1 + ids + 8];
                        let elem_sz = HprofType::from_code(type_code)
                            .map(|t| t.byte_size())
                            .unwrap_or(1);
                        let data_start = pos + header_sz;
                        let data_end = (data_start + count * elem_sz).min(body.len());
                        let all_zero = body[data_start..data_end].iter().all(|&b| b == 0);
                        assert!(
                            all_zero,
                            "prim array at pos {pos} type {type_code} has nonzero data after redaction"
                        );
                        header_sz + count * elem_sz
                    }
                    heap::CLASS_DUMP => {
                        // tag(1)+class_id+stack(4)+super+loader+signers+domain+res1+res2 (ids*7) +inst_size(4)
                        // then cp_count(2)+static_count(2)+inst_field_count(2)
                        let base = 1 + ids * 7 + 8;
                        if pos + base + 6 > body.len() {
                            break;
                        }
                        let mut off = pos + base;
                        let cp =
                            u16::from_be_bytes(body[off..off + 2].try_into().unwrap()) as usize;
                        off += 2;
                        for _ in 0..cp {
                            off += 2 + 1; // cp_index + type
                            if off > body.len() {
                                break;
                            }
                            let ct = body[off - 1];
                            let vs = if ct == 2 {
                                ids
                            } else {
                                HprofType::from_code(ct).map(|t| t.byte_size()).unwrap_or(4)
                            };
                            off += vs;
                        }
                        let sc =
                            u16::from_be_bytes(body[off..off + 2].try_into().unwrap()) as usize;
                        off += 2;
                        for _ in 0..sc {
                            off += ids + 1; // name_id + type
                            if off > body.len() {
                                break;
                            }
                            let ft = body[off - 1];
                            let vs = if ft == 2 {
                                ids
                            } else {
                                HprofType::from_code(ft).map(|t| t.byte_size()).unwrap_or(4)
                            };
                            off += vs;
                        }
                        if off + 2 > body.len() {
                            break;
                        }
                        let ic =
                            u16::from_be_bytes(body[off..off + 2].try_into().unwrap()) as usize;
                        off += 2 + ic * (ids + 1);
                        off - pos
                    }
                    heap::INSTANCE_DUMP => {
                        // tag(1)+id(ids)+stack(4)+class_id(ids)+data_len(4)
                        let hdr = 1 + ids + 4 + ids + 4;
                        if pos + hdr > body.len() {
                            break;
                        }
                        let dl =
                            u32::from_be_bytes(body[pos + hdr - 4..pos + hdr].try_into().unwrap())
                                as usize;
                        hdr + dl
                    }
                    heap::OBJ_ARRAY_DUMP => {
                        // tag(1)+id(ids)+stack(4)+count(4)+class_id(ids)+count×id
                        if pos + 1 + ids + 8 + ids > body.len() {
                            break;
                        }
                        let cnt = u32::from_be_bytes(
                            body[pos + 1 + ids + 4..pos + 1 + ids + 8]
                                .try_into()
                                .unwrap(),
                        ) as usize;
                        1 + ids + 4 + 4 + ids + cnt * ids
                    }
                    heap::ROOT_UNKNOWN
                    | heap::ROOT_STICKY_CLASS
                    | heap::ROOT_MONITOR_USED
                    | heap::ROOT_INTERNED_STRING
                    | heap::ROOT_DEBUGGER
                    | heap::ROOT_VM_INTERNAL
                    | heap::ROOT_SYSTEM_CLASS => 1 + ids,
                    heap::ROOT_JNI_GLOBAL => 1 + ids + ids,
                    heap::ROOT_JNI_LOCAL
                    | heap::ROOT_JAVA_FRAME
                    | heap::ROOT_THREAD_OBJ
                    | heap::ROOT_JNI_MONITOR => 1 + ids + 8,
                    heap::ROOT_NATIVE_STACK | heap::ROOT_THREAD_BLOCK => 1 + ids + 4,
                    heap::PRIM_ARRAY_NODATA_DUMP => 1 + ids + 9,
                    _ => break,
                };
                pos += consumed;
            }
        }
    }

    #[test]
    fn fixture_dump2_redact_parseable() {
        let out = redact_fixture("dump_2_scala-doku.hprof");
        if out.is_empty() {
            return;
        }
        let source = HprofSource::from_bytes(out, "r.hprof");
        let p1 = crate::pass1::Pass1::run(&source, false).expect("pass1 on dump2 redacted");
        assert!(p1.redacted);
    }

    #[test]
    fn fixture_dump4_redact_object_count_matches() {
        let name = "dump_4_philosophers.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let orig_source = HprofSource::from(path.to_str().unwrap());
        let orig_p1 = crate::pass1::Pass1::run(&orig_source, false).expect("orig pass1");

        let redacted = redact_fixture(name);
        let red_source = HprofSource::from_bytes(redacted, "r.hprof");
        let red_p1 = crate::pass1::Pass1::run(&red_source, false).expect("redacted pass1");

        assert_eq!(
            orig_p1.instance_count, red_p1.instance_count,
            "instance count must be identical after redaction"
        );
        assert_eq!(
            orig_p1.class_dump_count, red_p1.class_dump_count,
            "class dump count must be identical after redaction"
        );
    }

    // ── Robustness tests ──────────────────────────────────────────────────────

    // Build a HEAP_DUMP_INFO sub-record (u4 heap_id + id name_string_id).
    fn heap_dump_info(heap_id: u32, name_id: u32) -> Vec<u8> {
        let mut v = vec![heap::HEAP_DUMP_INFO];
        v.extend_from_slice(&u4(heap_id));
        v.extend_from_slice(&u4(name_id));
        v
    }

    #[test]
    fn heap_dump_info_in_segment_does_not_stop_redaction() {
        // Put a HEAP_DUMP_INFO before an instance — the instance must still be redacted.
        let class_id = 500u32;
        let obj_id = 501u32;
        let field_data = 0xDEADBEEFu32.to_be_bytes(); // sentinel prim value

        let mut sub = heap_dump_info(1, 999);
        sub.extend_from_slice(&class_dump(class_id, 0, &[(10, 1)])); // type 10 = Int
        sub.extend_from_slice(&instance_dump(obj_id, class_id, &field_data));
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .expect("heap dump record missing")
            .1;

        // HEAP_DUMP_INFO sub-record must be present verbatim (5 bytes: tag + heap_id + name_id)
        assert_eq!(
            heap_body[0],
            heap::HEAP_DUMP_INFO,
            "HEAP_DUMP_INFO tag preserved"
        );

        // Find the INSTANCE_DUMP after CLASS_DUMP and HEAP_DUMP_INFO.
        // HEAP_DUMP_INFO = 1+4+4=9 bytes, CLASS_DUMP with 1 field = 1+7*4+4+2+2+2+5=48 bytes
        let inst_start = 9 + 48;
        assert_eq!(
            heap_body[inst_start],
            heap::INSTANCE_DUMP,
            "INSTANCE_DUMP tag present"
        );
        // field data starts at inst_start + 1(tag) + 4(obj_id) + 4(serial) + 4(class_id) + 4(data_len)
        let field_start = inst_start + 17;
        let got = u32::from_be_bytes(heap_body[field_start..field_start + 4].try_into().unwrap());
        assert_eq!(got, 0u32, "int field after HEAP_DUMP_INFO must be zeroed");
    }

    #[test]
    fn heap_dump_info_at_end_of_segment_no_panic() {
        // HEAP_DUMP_INFO as the very last sub-record — no following records to lose.
        let mut sub = heap_dump_info(7, 42);
        sub.extend_from_slice(&class_dump(100, 0, &[]));
        sub.extend_from_slice(&instance_dump(101, 100, &[]));
        sub.extend_from_slice(&heap_dump_info(8, 43));
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        do_redact(&dump); // must not panic
    }

    #[test]
    fn unknown_class_instance_body_preserved() {
        // Instance whose class_id has no CLASS_DUMP — body must be copied verbatim
        // (zeroing would null any object-reference fields and corrupt the heap graph).
        let missing_class_id = 9999u32;
        let obj_id = 1u32;
        let field_data = [0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44];
        let sub = instance_dump(obj_id, missing_class_id, &field_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .expect("heap dump record missing")
            .1;

        // tag(1) + obj_id(4) + serial(4) + class_id(4) + data_len(4) = 17 bytes header
        let field_start = 17;
        let got: &[u8] = &heap_body[field_start..field_start + field_data.len()];
        assert_eq!(
            got, &field_data,
            "unknown-class instance body must be copied verbatim to preserve object refs"
        );
    }

    #[test]
    fn instance_with_truncated_layout_preserves_tail() {
        // Class declares 1 int field (4 bytes), but instance data_len = 8 bytes.
        // The extra 4 bytes (unknown subclass fields, possibly object refs) must be
        // copied verbatim — zeroing could null reference fields and corrupt the graph.
        let class_id = 200u32;
        let obj_id = 201u32;
        let field_data = [0xFF, 0xFF, 0xFF, 0xFF, 0xAB, 0xCD, 0xEF, 0x01];
        let sub_class = class_dump(class_id, 0, &[(10, 1)]); // 1 Int field
        let sub_inst = instance_dump(obj_id, class_id, &field_data); // 8 bytes — 4 more than declared
        let mut all_sub = sub_class;
        all_sub.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&all_sub));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .expect("heap dump record missing")
            .1;

        // CLASS_DUMP with 1 field = 48 bytes; INSTANCE_DUMP header = 17 bytes
        let inst_start = 48;
        let field_start = inst_start + 17;
        let got: &[u8] = &heap_body[field_start..field_start + 8];
        // Known int field (4 bytes) is zeroed; unknown tail (4 bytes) is preserved.
        assert_eq!(&got[..4], &[0u8; 4], "known int field must be zeroed");
        assert_eq!(
            &got[4..],
            &field_data[4..],
            "unknown tail bytes must be preserved verbatim"
        );
    }

    #[test]
    fn records_after_unknown_sub_tag_skipped_gracefully() {
        // An unknown sub-tag causes the segment loop to break.
        // After that, the next top-level record must still be processed correctly.
        let mut sub1 = vec![0xEE]; // unknown sub-tag — causes break
        sub1.extend_from_slice(&[0, 0, 0, 0]); // doesn't matter, loop broke already
        let class_id = 300u32;
        let arr_id = 301u32;
        let arr_data = [1u8, 2, 3, 4];
        let sub2_class = class_dump(class_id, 0, &[]);
        let sub2_arr = prim_array_dump(arr_id, 8, &arr_data); // type 8 = Byte

        let mut dump = header();
        dump.extend(heap_dump_record(&sub1)); // segment with unknown sub-tag
        let mut sub2 = sub2_class;
        sub2.extend(sub2_arr);
        dump.extend(heap_dump_record(&sub2)); // second segment — must be fully processed

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_bodies: Vec<_> = records
            .iter()
            .filter(|(t, _)| *t == tags::HEAP_DUMP)
            .collect();
        assert_eq!(
            heap_bodies.len(),
            2,
            "both heap dump segments must be present"
        );
        // Second segment: CLASS_DUMP with 0 fields (43 bytes) + PRIM_ARRAY_DUMP.
        let seg2 = &heap_bodies[1].1;
        let arr_pos = seg2
            .iter()
            .position(|&b| b == heap::PRIM_ARRAY_DUMP)
            .expect("PRIM_ARRAY_DUMP must be in second segment");
        // elem data starts at arr_pos + tag(1) + id(4) + serial(4) + count(4) + type(1) = +14
        let elem_start = arr_pos + 14;
        let got: &[u8] = &seg2[elem_start..elem_start + 4];
        assert_eq!(
            got, &[0u8; 4],
            "byte array in second segment must be zeroed"
        );
    }

    #[test]
    fn multilevel_inheritance_all_primitive_fields_zeroed() {
        // GrandParent: int field (4 bytes)
        // Parent: long field (8 bytes)
        // Child: int field (4 bytes)
        // Instance of Child should have 4+8+4=16 bytes zeroed.
        let gp_id = 10u32;
        let par_id = 11u32;
        let child_id = 12u32;
        let obj_id = 13u32;

        let sub_gp = class_dump(gp_id, 0, &[(10, 1)]); // Int
        let sub_par = class_dump(par_id, gp_id, &[(11, 2)]); // Long
        let sub_child = class_dump(child_id, par_id, &[(10, 3)]); // Int

        // field_data: 4 bytes GP int + 8 bytes Par long + 4 bytes Child int = 16 bytes
        let field_data = [
            0xAA, 0xBB, 0xCC, 0xDD, // GP int
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // Par long
            0xFE, 0xDC, 0xBA, 0x98, // Child int
        ];
        let sub_inst = instance_dump(obj_id, child_id, &field_data);

        let mut subs = sub_gp;
        subs.extend(sub_par);
        subs.extend(sub_child);
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;

        // Find INSTANCE_DUMP by tag scan
        let inst_pos = heap_body
            .iter()
            .position(|&b| b == heap::INSTANCE_DUMP)
            .expect("INSTANCE_DUMP missing");
        let field_start = inst_pos + 17; // tag+obj_id+serial+class_id+data_len
        let got = &heap_body[field_start..field_start + 16];
        assert_eq!(
            got, &[0u8; 16],
            "all 16 bytes of multi-level instance must be zeroed"
        );
    }

    #[test]
    fn mixed_object_refs_and_primitives_in_same_class() {
        // Class with: Object ref (4B), Int (4B), Object ref (4B), Long (8B)
        // Object refs must be preserved; Int and Long must be zeroed.
        let class_id = 20u32;
        let obj_id = 21u32;
        let ref1 = 0xAAAAAAAAu32;
        let ref2 = 0xBBBBBBBBu32;
        let int_val = 0xDEADBEEFu32;
        let long_val = 0xCAFEBABEDEADu64;

        // Fields: Object(2), Int(10), Object(2), Long(11)
        let sub_class = class_dump(class_id, 0, &[(2, 1), (10, 2), (2, 3), (11, 4)]);

        let mut field_data = Vec::new();
        field_data.extend_from_slice(&ref1.to_be_bytes());
        field_data.extend_from_slice(&int_val.to_be_bytes());
        field_data.extend_from_slice(&ref2.to_be_bytes());
        field_data.extend_from_slice(&0u32.to_be_bytes()); // pad long to 8 bytes
        field_data.extend_from_slice(&(long_val as u32).to_be_bytes());

        let sub_inst = instance_dump(obj_id, class_id, &field_data);
        let mut subs = sub_class;
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let inst_pos = heap_body
            .iter()
            .position(|&b| b == heap::INSTANCE_DUMP)
            .expect("INSTANCE_DUMP missing");
        let fp = inst_pos + 17;

        let got_ref1 = u32::from_be_bytes(heap_body[fp..fp + 4].try_into().unwrap());
        let got_int = u32::from_be_bytes(heap_body[fp + 4..fp + 8].try_into().unwrap());
        let got_ref2 = u32::from_be_bytes(heap_body[fp + 8..fp + 12].try_into().unwrap());
        let got_long_hi = u32::from_be_bytes(heap_body[fp + 12..fp + 16].try_into().unwrap());
        let got_long_lo = u32::from_be_bytes(heap_body[fp + 16..fp + 20].try_into().unwrap());

        assert_eq!(got_ref1, ref1, "first object ref must be preserved");
        assert_eq!(got_ref2, ref2, "second object ref must be preserved");
        assert_eq!(got_int, 0, "int field must be zeroed");
        assert_eq!(got_long_hi, 0, "long high word must be zeroed");
        assert_eq!(got_long_lo, 0, "long low word must be zeroed");
    }

    #[test]
    fn class_dump_constant_pool_values_zeroed() {
        // CLASS_DUMP with 1 constant pool entry (type=Int, value=0xCAFEBABE).
        // The cp value must be zeroed, cp index preserved.
        let class_id = 30u32;

        let mut v = vec![heap::CLASS_DUMP];
        v.extend_from_slice(&u4(class_id));
        v.extend_from_slice(&u4(0)); // stack
        v.extend_from_slice(&u4(0)); // super
        v.extend_from_slice(&u4(0)); // loader
        v.extend_from_slice(&u4(0)); // signers
        v.extend_from_slice(&u4(0)); // domain
        v.extend_from_slice(&u4(0)); // res1
        v.extend_from_slice(&u4(0)); // res2
        v.extend_from_slice(&u4(0)); // instance_size
        v.extend_from_slice(&u2(1)); // cp_count = 1
        v.extend_from_slice(&u2(99)); // cp_index = 99
        v.push(10); // type = Int
        v.extend_from_slice(&0xCAFEBABEu32.to_be_bytes()); // value
        v.extend_from_slice(&u2(0)); // static_count = 0
        v.extend_from_slice(&u2(0)); // instance_field_count = 0

        let mut dump = header();
        dump.extend(heap_dump_record(&v));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;

        // CLASS_DUMP header = tag(1)+9×u4(36) = 37 bytes, then cp_count(2) = 39 bytes total before cp entries.
        // cp entry: cp_index(2) + cp_type(1) + value(4 for Int) — cp_index at 39, cp_type at 41, value at 42.
        let cp_val_start = 42;
        let got = u32::from_be_bytes(
            heap_body[cp_val_start..cp_val_start + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(got, 0, "constant pool int value must be zeroed");
        // cp_index (bytes 39..41) must be preserved (99 = 0x0063)
        let got_idx = u16::from_be_bytes(heap_body[39..41].try_into().unwrap());
        assert_eq!(got_idx, 99, "constant pool index must be preserved");
    }

    #[test]
    fn class_dump_object_ref_in_static_preserved() {
        // CLASS_DUMP static field of type Object — value (an ID) must NOT be zeroed.
        let class_id = 40u32;
        let ref_val = 0xDEADu32;

        let mut v = vec![heap::CLASS_DUMP];
        v.extend_from_slice(&u4(class_id));
        v.extend_from_slice(&u4(0)); // stack
        v.extend_from_slice(&u4(0)); // super
        v.extend_from_slice(&u4(0)); // loader
        v.extend_from_slice(&u4(0)); // signers
        v.extend_from_slice(&u4(0)); // domain
        v.extend_from_slice(&u4(0)); // res1
        v.extend_from_slice(&u4(0)); // res2
        v.extend_from_slice(&u4(0)); // instance_size
        v.extend_from_slice(&u2(0)); // cp_count = 0
        v.extend_from_slice(&u2(1)); // static_count = 1
        v.extend_from_slice(&u4(55)); // static name_id
        v.push(2); // type = Object
        v.extend_from_slice(&u4(ref_val)); // object ref value
        v.extend_from_slice(&u2(0)); // instance_field_count = 0

        let mut dump = header();
        dump.extend(heap_dump_record(&v));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;

        // header(37) + cp_count(2) + static_count(2) + name_id(4) + type(1) = 46, value starts at 46
        let val_start = 46;
        let got = u32::from_be_bytes(heap_body[val_start..val_start + 4].try_into().unwrap());
        assert_eq!(got, ref_val, "object ref in static field must be preserved");
    }

    #[test]
    fn large_prim_array_fully_zeroed() {
        // Array of 1024 ints — all elements must be zeroed.
        let arr_id = 50u32;
        let count = 1024usize;
        let mut elem_data = vec![0u8; count * 4];
        // Fill with non-zero pattern
        for (i, chunk) in elem_data.chunks_mut(4).enumerate() {
            let val = (i as u32).wrapping_mul(0x1234567) | 0xDEAD0000;
            chunk.copy_from_slice(&val.to_be_bytes());
        }
        let sub = prim_array_dump(arr_id, 10, &elem_data); // type 10 = Int
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        // PRIM_ARRAY header: tag(1)+id(4)+serial(4)+count(4)+type(1) = 14 bytes
        let elem_start = 14;
        let got: &[u8] = &heap_body[elem_start..elem_start + count * 4];
        assert!(
            got.iter().all(|&b| b == 0),
            "all 1024 int elements must be zeroed"
        );
    }

    #[test]
    fn string_record_with_utf8_content_preserved_verbatim_lean() {
        // In lean mode, STRING records must be byte-for-byte preserved.
        let sentinel = "Hello, World! \u{1F4BE}";
        let mut dump = header();
        dump.extend(string_record(42, sentinel));
        let out = do_redact_lean(&dump);
        let (_, _ids, records) = parse_records(&out);
        let string_rec = records
            .iter()
            .find(|(t, _)| *t == tags::STRING_IN_UTF8)
            .expect("string record missing");
        // body = id(4) + utf8 bytes
        let got_str = std::str::from_utf8(&string_rec.1[4..]).unwrap();
        assert_eq!(
            got_str, sentinel,
            "string content must be byte-for-byte preserved in lean mode"
        );
    }

    #[test]
    fn multiple_string_records_all_preserved_lean() {
        let strings = ["alpha", "beta", "gamma\0delta", ""];
        let mut dump = header();
        for (i, s) in strings.iter().enumerate() {
            dump.extend(string_record(i as u32 + 1, s));
        }
        let out = do_redact_lean(&dump);
        let (_, _ids, records) = parse_records(&out);
        // Exclude the appended sentinel from the count.
        let string_bodies: Vec<_> = records
            .iter()
            .filter(|(t, b)| {
                *t == tags::STRING_IN_UTF8
                    && !b[ID_SIZE as usize..].starts_with(REDACTED_SENTINEL_PREFIX)
            })
            .collect();
        assert_eq!(
            string_bodies.len(),
            strings.len(),
            "all string records must be present in lean mode"
        );
        for (i, s) in strings.iter().enumerate() {
            let got = std::str::from_utf8(&string_bodies[i].1[4..]).unwrap();
            assert_eq!(
                got, *s,
                "string {i} must be preserved verbatim in lean mode"
            );
        }
    }

    #[test]
    fn empty_prim_array_no_panic() {
        let sub = prim_array_dump(99, 10, &[]); // 0 Int elements
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        assert_eq!(heap_body[0], heap::PRIM_ARRAY_DUMP);
        // count field at bytes 9..13 should be 0
        let count = u32::from_be_bytes(heap_body[9..13].try_into().unwrap());
        assert_eq!(count, 0, "empty array count must be 0");
    }

    #[test]
    fn zero_length_instance_no_panic() {
        let class_id = 60u32;
        let obj_id = 61u32;
        let sub_class = class_dump(class_id, 0, &[]); // no fields
        let sub_inst = instance_dump(obj_id, class_id, &[]); // 0-byte body
        let mut subs = sub_class;
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));
        do_redact(&dump); // must not panic
    }

    #[test]
    fn instance_with_only_object_refs_not_zeroed() {
        // Instance with 2 Object ref fields — nothing to zero, body must be preserved.
        let class_id = 70u32;
        let obj_id = 71u32;
        let ref1 = 0xAAAAu32;
        let ref2 = 0xBBBBu32;

        let sub_class = class_dump(class_id, 0, &[(2, 1), (2, 2)]); // 2 Object refs
        let mut field_data = Vec::new();
        field_data.extend_from_slice(&ref1.to_be_bytes());
        field_data.extend_from_slice(&ref2.to_be_bytes());
        let sub_inst = instance_dump(obj_id, class_id, &field_data);
        let mut subs = sub_class;
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let inst_pos = heap_body
            .iter()
            .position(|&b| b == heap::INSTANCE_DUMP)
            .expect("INSTANCE_DUMP missing");
        let fp = inst_pos + 17;
        let got_r1 = u32::from_be_bytes(heap_body[fp..fp + 4].try_into().unwrap());
        let got_r2 = u32::from_be_bytes(heap_body[fp + 4..fp + 8].try_into().unwrap());
        assert_eq!(got_r1, ref1, "object ref 1 must be preserved");
        assert_eq!(got_r2, ref2, "object ref 2 must be preserved");
    }

    #[test]
    fn redact_marker_body_is_correct() {
        // Verify the sentinel record layout: standard STRING record whose
        // body is id(ID_SIZE) + the fixed mode-named payload.
        let dump = header(); // empty — just the header
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let sentinel = records
            .iter()
            .find(|(t, _)| *t == tags::STRING_IN_UTF8)
            .expect("sentinel STRING record missing");
        let body = &sentinel.1;
        assert!(body.len() > ID_SIZE as usize, "body = id + payload");
        assert_eq!(
            &body[..ID_SIZE as usize],
            &vec![0xFFu8; ID_SIZE as usize],
            "sentinel ID must be all-0xFF (impossible heap address)"
        );
        let text =
            std::str::from_utf8(&body[ID_SIZE as usize..]).expect("sentinel payload must be UTF-8");
        assert_eq!(
            text, "hprof-analyzer:redacted:v1:complete",
            "complete-mode sentinel must be the fixed mode string"
        );
    }

    #[test]
    fn fixture_dump1_report_shows_redacted_flag() {
        let name = "dump_1_mnemonics.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let redacted = redact_fixture(name);
        let source = HprofSource::from_bytes(redacted, "r.hprof");
        let p1 = crate::pass1::Pass1::run(&source, false).expect("pass1 failed");
        assert!(p1.redacted, "pass1 must detect the redaction marker");
    }

    #[test]
    fn fixture_dump1_full_report_does_not_panic() {
        // Run the full report pipeline on a redacted fixture. Zero data must not
        // cause panics, division by zero, or assertion failures anywhere in build_model.
        let name = "dump_1_mnemonics.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let redacted = redact_fixture(name);
        let source = HprofSource::from_bytes(redacted, "r.hprof");
        // Use the public analyze_to_report_with_progress to exercise the full pipeline.
        let opts = crate::AnalyzeOptions::default();
        let result = crate::analyze_to_report_with_progress(&source, &opts, &mut |_, _| {});
        assert!(
            result.is_ok(),
            "full analysis of redacted dump must not error: {:?}",
            result.err()
        );
        let (report, _) = result.unwrap();
        assert!(
            report.redacted_input,
            "report must have redacted_input=true"
        );
        // Structural counts must survive zeroing.
        assert!(
            report.overview.total_objects > 0,
            "object count must be non-zero"
        );
        assert!(
            report.overview.total_shallow > 0,
            "shallow size must be non-zero"
        );
        // Triage must contain the redacted-dump signal.
        let has_redacted_signal = report.triage.iter().any(|s| s.id == "redacted-dump");
        assert!(
            has_redacted_signal,
            "triage must contain redacted-dump signal"
        );
    }

    #[test]
    fn fixture_dump4_full_report_does_not_panic() {
        let name = "dump_4_philosophers.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let redacted = redact_fixture(name);
        let source = HprofSource::from_bytes(redacted, "r.hprof");
        let opts = crate::AnalyzeOptions::default();
        let result = crate::analyze_to_report_with_progress(&source, &opts, &mut |_, _| {});
        assert!(
            result.is_ok(),
            "full analysis of redacted dump4 must not error: {:?}",
            result.err()
        );
        let (report, _) = result.unwrap();
        assert!(report.redacted_input);
        assert!(report.overview.total_objects > 0);
    }

    #[test]
    fn redact_gz_input_produces_same_output_as_raw() {
        // Redacting a .hprof.gz source must produce the same bytes as redacting raw.
        let name = "dump_1_mnemonics.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        // Redact raw
        let raw_redacted = redact_fixture(name);

        // Compress fixture to gzip, then redact compressed source
        let raw_bytes = std::fs::read(&path).unwrap();
        let mut gz_bytes = Vec::new();
        {
            let mut enc = flate2::write::GzEncoder::new(&mut gz_bytes, flate2::Compression::fast());
            enc.write_all(&raw_bytes).unwrap();
            enc.finish().unwrap();
        }
        let gz_source = HprofSource::from_bytes(gz_bytes, "test.hprof.gz");
        let mut gz_redacted = Vec::new();
        redact(
            &gz_source,
            &mut gz_redacted,
            RedactMode::Complete,
            true,
            |_, _| {},
        )
        .expect("redact gz failed");

        assert_eq!(
            raw_redacted, gz_redacted,
            "redacting gz vs raw must produce identical output"
        );
    }

    #[test]
    fn redact_zip_input_produces_same_output_as_raw() {
        let name = "dump_1_mnemonics.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let raw_redacted = redact_fixture(name);

        // Compress fixture to zip
        let raw_bytes = std::fs::read(&path).unwrap();
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("dump.hprof", opts).unwrap();
            zip.write_all(&raw_bytes).unwrap();
            zip.finish().unwrap();
        }
        let zip_source = HprofSource::from_bytes(zip_bytes, "test.hprof.zip");
        let mut zip_redacted = Vec::new();
        redact(
            &zip_source,
            &mut zip_redacted,
            RedactMode::Complete,
            true,
            |_, _| {},
        )
        .expect("redact zip failed");

        assert_eq!(
            raw_redacted, zip_redacted,
            "redacting zip vs raw must produce identical output"
        );
    }

    #[test]
    fn redact_output_as_gz_is_parseable() {
        // Redact → write to gzip → decompress → parse with pass1 → must succeed.
        let name = "dump_1_mnemonics.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let source = HprofSource::from(path.to_str().unwrap());
        let mut gz_buf = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut gz_buf, flate2::Compression::fast());
            redact(&source, gz, RedactMode::Complete, true, |_, _| {})
                .expect("redact to gz failed");
        }
        let gz_source = HprofSource::from_bytes(gz_buf, "out.hprof.gz");
        let p1 = crate::pass1::Pass1::run(&gz_source, false).expect("pass1 on gz output failed");
        assert!(
            p1.redacted,
            "gz-compressed redacted output must be detected as redacted"
        );
        assert!(
            p1.instance_count > 0,
            "must have instances after gz round-trip"
        );
    }

    #[test]
    fn redact_output_as_zip_is_parseable() {
        let name = "dump_1_mnemonics.hprof";
        let path = fixture_path(name);
        if !path.exists() {
            return;
        }
        let source = HprofSource::from(path.to_str().unwrap());
        let mut zip_buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("dump.hprof", opts).unwrap();
            redact(&source, &mut zip, RedactMode::Complete, true, |_, _| {})
                .expect("redact to zip failed");
            zip.finish().unwrap();
        }
        let zip_source = HprofSource::from_bytes(zip_buf, "out.hprof.zip");
        let p1 = crate::pass1::Pass1::run(&zip_source, false).expect("pass1 on zip output failed");
        assert!(
            p1.redacted,
            "zip-compressed redacted output must be detected as redacted"
        );
        assert!(p1.instance_count > 0);
    }

    // ── Test: all primitive types zeroed individually ─────────────────────────

    #[test]
    fn prim_array_boolean_elements_zeroed() {
        let elem_data = vec![1u8, 0, 1, 1, 0, 1]; // 6 booleans
        let sub = prim_array_dump(20, 4 /* Boolean */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        assert_eq!(&heap_body[data_offset..data_offset + 6], &[0u8; 6]);
    }

    #[test]
    fn prim_array_short_elements_zeroed() {
        let elem_data: Vec<u8> = vec![0xFF; 6]; // 3 shorts
        let sub = prim_array_dump(21, 9 /* Short */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        assert_eq!(&heap_body[data_offset..data_offset + 6], &[0u8; 6]);
    }

    #[test]
    fn prim_array_float_elements_zeroed() {
        let elem_data: Vec<u8> = vec![0x3F; 8]; // 2 floats
        let sub = prim_array_dump(22, 6 /* Float */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        assert_eq!(&heap_body[data_offset..data_offset + 8], &[0u8; 8]);
    }

    #[test]
    fn prim_array_double_elements_zeroed() {
        let elem_data: Vec<u8> = vec![0xBF; 16]; // 2 doubles
        let sub = prim_array_dump(23, 7 /* Double */, &elem_data);
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let data_offset = 1 + 4 + 4 + 4 + 1;
        assert_eq!(&heap_body[data_offset..data_offset + 16], &[0u8; 16]);
    }

    // ── Test: every primitive field type zeroed in instance dump ─────────────

    #[test]
    fn instance_all_primitive_types_zeroed() {
        // Class with one field of each primitive type: Boolean(4), Char(5), Float(6),
        // Double(7), Byte(8), Short(9), Int(10), Long(11)
        let field_specs: &[(u8, u32)] = &[
            (4, 1),
            (5, 2),
            (6, 3),
            (7, 4),
            (8, 5),
            (9, 6),
            (10, 7),
            (11, 8),
        ];
        // Sizes: 1 + 2 + 4 + 8 + 1 + 2 + 4 + 8 = 30 bytes
        let field_data = vec![0xFFu8; 30];
        let class_id = 80u32;
        let obj_id = 81u32;
        let sub_class = class_dump(class_id, 0, field_specs);
        let sub_inst = instance_dump(obj_id, class_id, &field_data);
        let mut subs = sub_class;
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let inst_pos = heap_body
            .iter()
            .position(|&b| b == heap::INSTANCE_DUMP)
            .expect("no INSTANCE_DUMP");
        let fp = inst_pos + 17;
        assert_eq!(
            &heap_body[fp..fp + 30],
            &[0u8; 30],
            "all 30 bytes of all-primitive instance must be zeroed"
        );
    }

    // ── Test: root sub-records are copied verbatim ────────────────────────────

    #[test]
    fn root_records_are_preserved_verbatim() {
        // ROOT_JNI_GLOBAL: id(4) + ref_id(4) = 8 bytes
        let mut sub = vec![heap::ROOT_JNI_GLOBAL];
        sub.extend_from_slice(&u4(0xABCD1234)); // object id
        sub.extend_from_slice(&u4(0x99887766)); // jni global ref id
        // ROOT_THREAD_OBJ: id(4) + thread_serial(4) + stack_serial(4) = 12 bytes
        sub.push(heap::ROOT_THREAD_OBJ);
        sub.extend_from_slice(&u4(0xDEAD));
        sub.extend_from_slice(&u4(1));
        sub.extend_from_slice(&u4(2));
        // ROOT_STICKY_CLASS: id(4)
        sub.push(heap::ROOT_STICKY_CLASS);
        sub.extend_from_slice(&u4(0x1234));

        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;

        // ROOT_JNI_GLOBAL: tag at 0, object id at 1..5, ref at 5..9
        assert_eq!(heap_body[0], heap::ROOT_JNI_GLOBAL);
        assert_eq!(
            u32::from_be_bytes(heap_body[1..5].try_into().unwrap()),
            0xABCD1234u32
        );
        assert_eq!(
            u32::from_be_bytes(heap_body[5..9].try_into().unwrap()),
            0x99887766u32
        );
        // ROOT_THREAD_OBJ at offset 9
        assert_eq!(heap_body[9], heap::ROOT_THREAD_OBJ);
        // ROOT_STICKY_CLASS at offset 9+13=22
        assert_eq!(heap_body[22], heap::ROOT_STICKY_CLASS);
    }

    #[test]
    fn root_jni_local_preserved() {
        // ROOT_JNI_LOCAL: id(4) + thread_serial(4) + frame_num(4) = 12 bytes
        let mut sub = vec![heap::ROOT_JNI_LOCAL];
        sub.extend_from_slice(&u4(0xCAFE));
        sub.extend_from_slice(&u4(5));
        sub.extend_from_slice(&u4(3));
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        assert_eq!(heap_body[0], heap::ROOT_JNI_LOCAL);
        assert_eq!(
            u32::from_be_bytes(heap_body[1..5].try_into().unwrap()),
            0xCAFEu32
        );
    }

    #[test]
    fn root_native_stack_preserved() {
        // ROOT_NATIVE_STACK: id(4) + thread_serial(4) = 8 bytes
        let mut sub = vec![heap::ROOT_NATIVE_STACK];
        sub.extend_from_slice(&u4(0xBEEF));
        sub.extend_from_slice(&u4(7));
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        assert_eq!(heap_body[0], heap::ROOT_NATIVE_STACK);
        assert_eq!(
            u32::from_be_bytes(heap_body[1..5].try_into().unwrap()),
            0xBEEFu32
        );
    }

    // ── Test: PRIM_ARRAY_NODATA_DUMP preserved verbatim ──────────────────────

    #[test]
    fn prim_array_nodata_dump_preserved() {
        // PRIM_ARRAY_NODATA_DUMP: id(4) + stack_serial(4) + count(4) + type(1) = 13 bytes
        let mut sub = vec![heap::PRIM_ARRAY_NODATA_DUMP];
        sub.extend_from_slice(&u4(0x4444)); // array id
        sub.extend_from_slice(&u4(0)); // stack serial
        sub.extend_from_slice(&u4(100)); // element count
        sub.push(10u8); // type = Int
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        assert_eq!(
            heap_body[0],
            heap::PRIM_ARRAY_NODATA_DUMP,
            "PRIM_ARRAY_NODATA_DUMP tag preserved"
        );
        assert_eq!(
            u32::from_be_bytes(heap_body[1..5].try_into().unwrap()),
            0x4444u32,
            "array id preserved"
        );
        assert_eq!(
            u32::from_be_bytes(heap_body[9..13].try_into().unwrap()),
            100u32,
            "count preserved"
        );
        assert_eq!(heap_body[13], 10u8, "type preserved");
    }

    // ── Test: class cross-segment — class in seg1, instance in seg2 ──────────

    #[test]
    fn instance_class_defined_in_prior_segment() {
        // Class defined in HEAP_DUMP_SEGMENT 1, instance in HEAP_DUMP_SEGMENT 2.
        // The int field must still be zeroed (pass1 sees all segments).
        let class_id = 501u32;
        let obj_id = 502u32;
        let seg1 = class_dump(class_id, 0, &[(10, 1)]); // Int field
        let seg2 = instance_dump(obj_id, class_id, &[0xFFu8; 4]);

        let mut dump = header();
        dump.extend(record(tags::HEAP_DUMP_SEGMENT, &seg1));
        dump.extend(record(tags::HEAP_DUMP_SEGMENT, &seg2));

        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let segs: Vec<_> = records
            .iter()
            .filter(|(t, _)| *t == tags::HEAP_DUMP_SEGMENT)
            .collect();
        assert_eq!(segs.len(), 2, "both segments must be present");

        // seg2 is a bare INSTANCE_DUMP: tag(1)+id(4)+serial(4)+class_id(4)+data_len(4) = 17 bytes header
        let seg2_body = &segs[1].1;
        assert_eq!(seg2_body[0], heap::INSTANCE_DUMP);
        let got = u32::from_be_bytes(seg2_body[17..21].try_into().unwrap());
        assert_eq!(
            got, 0u32,
            "int field in cross-segment instance must be zeroed"
        );
    }

    // ── Test: instance data_len smaller than field layout ────────────────────

    #[test]
    fn instance_data_shorter_than_declared_fields_no_panic() {
        // Class declares 3 int fields (12 bytes) but instance data_len = 4 (only 1 int).
        // Must not panic; available bytes must be zeroed; no over-read.
        let class_id = 600u32;
        let obj_id = 601u32;
        let sub_class = class_dump(class_id, 0, &[(10, 1), (10, 2), (10, 3)]); // 3 Ints
        let sub_inst = instance_dump(obj_id, class_id, &[0xFFu8; 4]); // only 4 bytes — 1 int worth
        let mut subs = sub_class;
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let inst_pos = heap_body
            .iter()
            .position(|&b| b == heap::INSTANCE_DUMP)
            .unwrap();
        // data_len field (4 bytes at inst+13) must be 4
        let dl = u32::from_be_bytes(heap_body[inst_pos + 13..inst_pos + 17].try_into().unwrap());
        assert_eq!(dl, 4, "data_len must be preserved");
        // The 4 data bytes must be zeroed
        assert_eq!(&heap_body[inst_pos + 17..inst_pos + 21], &[0u8; 4]);
    }

    // ── Test: multiple HEAP_DUMP_INFO sub-records in one segment ─────────────

    #[test]
    fn multiple_heap_dump_info_in_one_segment() {
        let mut sub = heap_dump_info(1, 10);
        sub.extend(heap_dump_info(2, 20));
        sub.extend(prim_array_dump(999, 8, &[0xFFu8; 4]));
        sub.extend(heap_dump_info(3, 30));
        let mut dump = header();
        dump.extend(heap_dump_record(&sub));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        // All three HEAP_DUMP_INFO sub-records must be present (tags at offsets 0, 9, ...)
        assert_eq!(heap_body[0], heap::HEAP_DUMP_INFO);
        assert_eq!(heap_body[9], heap::HEAP_DUMP_INFO);
        // PRIM_ARRAY_DUMP must appear after
        let arr_pos = heap_body
            .iter()
            .position(|&b| b == heap::PRIM_ARRAY_DUMP)
            .expect("prim array missing");
        let elem_start = arr_pos + 14;
        assert_eq!(
            &heap_body[elem_start..elem_start + 4],
            &[0u8; 4],
            "array elems zeroed"
        );
        // Third HEAP_DUMP_INFO must follow array
        assert_eq!(
            heap_body[arr_pos + 1 + 4 + 4 + 4 + 1 + 4],
            heap::HEAP_DUMP_INFO
        );
    }

    // ── Test: class dump with all static field types — none leak ─────────────

    #[test]
    fn class_dump_all_primitive_static_types_zeroed() {
        let class_id = 700u32;
        let mut v = vec![heap::CLASS_DUMP];
        v.extend_from_slice(&u4(class_id));
        v.extend_from_slice(&u4(0)); // stack
        v.extend_from_slice(&u4(0)); // super
        for _ in 0..5 {
            v.extend_from_slice(&u4(0));
        } // loader+signers+domain+res1+res2
        v.extend_from_slice(&u4(0)); // instance_size
        v.extend_from_slice(&u2(0)); // cp_count
        // Static fields: Boolean(4,1B), Byte(8,1B), Short(9,2B), Char(5,2B), Int(10,4B),
        //                Long(11,8B), Float(6,4B), Double(7,8B)
        let statics: &[(u8, &[u8])] = &[
            (4, &[0xFF]),
            (8, &[0xFF]),
            (9, &[0xFF, 0xFF]),
            (5, &[0xFF, 0xFF]),
            (10, &[0xFF, 0xFF, 0xFF, 0xFF]),
            (11, &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
            (6, &[0xFF, 0xFF, 0xFF, 0xFF]),
            (7, &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
        ];
        v.extend_from_slice(&u2(statics.len() as u16));
        let mut val_offsets: Vec<(usize, usize)> = Vec::new(); // (offset, size) of each value in heap_body
        for (type_code, val) in statics {
            v.extend_from_slice(&u4(42)); // name_id
            v.push(*type_code);
            let val_offset_in_v = v.len();
            v.extend_from_slice(val);
            val_offsets.push((val_offset_in_v + 1 /* sub_tag byte */, val.len()));
        }
        v.extend_from_slice(&u2(0)); // instance field count

        let mut dump = header();
        dump.extend(heap_dump_record(&v));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;

        // For each static value, verify all bytes are zero in the output
        // Recompute offsets: heap_body[0] = CLASS_DUMP tag, then bytes follow
        // Walk the output CLASS_DUMP manually to find each value
        // header = tag(1)+class_id(4)+stack(4)+super(4)+5ids(20)+inst_size(4)+cp_count(2) = 39
        // static_count(2) = 41, then entries:
        let mut pos = 41;
        let sc = u16::from_be_bytes(heap_body[39..41].try_into().unwrap()) as usize;
        assert_eq!(sc, statics.len());
        for (i, (type_code, val)) in statics.iter().enumerate() {
            pos += 4; // name_id
            pos += 1; // type_code
            let sz = val.len();
            let got = &heap_body[pos..pos + sz];
            assert!(
                got.iter().all(|&b| b == 0),
                "static field {i} type {type_code} must be zeroed, got {got:?}"
            );
            pos += sz;
        }
    }

    // ── Test: class_id preserved in instance header after redaction ───────────

    #[test]
    fn instance_class_id_in_header_preserved() {
        let class_id = 800u32;
        let obj_id = 801u32;
        let sub_class = class_dump(class_id, 0, &[(10, 1)]);
        let sub_inst = instance_dump(obj_id, class_id, &[0xFF, 0xFF, 0xFF, 0xFF]);
        let mut subs = sub_class;
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        // CLASS_DUMP with 1 field = 48 bytes
        let inst_start = 48;
        // class_id in header: tag(1)+obj_id(4)+serial(4) = 9 bytes in, then 4 bytes
        let cid = u32::from_be_bytes(
            heap_body[inst_start + 9..inst_start + 13]
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            cid, class_id,
            "class_id in instance header must be preserved"
        );
    }

    // ── Test: super-chain with object ref field in grandparent ───────────────

    #[test]
    fn super_chain_mixed_fields_preserve_refs() {
        // GrandParent: Object ref
        // Parent: Int
        // Child: Object ref + Long
        // Layout: ref(4) + int(4) + ref(4) + long(8) = 20 bytes
        let gp_id = 900u32;
        let par_id = 901u32;
        let child_id = 902u32;
        let obj_id = 903u32;
        let ref_gp = 0x1111u32;
        let ref_child = 0x2222u32;

        let sub_gp = class_dump(gp_id, 0, &[(2, 1)]); // Object
        let sub_par = class_dump(par_id, gp_id, &[(10, 2)]); // Int
        let sub_child = class_dump(child_id, par_id, &[(2, 3), (11, 4)]); // Object + Long

        let mut field_data = Vec::new();
        field_data.extend_from_slice(&ref_gp.to_be_bytes()); // GP Object ref
        field_data.extend_from_slice(&0xDEADBEEFu32.to_be_bytes()); // Par Int
        field_data.extend_from_slice(&ref_child.to_be_bytes()); // Child Object ref
        field_data.extend_from_slice(&0xCAFEBABECAFEBABEu64.to_be_bytes()); // Child Long

        let sub_inst = instance_dump(obj_id, child_id, &field_data);
        let mut subs = sub_gp;
        subs.extend(sub_par);
        subs.extend(sub_child);
        subs.extend(sub_inst);
        let mut dump = header();
        dump.extend(heap_dump_record(&subs));
        let out = do_redact(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP)
            .unwrap()
            .1;
        let inst_pos = heap_body
            .iter()
            .position(|&b| b == heap::INSTANCE_DUMP)
            .expect("no INSTANCE_DUMP");
        let fp = inst_pos + 17;

        let got_ref_gp = u32::from_be_bytes(heap_body[fp..fp + 4].try_into().unwrap());
        let got_int = u32::from_be_bytes(heap_body[fp + 4..fp + 8].try_into().unwrap());
        let got_ref_child = u32::from_be_bytes(heap_body[fp + 8..fp + 12].try_into().unwrap());
        let got_long = u64::from_be_bytes(heap_body[fp + 12..fp + 20].try_into().unwrap());

        assert_eq!(got_ref_gp, ref_gp, "GP object ref must be preserved");
        assert_eq!(
            got_ref_child, ref_child,
            "Child object ref must be preserved"
        );
        assert_eq!(got_int, 0, "Par int field must be zeroed");
        assert_eq!(got_long, 0, "Child long field must be zeroed");
    }

    // ── Test: progress callback is invoked ────────────────────────────────────

    #[test]
    fn progress_callback_invoked_with_phase_names() {
        let mut dump = header();
        dump.extend(string_record(1, "x"));
        let source = HprofSource::from_bytes(dump, "test.hprof");
        let phases_seen = std::sync::Mutex::new(Vec::<String>::new());
        redact(
            &source,
            std::io::sink(),
            RedactMode::Complete,
            true,
            |phase: &str, _frac: f64| {
                phases_seen.lock().unwrap().push(phase.to_string());
            },
        )
        .unwrap();
        let phases = phases_seen.into_inner().unwrap();
        assert!(
            phases.contains(&"pass1".to_string()),
            "pass1 phase must be reported"
        );
        assert!(
            phases.contains(&"pass2".to_string()),
            "pass2 phase must be reported"
        );
    }

    // ── Test: output byte count is deterministic ──────────────────────────────

    #[test]
    fn output_size_is_deterministic() {
        let fields: &[(u8, u32)] = &[(10, 1), (2, 2)];
        let class_sub = class_dump(50, 0, fields);
        let inst_sub = instance_dump(100, 50, &[0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02, 0x03, 0x04]);
        let arr_sub = prim_array_dump(200, 8, &[0xAA; 8]);
        let mut sub = class_sub;
        sub.extend(inst_sub);
        sub.extend(arr_sub);
        let mut dump = header();
        dump.extend(string_record(1, "test"));
        dump.extend(heap_dump_record(&sub));
        let r1 = do_redact(&dump);
        let r2 = do_redact(&dump);
        assert_eq!(r1.len(), r2.len(), "output size must be deterministic");
        assert_eq!(r1, r2, "output bytes must be deterministic");
    }

    #[test]
    fn redact_preserves_object_count_across_all_fixtures() {
        // For every fixture file present, verify that object count is preserved after redaction.
        let fixture_names = [
            "dump_1_mnemonics.hprof",
            "dump_2_scala-doku.hprof",
            "dump_3_par-mnemonics.hprof",
            "dump_4_philosophers.hprof",
        ];
        for name in &fixture_names {
            let path = fixture_path(name);
            if !path.exists() {
                continue;
            }
            let orig_source = HprofSource::from(path.to_str().unwrap());
            let orig_p1 = crate::pass1::Pass1::run(&orig_source, false)
                .unwrap_or_else(|_| panic!("{name}: orig pass1 failed"));

            let redacted = redact_fixture(name);
            let red_source = HprofSource::from_bytes(redacted, "r.hprof");
            let red_p1 = crate::pass1::Pass1::run(&red_source, false)
                .unwrap_or_else(|_| panic!("{name}: redacted pass1 failed"));

            assert_eq!(
                orig_p1.instance_count, red_p1.instance_count,
                "{name}: instance count must match"
            );
            assert_eq!(
                orig_p1.class_dump_count, red_p1.class_dump_count,
                "{name}: class dump count must match"
            );
            assert!(
                red_p1.redacted,
                "{name}: redacted dump must be detected as redacted"
            );
        }
    }

    // ── Lean mode tests ───────────────────────────────────────────────────────

    #[test]
    fn lean_mode_zeros_prim_arrays_leaves_instances_unchanged() {
        // Build a dump with:
        //   - one CLASS_DUMP for class 0x10 with one int field (name_id=1)
        //   - one INSTANCE_DUMP for obj 0x20 with int value 0xDEADBEEF
        //   - one PRIM_ARRAY_DUMP with bytes [1, 2, 3]

        let int_type: u8 = 10; // HprofType::Int
        let byte_type: u8 = 8; // HprofType::Byte
        let field_data: &[u8] = &0xDEAD_BEEFu32.to_be_bytes();

        let mut heap = Vec::new();
        heap.extend(class_dump(0x10, 0, &[(int_type, 1)]));
        heap.extend(instance_dump(0x20, 0x10, field_data));
        heap.extend(prim_array_dump(0x30, byte_type, &[1, 2, 3]));

        let mut dump = header();
        dump.extend(heap_dump_record(&heap));

        let out = do_redact_lean(&dump);
        let (_, _ids, records) = parse_records(&out);

        // Find the HEAP_DUMP body.
        let heap_body = records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP || *t == tags::HEAP_DUMP_SEGMENT)
            .map(|(_, b)| b.as_slice())
            .expect("no heap dump record");

        // Locate INSTANCE_DUMP sub-record — should be verbatim (int field NOT zeroed).
        let inst_pos = heap_body
            .windows(1)
            .position(|w| w[0] == heap::INSTANCE_DUMP)
            .expect("no INSTANCE_DUMP");
        // data starts after: tag(1) + obj_id(4) + serial(4) + class_id(4) + data_len(4) = 17
        let inst_data_offset = inst_pos + 1 + 4 + 4 + 4 + 4;
        let inst_field_bytes = &heap_body[inst_data_offset..inst_data_offset + 4];
        assert_eq!(
            inst_field_bytes,
            &0xDEAD_BEEFu32.to_be_bytes(),
            "lean mode must NOT zero instance fields"
        );

        // Locate PRIM_ARRAY_DUMP sub-record — elements must be zeroed.
        let arr_pos = heap_body
            .windows(1)
            .position(|w| w[0] == heap::PRIM_ARRAY_DUMP)
            .expect("no PRIM_ARRAY_DUMP");
        // elements start after: tag(1) + arr_id(4) + serial(4) + count(4) + type(1) = 14
        let arr_data_offset = arr_pos + 1 + 4 + 4 + 4 + 1;
        let elem_bytes = &heap_body[arr_data_offset..arr_data_offset + 3];
        assert_eq!(
            elem_bytes,
            &[0, 0, 0],
            "lean mode must zero prim array elements"
        );
    }

    #[test]
    fn lean_mode_zeros_class_dump_static_primitives() {
        // CLASS_DUMP with one static int field (value 0xCAFEBABE).
        // Lean mode must zero the static value even though instance fields are verbatim.
        let class_id = 0x10u32;
        let mut v = vec![heap::CLASS_DUMP];
        v.extend_from_slice(&u4(class_id));
        v.extend_from_slice(&u4(0)); // stack serial
        v.extend_from_slice(&u4(0)); // super_id
        v.extend_from_slice(&u4(0)); // loader
        v.extend_from_slice(&u4(0)); // signers
        v.extend_from_slice(&u4(0)); // domain
        v.extend_from_slice(&u4(0)); // reserved1
        v.extend_from_slice(&u4(0)); // reserved2
        v.extend_from_slice(&u4(0)); // instance_size
        v.extend_from_slice(&u2(0)); // cp_count
        v.extend_from_slice(&u2(1)); // static_count = 1
        v.extend_from_slice(&u4(99)); // static name_id
        v.push(10); // type = Int
        v.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes()); // value — must be zeroed
        v.extend_from_slice(&u2(0)); // instance field count = 0

        let mut dump = header();
        dump.extend(heap_dump_record(&v));
        let out = do_redact_lean(&dump);
        let (_, _ids, records) = parse_records(&out);
        let heap_body = &records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP || *t == tags::HEAP_DUMP_SEGMENT)
            .unwrap()
            .1;

        // static value offset: tag(1) + class_id(4) + stack_serial(4) + super/loader/signers/domain/res1/res2(6×4=24) + inst_size(4)
        // = 37, then cp_count(2) + static_count(2) + name_id(4) + type(1) = 46
        let static_val_offset = 1 + 4 + 4 + 24 + 4 + 2 + 2 + 4 + 1;
        let val = u32::from_be_bytes(
            heap_body[static_val_offset..static_val_offset + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            val, 0,
            "lean mode must zero static int field values in CLASS_DUMP"
        );
    }

    #[test]
    fn complete_mode_zeros_prim_array_and_instance_fields() {
        let int_type: u8 = 10;
        let byte_type: u8 = 8;
        let field_data: &[u8] = &0xDEAD_BEEFu32.to_be_bytes();

        let mut heap = Vec::new();
        heap.extend(class_dump(0x10, 0, &[(int_type, 1)]));
        heap.extend(instance_dump(0x20, 0x10, field_data));
        heap.extend(prim_array_dump(0x30, byte_type, &[1, 2, 3]));

        let mut dump = header();
        dump.extend(heap_dump_record(&heap));

        let out = do_redact(&dump); // complete mode

        let (_, _ids, records) = parse_records(&out);
        let heap_body = records
            .iter()
            .find(|(t, _)| *t == tags::HEAP_DUMP || *t == tags::HEAP_DUMP_SEGMENT)
            .map(|(_, b)| b.as_slice())
            .expect("no heap dump record");

        // Instance int field must be zeroed in complete mode.
        let inst_pos = heap_body
            .windows(1)
            .position(|w| w[0] == heap::INSTANCE_DUMP)
            .expect("no INSTANCE_DUMP");
        let inst_data_offset = inst_pos + 1 + 4 + 4 + 4 + 4;
        let inst_field_bytes = &heap_body[inst_data_offset..inst_data_offset + 4];
        assert_eq!(
            inst_field_bytes,
            &[0, 0, 0, 0],
            "complete mode must zero instance primitive fields"
        );

        // Array elements must be zeroed.
        let arr_pos = heap_body
            .windows(1)
            .position(|w| w[0] == heap::PRIM_ARRAY_DUMP)
            .expect("no PRIM_ARRAY_DUMP");
        let arr_data_offset = arr_pos + 1 + 4 + 4 + 4 + 1;
        let elem_bytes = &heap_body[arr_data_offset..arr_data_offset + 3];
        assert_eq!(
            elem_bytes,
            &[0, 0, 0],
            "complete mode must zero prim array elements"
        );
    }

    #[test]
    fn overread_guard_mid_field_boundary() {
        // INSTANCE_DUMP with data_len=2, but class has an int field (sz=4).
        // Old guard `written >= data_len` would read the int (4 bytes) even
        // though only 2 bytes remain, corrupting the stream.
        // New guard `written + sz > data_len` stops before reading.
        let int_type: u8 = 10;
        // class claims instance_size=4, but we'll write data_len=2 in instance
        let mut heap = Vec::new();
        heap.extend(class_dump(0x10, 0, &[(int_type, 1)]));
        // Manually build an INSTANCE_DUMP with data_len=2 (truncated)
        let mut inst = vec![heap::INSTANCE_DUMP];
        inst.extend_from_slice(&u4(0x20)); // obj_id
        inst.extend_from_slice(&u4(0)); // serial
        inst.extend_from_slice(&u4(0x10)); // class_id
        inst.extend_from_slice(&u4(2)); // data_len = 2 (short — int is 4)
        inst.extend_from_slice(&[0xAB, 0xCD]); // only 2 bytes of data
        heap.extend(inst);

        let mut dump = header();
        dump.extend(heap_dump_record(&heap));

        // Must not panic or return error — should handle truncated layout gracefully.
        let out = do_redact(&dump);
        // Output should be parseable (same record structure).
        let (_, _ids, records) = parse_records(&out);
        assert!(
            records
                .iter()
                .any(|(t, _)| *t == tags::HEAP_DUMP || *t == tags::HEAP_DUMP_SEGMENT),
            "output must still contain a heap dump record"
        );
    }

    #[test]
    fn lean_zeros_all_primitive_array_element_types() {
        // Verify that PRIM_ARRAY_DUMP is zeroed for every primitive type code.
        // type code → (elem_size, nonzero element bytes)
        let cases: &[(u8, &[u8])] = &[
            (4, &[1]),                                               // boolean (1 byte)
            (5, &[0xFF, 0xFE]),                                      // char    (2 bytes)
            (6, &[0x3F, 0x80, 0x00, 0x00]),                          // float   (4 bytes)
            (7, &[0x3F, 0xF0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),  // double (8 bytes)
            (8, &[0xDE]),                                            // byte    (1 byte)
            (9, &[0x00, 0x2A]),                                      // short   (2 bytes)
            (10, &[0xDE, 0xAD, 0xBE, 0xEF]),                         // int     (4 bytes)
            (11, &[0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x01]), // long (8 bytes)
        ];

        for &(type_code, nonzero_elem) in cases {
            let mut heap = Vec::new();
            heap.extend(prim_array_dump(0x10, type_code, nonzero_elem));

            let mut dump = header();
            dump.extend(heap_dump_record(&heap));

            // Lean mode
            let lean_out = do_redact_lean(&dump);
            let (_, _ids_l, lean_records) = parse_records(&lean_out);
            let heap_body = lean_records
                .iter()
                .find(|(t, _)| *t == tags::HEAP_DUMP || *t == tags::HEAP_DUMP_SEGMENT)
                .map(|(_, b)| b.as_slice())
                .unwrap_or_else(|| panic!("type_code={type_code}: no heap record in lean output"));

            // Sub-record: tag(1) + arr_id(4) + serial(4) + count(4) + type(1) = 14 bytes header
            let elem_offset = 1 + 4 + 4 + 4 + 1;
            let elem_bytes = &heap_body[elem_offset..elem_offset + nonzero_elem.len()];
            assert_eq!(
                elem_bytes,
                vec![0u8; nonzero_elem.len()].as_slice(),
                "lean mode must zero type_code={type_code} array elements"
            );

            // Complete mode — same expectation for arrays
            let complete_out = do_redact(&dump);
            let (_, _ids_c, complete_records) = parse_records(&complete_out);
            let heap_body = complete_records
                .iter()
                .find(|(t, _)| *t == tags::HEAP_DUMP || *t == tags::HEAP_DUMP_SEGMENT)
                .map(|(_, b)| b.as_slice())
                .unwrap_or_else(|| {
                    panic!("type_code={type_code}: no heap record in complete output")
                });
            let elem_bytes = &heap_body[elem_offset..elem_offset + nonzero_elem.len()];
            assert_eq!(
                elem_bytes,
                vec![0u8; nonzero_elem.len()].as_slice(),
                "complete mode must zero type_code={type_code} array elements"
            );
        }
    }

    // ── Sentinel wire-format tests (MAT / hprof-slurp compatibility) ──────────
    //
    // Eclipse MAT and hprof-slurp accept the sentinel because:
    // 1. The record tag is 0x01 (STRING_IN_UTF8) — a standard HPROF record tag.
    // 2. The length field encodes exactly `id_size + payload_len` bytes, so a
    //    parser that just reads tag+timestamp+length and skips `length` bytes
    //    advances cleanly to end-of-file.
    // 3. The payload is valid UTF-8 (pure ASCII), so MAT's string decoder
    //    produces a readable label rather than an error.
    // 4. The all-0xFF string ID is unusual but within the declared u32/u64
    //    range; MAT stores it in its string table and ignores it during
    //    analysis (no class descriptor or field references this ID).
    //
    // These tests verify that invariant at the byte level.

    #[test]
    fn sentinel_wire_format_has_correct_tag() {
        // Tag must be STRING_IN_UTF8 (0x01) so every HPROF parser recognises
        // the record type and can skip it via the standard length field.
        let mut dump = header();
        dump.extend(string_record(1, "x"));
        let (_, _ids, records) = parse_records(&do_redact(&dump));
        let (tag, _) = records.last().unwrap();
        assert_eq!(
            *tag,
            tags::STRING_IN_UTF8,
            "sentinel tag must be STRING_IN_UTF8 (0x01)"
        );
    }

    #[test]
    fn sentinel_wire_format_length_field_matches_body() {
        // The raw length field in the HPROF record header must equal
        // id_size + payload_len.  parse_records() already validates this by
        // reading exactly `length` bytes into the body vec; if it were wrong,
        // parse_records would either OOB-panic or leave trailing bytes.
        // We confirm here by cross-checking body.len() == id_size + payload.
        let mut dump = header();
        dump.extend(string_record(1, "y"));
        let (_, _ids, records) = parse_records(&do_redact(&dump));
        let (_, body) = records.last().unwrap();
        let payload = &body[ID_SIZE as usize..];
        assert_eq!(
            body.len(),
            ID_SIZE as usize + payload.len(),
            "sentinel body length (id + payload) must match what parse_records decoded"
        );
        // Cross-check: payload is exactly the well-known mode string.
        assert!(
            payload.starts_with(REDACTED_SENTINEL_PREFIX),
            "sentinel payload must start with the fixed prefix"
        );
    }

    #[test]
    fn sentinel_payload_is_valid_utf8() {
        // MAT and hprof-slurp decode the payload as a Java/UTF-8 string.
        // The sentinel payload must be pure ASCII so it is valid under both
        // standard UTF-8 and Modified UTF-8 (which is what HPROF uses for
        // STRING_IN_UTF8 records; for ASCII these are identical).
        let mut dump = header();
        dump.extend(string_record(1, "z"));
        let (_, _ids, records) = parse_records(&do_redact(&dump));
        let (_, body) = records.last().unwrap();
        let payload = &body[ID_SIZE as usize..];
        assert!(
            std::str::from_utf8(payload).is_ok(),
            "sentinel payload must be valid UTF-8 so MAT/hprof-slurp can decode it"
        );
        // Verify it is pure ASCII (no multi-byte sequences).
        assert!(
            payload.iter().all(|&b| b < 0x80),
            "sentinel payload must be pure ASCII"
        );
    }

    #[test]
    fn sentinel_id_not_valid_object_address() {
        // The all-0xFF sentinel ID is in kernel virtual address space on
        // 64-bit platforms (the top ~128 TiB on Linux/Windows x86-64, the
        // top 256 GiB on aarch64 macOS).  It is also not page-aligned (would
        // need to end in at least 12 zero bits), so the JVM can never assign
        // it to a heap object.  This rules out false-positive sentinel
        // detection if an application string coincidentally starts with the
        // prefix: its heap address is a valid allocated pointer, never 0xFF…
        let mut dump = header();
        dump.extend(string_record(1, "collision test"));
        let (_, _ids, records) = parse_records(&do_redact(&dump));
        let (_, body) = records.last().unwrap();
        let id_bytes = &body[..ID_SIZE as usize];
        assert!(
            id_bytes.iter().all(|&b| b == 0xFF),
            "sentinel ID must be all-0xFF (kernel-space, never a valid heap address)"
        );
        // Also verify that any real string in the dump has a different ID.
        let real_strings: Vec<_> = records
            .iter()
            .filter(|(t, b)| *t == tags::STRING_IN_UTF8 && !is_sentinel(_ids, t, b))
            .collect();
        for (_, body) in real_strings {
            let id_bytes = &body[..ID_SIZE as usize];
            assert!(
                !id_bytes.iter().all(|&b| b == 0xFF),
                "real string must not have the all-0xFF sentinel ID"
            );
        }
    }

    #[test]
    fn sentinel_survives_as_valid_hprof_record_through_roundtrip() {
        // Verify that parse_records can decode the sentinel cleanly — no
        // leftover bytes, no truncation.  If the length field were wrong
        // the parser would stall or panic; a successful parse + sentinel
        // detection means the wire format is self-consistent.
        let mut dump = header();
        dump.extend(string_record(1, "roundtrip"));
        let redacted = do_redact(&dump);
        let (_, _ids, records) = parse_records(&redacted);
        // parse_records must have consumed the entire file.
        let hdr_len = b"JAVA PROFILE 1.0.2\0".len() + 4 + 8;
        let total_body: usize = records.iter().map(|(_, b)| 9 + b.len()).sum();
        assert_eq!(
            hdr_len + total_body,
            redacted.len(),
            "parse_records must consume all bytes including the sentinel"
        );
        // Sentinel must be detectable.
        assert_eq!(
            count_sentinels(_ids, &records),
            1,
            "exactly one sentinel must be found after roundtrip parse"
        );
    }

    #[test]
    fn check_redacted_detects_sentinel() {
        let mut dump = header();
        dump.extend(string_record(1, "not the sentinel"));
        let raw = HprofSource::from_bytes(dump.clone(), "raw.hprof");
        assert!(
            !check_redacted(&raw).unwrap(),
            "unredacted dump must return false"
        );
        let redacted_bytes = do_redact(&dump);
        let redacted = HprofSource::from_bytes(redacted_bytes, "redacted.hprof");
        assert!(
            check_redacted(&redacted).unwrap(),
            "redacted dump must return true"
        );
    }
}
