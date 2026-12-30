//! Disk cache for analysis results — avoids re-running the 5–15 min pipeline.
//!
//! # Layout
//!
//! `<dump_path>.hprof-cache/<hash>/`
//! - `report.json.zst`   — full Report JSON, zstd-3
//! - `pass1.bin.zst`     — Pass1Snapshot (bincode), zstd-3
//! - `arrays.bin`        — 6 dense arrays in indexed format (seekable)
//! - `graph.bin`         — forward/inbound edges (delta-encoded + zstd-3), Graph mode only
//! - `offsets.bin`       — per-object HPROF byte offsets (delta-encoded i64, zstd-3)
//!
//! `hash` = hex(first-64-bytes-of-dump ++ file-size-le8 ++ mtime-ns-le8).
//! Cache busts automatically on any change to the dump file.
//!
//! # File format
//!
//! Both `arrays.bin`, `graph.bin`, and `offsets.bin` share a seekable indexed format:
//! ```text
//! [4B magic: b"HPCA"] [2B version: u16 LE = VERSION] [1B n_arrays]
//! [index: n × { name[16B], offset: u64 LE, len: u64 LE }]
//! [data: concatenated independent zstd frames, one per array]
//! ```

#![allow(dead_code)]

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::{pass1::Pass1Snapshot, report::Report};

// ── File format constants ─────────────────────────────────────────────────────

const MAGIC: &[u8; 4] = b"HPCA";
// NOTE: `is_valid()` gates the ENTIRE disk cache (arrays.bin + pass1.bin.zst +
// report.json.zst [+ graph.bin]) on this one check_magic() call against
// arrays.bin alone — report.json.zst's own staleness check is ONLY
// `.exists()`, never content-based (see is_valid() below). That means this
// VERSION is the ONLY thing that invalidates a stale cached Report when
// report-BUILDING logic changes (a new/changed triage rule, a new model
// field, a bug fix in build_model/build_system_overview/etc.) even though
// nothing about the raw array FORMAT changed. Confirmed empirically during
// development: a triage-rule change silently had no effect on an
// already-cached dump until this constant was bumped, because arrays_ok
// stayed true and the stale report.json.zst was served as-is. Bump this on
// any change that could alter the CONTENT of a freshly-built Report, not
// just on raw array-format changes.
pub(crate) const VERSION: u16 = 38; // 38: arrays.bin may carry the per-object `kind` + `class_ids` query tables (`--cache`); 37: anchor states the held object's own size (owner_static_target_retained), deep chain dropped under the SubList signal, zero-filled constant arrays, sparse arrays not double-counted, sentinel clause only when it matters; 36: oom-thrower is a last straw whenever another warning+ signal explains the heap; triage feedback line; 35: oom-thrower + dominant-primitive-array rules, static-field-anchor names the field target (owner_static_target_class), GC Waste is info below 32 MB; 34: map-entry triage no longer calls a dominated key a value; 33: treeified hash bins (real collisions) in collections + hash-collision-treeified rule; 32: triage fixes (diffuse headline is Info, shutdown-hook count, component imbalance among app loaders, static owner naming, waste dedup); 31: empty-collection heap share + severity, big-drop no-dominant-child wording, deduped thread locals; 30: UTF-16 byte[] Strings decode little-endian (thread names, dup samples); 29: report content fixes (no-overlap roll-ups, per-path multi-hop holders, histogram without 0-instance rows, resource handles, triage consolidation)
const ENTRY_SIZE: usize = 16 + 8 + 8; // name[16] + offset:u64 + len:u64

// ── CacheMode ────────────────────────────────────────────────────────────────

/// Which layers to write/check in the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMode {
    /// report.json.zst + pass1.bin.zst + arrays.bin (default)
    Full,
    /// Full + graph.bin (forward/inbound CSR; 210–680 MB after delta+zstd-3)
    Graph,
}

// ── Raw data handed to CacheDir for writing ──────────────────────────────────

/// Raw arrays from pass2, slices only (no allocation).
pub struct ArraysForCache<'a> {
    pub shallow: &'a [u32],
    pub class_idx: &'a [u32],
    pub idom: &'a [u32],
    pub retained: &'a [u64],
    pub dc_off: &'a [u32],
    pub dc_tgt: &'a [u32],
    pub n_objects: usize,
    /// Pre-encoded `kind` / `class_ids` frames ([`encode_query_tables`]) when the
    /// cache is written query-ready (`--cache`); stored as extra entries of
    /// `arrays.bin` so `ReplCache::from_disk` can answer OQL without the dump.
    pub query_tables: Option<&'a QueryTableFrames>,
}

/// zstd frames of the per-object `kind` (0=instance, 1=object array,
/// 2=primitive array, 3=class object) and `class_ids` (index into the pass-1
/// class-address table, or the element type code of a primitive array) arrays.
pub struct QueryTableFrames {
    pub kind: Vec<u8>,
    pub class_ids: Vec<u8>,
}

/// Compress the query tables once pass 1 has them, so they can be held (small)
/// until `arrays.bin` is written without keeping the dense arrays alive.
pub fn encode_query_tables(kind: &[u8], class_ids: &[u32]) -> io::Result<QueryTableFrames> {
    Ok(QueryTableFrames {
        kind: zstd::encode_all(kind, 3)?,
        class_ids: zstd_compress_u32(class_ids)?,
    })
}

/// Graph-mode extras (opt-in with --with-graph).
pub struct GraphForCache<'a> {
    pub fwd_off: &'a [u32],
    pub fwd_tgt: &'a [u32],
    pub inb_off: &'a [u32],
    pub inb_tgt: &'a [u32],
    /// Only when --ref-paths was used.
    pub fwd_field_idx: Option<&'a [u16]>,
}

// ── CachedSession ─────────────────────────────────────────────────────────────

/// Everything loaded from a valid cache.
pub struct CachedSession {
    pub dump_path: PathBuf,
    pub report: Report,
    pub pass1: Pass1Snapshot,
    pub cache: CacheDir,
    pub mode: CacheMode,
    /// Dense pass2 class name table: index = class_idx value → class name string.
    pub class_names: Vec<String>,
    /// Dense class-index → class-object-address table: index = class_idx → HPROF class address.
    /// 0 means no address (bootstrap-only or primitive-array synthetic row).
    pub class_idx_addrs: Vec<u64>,
    /// Field-name pool for resolving fwd_field_idx entries.  Only present when
    /// the cache was built with `with_graph=true` and had field-path data.
    pub field_name_pool: Option<Vec<String>>,
}

// ── CacheDir ──────────────────────────────────────────────────────────────────

pub struct CacheDir {
    pub path: PathBuf,
}

impl CacheDir {
    /// Compute (but do NOT create) the per-dump cache root directory:
    /// `<dump_dir>/<dump_name>.hprof-cache`. Unlike [`Self::for_dump`] this
    /// has no filesystem side effects, so listing/clearing commands can
    /// enumerate entries without eagerly materializing an empty dir.
    pub fn cache_root_for(dump: &Path) -> io::Result<PathBuf> {
        let mut dir = dump.to_path_buf();
        // Append ".hprof-cache/<hash>" alongside the dump.
        let name = dir
            .file_name()
            .map(|n| format!("{}.hprof-cache", n.to_string_lossy()))
            .unwrap_or_else(|| "dump.hprof-cache".to_string());
        dir.pop();
        dir.push(name);
        Ok(dir)
    }

    /// Compute (or create) the cache directory for the given dump file.
    pub fn for_dump(dump: &Path) -> io::Result<Self> {
        let dir = Self::cache_root_for(dump)?;
        let dir = dir.join(dump_hash(dump)?);
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    /// Like [`Self::for_dump`] but never creates anything: `None` when the dump
    /// has no cache directory yet (or it cannot be examined). Read-only users
    /// (`query`) must not litter the dump's directory or fail on a read-only one.
    pub fn existing_for_dump(dump: &Path) -> Option<Self> {
        let dir = Self::cache_root_for(dump).ok()?.join(dump_hash(dump).ok()?);
        dir.is_dir().then_some(Self { path: dir })
    }

    /// True if the cache is valid for `mode` (checks magic of required files).
    pub fn is_valid(&self, mode: CacheMode) -> bool {
        let arrays_ok = check_magic(&self.path.join("arrays.bin"));
        // CACHE-01/02: validate zstd magic (0xFD2FB528) instead of just .exists().
        // A zero-byte file from a crash, or a truncated write, fails the magic check.
        let pass1_ok = check_zstd_magic(&self.path.join("pass1.bin.zst"));
        let report_ok = check_zstd_magic(&self.path.join("report.json.zst"));
        let class_names_ok = check_zstd_magic(&self.path.join("class_names.json.zst"));
        let base_ok = report_ok && pass1_ok && arrays_ok && class_names_ok;
        if mode == CacheMode::Graph {
            // H2: verify graph.bin actually contains the inbound-CSR sections, not
            // just valid magic. An older graph.bin (written before inbound CSR was
            // added) passes the magic check but has no inb_off/inb_tgt entries,
            // causing a CacheMissing error later. Probing the index here forces a
            // cache rebuild so the MCP server gets a fully-populated graph.bin.
            let graph_path = self.path.join("graph.bin");
            let graph_ok = check_magic(&graph_path)
                && seek_to_entry(&graph_path, "inb_off")
                    .ok()
                    .flatten()
                    .is_some();
            base_ok && graph_ok
        } else {
            base_ok
        }
    }

    // ── Report layer ──────────────────────────────────────────────────────────

    pub fn write_report(&self, r: &Report) -> io::Result<()> {
        let json = serde_json::to_vec(r).map_err(io::Error::other)?;
        write_zstd(&self.path.join("report.json.zst"), &json)
    }

    pub fn read_report(&self) -> io::Result<Option<Report>> {
        let path = self.path.join("report.json.zst");
        let bytes = match read_zstd(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other)
    }

    /// Write the dense pass2 class name table (index = class_idx value → name).
    pub fn write_class_names(&self, names: &[String]) -> io::Result<()> {
        let json = serde_json::to_vec(names).map_err(io::Error::other)?;
        write_zstd(&self.path.join("class_names.json.zst"), &json)
    }

    /// Read the class name table written by `write_class_names`.
    pub fn read_class_names(&self) -> io::Result<Option<Vec<String>>> {
        let path = self.path.join("class_names.json.zst");
        let bytes = match read_zstd(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other)
    }

    /// Write the dense class-index → class-object-address table (index = class_idx → addr).
    pub fn write_class_idx_addrs(&self, addrs: &[u64]) -> io::Result<()> {
        let bytes: Vec<u8> = addrs.iter().flat_map(|a| a.to_le_bytes()).collect();
        write_zstd(&self.path.join("class_idx_addrs.bin.zst"), &bytes)
    }

    /// Read the class-index → class-object-address table.
    pub fn read_class_idx_addrs(&self) -> io::Result<Option<Vec<u64>>> {
        let path = self.path.join("class_idx_addrs.bin.zst");
        let bytes = match read_zstd(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if bytes.len() % 8 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "class_idx_addrs size not a multiple of 8",
            ));
        }
        Ok(Some(
            bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect(),
        ))
    }

    // ── Pass1 layer ───────────────────────────────────────────────────────────

    pub fn write_pass1(&self, p: &Pass1Snapshot) -> io::Result<()> {
        let bin = bincode::serde::encode_to_vec(p, bincode::config::standard())
            .map_err(io::Error::other)?;
        write_zstd(&self.path.join("pass1.bin.zst"), &bin)
    }

    pub fn read_pass1(&self) -> io::Result<Option<Pass1Snapshot>> {
        let path = self.path.join("pass1.bin.zst");
        let bytes = match read_zstd(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let (mut snap, _) = bincode::serde::decode_from_slice::<Pass1Snapshot, _>(
            &bytes,
            bincode::config::standard(),
        )
        .map_err(io::Error::other)?;
        // Snapshots written before cycle-breaking existed may still contain a
        // superclass cycle; repair on read so every walker terminates.
        crate::pass1::break_superclass_cycles(&mut snap.class_map);
        Ok(Some(snap))
    }

    // ── Array layer ───────────────────────────────────────────────────────────

    pub fn write_arrays(&self, a: &ArraysForCache) -> io::Result<()> {
        let names = [
            "shallow",
            "class_idx",
            "idom",
            "retained",
            "dc_off",
            "dc_tgt",
        ];
        let mut frames: Vec<Vec<u8>> = vec![
            zstd_compress_u32(a.shallow)?,
            zstd_compress_u32(a.class_idx)?,
            zstd_compress_u32(a.idom)?,
            zstd_compress_u64(a.retained)?,
            zstd_compress_u32(a.dc_off)?,
            zstd_compress_u32(a.dc_tgt)?,
        ];
        let mut names: Vec<&str> = names.to_vec();
        if let Some(q) = a.query_tables {
            names.extend(["kind", "class_ids"]);
            frames.push(q.kind.clone());
            frames.push(q.class_ids.clone());
        }
        write_indexed_file(&self.path.join("arrays.bin"), &names, &frames)
    }

    /// Add the query tables to an `arrays.bin` that lacks them, keeping every
    /// existing frame byte-for-byte (the `--cache` back-fill of an older cache).
    pub fn add_query_tables(&self, q: &QueryTableFrames) -> io::Result<()> {
        let path = self.path.join("arrays.bin");
        let Some((mut f, entries)) = read_index(&path)? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "arrays.bin missing or from another cache version",
            ));
        };
        let mut names: Vec<String> = Vec::new();
        let mut frames: Vec<Vec<u8>> = Vec::new();
        for (name, off, len) in entries {
            let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            let n = String::from_utf8_lossy(&name[..end]).into_owned();
            if n == "kind" || n == "class_ids" {
                continue;
            }
            f.seek(SeekFrom::Start(off))?;
            let mut buf = vec![0u8; len as usize];
            f.read_exact(&mut buf)?;
            names.push(n);
            frames.push(buf);
        }
        names.push("kind".into());
        frames.push(q.kind.clone());
        names.push("class_ids".into());
        frames.push(q.class_ids.clone());
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        write_indexed_file(&path, &refs, &frames)
    }

    /// The query tables `(kind, class_ids)` stored in `arrays.bin`, or `None`
    /// when the cache was written without `--cache`.
    pub fn read_query_tables(&self) -> io::Result<Option<(Vec<u8>, Vec<u32>)>> {
        let path = self.path.join("arrays.bin");
        let Some((f, len)) = seek_to_entry(&path, "kind")? else {
            return Ok(None);
        };
        let kind = decompress_zstd_frame(f, len)?;
        let Some(ids) = read_u32_array(&path, "class_ids")? else {
            return Ok(None);
        };
        Ok(Some((kind, ids)))
    }

    /// True when `arrays.bin` carries the query tables.
    pub fn has_query_tables(&self) -> bool {
        seek_to_entry(&self.path.join("arrays.bin"), "class_ids")
            .ok()
            .flatten()
            .is_some()
    }

    /// One-line reason this cache cannot serve queries from disk, or `None`
    /// when it can. Mirrors the checks of `ReplCache::from_disk`.
    pub fn query_cache_problem(&self) -> Option<String> {
        if !self.is_valid(CacheMode::Full) {
            return Some(
                "cache invalid or stale (an analysis never finished, or the analyzer's cache \
                 version changed)"
                    .into(),
            );
        }
        if !self.has_query_tables() {
            return Some(
                "cache lacks the query tables `kind`/`class_ids` (written without --cache); \
                 run `heap report --cache <dump>`"
                    .into(),
            );
        }
        if !self.path.join("offsets.bin").exists() {
            return Some("cache lacks offsets.bin; run `heap load <dump>` again".into());
        }
        None
    }

    // ── Graph layer ───────────────────────────────────────────────────────────

    pub fn write_graph(&self, g: &GraphForCache) -> io::Result<()> {
        let mut names: Vec<&str> = vec!["fwd_off", "fwd_tgt", "inb_off", "inb_tgt"];
        let mut frames: Vec<Vec<u8>> = vec![
            zstd_compress_u32(g.fwd_off)?,
            zstd_compress_delta_u32(g.fwd_tgt)?,
            zstd_compress_u32(g.inb_off)?,
            zstd_compress_delta_u32(g.inb_tgt)?,
        ];
        if let Some(fi) = g.fwd_field_idx {
            names.push("fwd_field_idx");
            frames.push(zstd_compress_delta_u16(fi)?);
        }
        write_indexed_file(&self.path.join("graph.bin"), &names, &frames)
    }

    // ── Seek-based reads ──────────────────────────────────────────────────────

    pub fn read_shallow(&self) -> io::Result<Option<Vec<u32>>> {
        read_u32_array(&self.path.join("arrays.bin"), "shallow")
    }

    pub fn read_class_idx(&self) -> io::Result<Option<Vec<u32>>> {
        read_u32_array(&self.path.join("arrays.bin"), "class_idx")
    }

    pub fn read_idom(&self) -> io::Result<Option<Vec<u32>>> {
        read_u32_array(&self.path.join("arrays.bin"), "idom")
    }

    pub fn read_retained(&self) -> io::Result<Option<Vec<u64>>> {
        read_u64_array(&self.path.join("arrays.bin"), "retained")
    }

    /// Returns `(dc_off, dc_tgt)` or `None` if not cached.
    pub fn read_dominator_children(&self) -> io::Result<Option<(Vec<u32>, Vec<u32>)>> {
        let off = read_u32_array(&self.path.join("arrays.bin"), "dc_off")?;
        let tgt = read_u32_array(&self.path.join("arrays.bin"), "dc_tgt")?;
        Ok(match (off, tgt) {
            (Some(o), Some(t)) => Some((o, t)),
            _ => None,
        })
    }

    /// Returns `(fwd_off, fwd_tgt)` or `None` if graph not cached.
    pub fn read_forward_edges(&self) -> io::Result<Option<(Vec<u32>, Vec<u32>)>> {
        let off = read_u32_array(&self.path.join("graph.bin"), "fwd_off")?;
        let tgt = read_delta_u32_array(&self.path.join("graph.bin"), "fwd_tgt")?;
        Ok(match (off, tgt) {
            (Some(o), Some(t)) => Some((o, t)),
            _ => None,
        })
    }

    /// Returns `(inb_off, inb_tgt)` or `None` if graph not cached.
    pub fn read_inbound_csr(&self) -> io::Result<Option<(Vec<u32>, Vec<u32>)>> {
        let off = read_u32_array(&self.path.join("graph.bin"), "inb_off")?;
        let tgt = read_delta_u32_array(&self.path.join("graph.bin"), "inb_tgt")?;
        Ok(match (off, tgt) {
            (Some(o), Some(t)) => Some((o, t)),
            _ => None,
        })
    }

    /// Returns the forward edge field-name indices, or `None` if not cached.
    pub fn read_fwd_field_idx(&self) -> io::Result<Option<Vec<u16>>> {
        read_delta_u16_array(&self.path.join("graph.bin"), "fwd_field_idx")
    }

    /// Persist the field-name pool (index 0 = "" sentinel) alongside graph.bin.
    pub fn write_field_name_pool(&self, pool: &[String]) -> io::Result<()> {
        let json = serde_json::to_vec(pool).map_err(|e| std::io::Error::other(e.to_string()))?;
        write_zstd(&self.path.join("field_name_pool.json.zst"), &json)
    }

    /// Read the field-name pool back from cache.
    pub fn read_field_name_pool(&self) -> io::Result<Option<Vec<String>>> {
        let path = self.path.join("field_name_pool.json.zst");
        let bytes = match read_zstd(&path) {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        let pool: Vec<String> =
            serde_json::from_slice(&bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Some(pool))
    }

    /// Delete all files in the cache directory.
    pub fn clear(&self) -> io::Result<()> {
        if self.path.exists() {
            fs::remove_dir_all(&self.path)?;
            fs::create_dir_all(&self.path)?;
        }
        Ok(())
    }

    /// Total bytes used by all files in the cache directory.
    pub fn size_bytes(&self) -> u64 {
        dir_size(&self.path)
    }

    // ── Object-offset layer ───────────────────────────────────────────────────

    /// Write per-object HPROF record offsets to `offsets.bin` (delta-encoded,
    /// zstd-3). Used by `jsonify` and `heap inspect` to seek directly to an
    /// object's record without rescanning the dump.
    #[cfg(feature = "native")]
    pub fn write_hprof_offsets(&self, offs: &[u64]) -> io::Result<()> {
        let frame = encode_delta_u64_zstd(offs)?;
        write_indexed_file(&self.path.join("offsets.bin"), &["offsets"], &[frame])
    }

    /// Read `offsets.bin`. Returns `None` when the cache predates offset
    /// capture — callers must degrade gracefully.
    #[cfg(feature = "native")]
    pub fn read_hprof_offsets(&self) -> io::Result<Option<Vec<u64>>> {
        read_delta_u64_array(&self.path.join("offsets.bin"), "offsets")
    }

    /// Stream `offsets.bin` and return `(dense index, offset)` only for the
    /// indices `want` accepts, without materialising the whole table (8 bytes per
    /// object). `None` when the cache has no offsets.
    #[cfg(feature = "native")]
    pub fn read_hprof_offsets_filtered(
        &self,
        want: &dyn Fn(u32) -> bool,
    ) -> io::Result<Option<Vec<(u32, u64)>>> {
        use std::io::Read;
        let Some((f, len)) = seek_to_entry(&self.path.join("offsets.bin"), "offsets")? else {
            return Ok(None);
        };
        let mut dec = zstd::Decoder::new(io::BufReader::new(f.take(len as u64)))?;
        let mut buf = vec![0u8; 1 << 20];
        let mut out = Vec::new();
        let (mut acc, mut idx, mut carry) = (0i64, 0u32, 0usize);
        loop {
            let n = dec.read(&mut buf[carry..])?;
            if n == 0 {
                break;
            }
            let end = carry + n;
            let whole = end / 8 * 8;
            for c in buf[..whole].chunks_exact(8) {
                acc = acc.wrapping_add(i64::from_le_bytes(c.try_into().expect("chunk of 8")));
                if want(idx) {
                    out.push((idx, acc as u64));
                }
                idx += 1;
            }
            buf.copy_within(whole..end, 0);
            carry = end - whole;
        }
        Ok(Some(out))
    }

    /// True when `offsets.bin` is present in the cache directory.
    #[cfg(feature = "native")]
    pub fn has_hprof_offsets(&self) -> bool {
        self.path.join("offsets.bin").exists()
    }

    /// Path to the gz block index inside this cache directory.
    #[cfg(feature = "native")]
    pub fn gz_index_path(&self) -> std::path::PathBuf {
        self.path.join("gz_index.bin")
    }

    /// True when `gz_index.bin` is present in the cache directory.
    #[cfg(feature = "native")]
    pub fn has_gz_index(&self) -> bool {
        self.gz_index_path().exists()
    }

    /// Build the gz block index for `gz_path` and write it to this cache dir.
    /// This performs a full sequential decompression pass — can take minutes.
    #[cfg(feature = "native")]
    pub fn write_gz_index(&self, gz_path: &Path) -> io::Result<()> {
        crate::gzindex::build(gz_path, &self.gz_index_path())
    }
}

// ── Indexed file format ───────────────────────────────────────────────────────

/// Write the HPCA indexed format: magic + version + index + zstd frames.
fn write_indexed_file(path: &Path, names: &[&str], frames: &[Vec<u8>]) -> io::Result<()> {
    assert_eq!(names.len(), frames.len());
    let n = names.len();
    if n > 255 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("indexed file: array count {n} exceeds 255"),
        ));
    }
    let index_bytes = n * ENTRY_SIZE;
    let header_bytes = 4 + 2 + 1 + index_bytes; // magic + version + n_arrays + index
    let mut offset = header_bytes as u64;
    let mut entries: Vec<(u64, u64)> = Vec::with_capacity(n);
    for frame in frames {
        let len = frame.len() as u64;
        entries.push((offset, len));
        offset += len;
    }

    let tmp = unique_tmp(path);
    let mut f = File::create(&tmp)?;
    f.write_all(MAGIC)?;
    f.write_all(&VERSION.to_le_bytes())?;
    let n_u8 = u8::try_from(n).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("write_indexed_file: array count {n} > 255"),
        )
    })?;
    f.write_all(&[n_u8])?;
    for (i, &name) in names.iter().enumerate() {
        let mut name_bytes = [0u8; 16];
        let nb = name.as_bytes();
        name_bytes[..nb.len().min(16)].copy_from_slice(&nb[..nb.len().min(16)]);
        f.write_all(&name_bytes)?;
        f.write_all(&entries[i].0.to_le_bytes())?;
        f.write_all(&entries[i].1.to_le_bytes())?;
    }
    for frame in frames {
        f.write_all(frame)?;
    }
    f.flush()?;
    drop(f);
    fs::rename(&tmp, path)
}

/// Check that a file starts with the HPCA magic bytes AND the expected VERSION.
///
/// Previously only the 4-byte magic was checked; a VERSION bump (due to a schema
/// change) would silently serve stale data from the old cache instead of
/// invalidating it and triggering a fresh analysis run.
fn check_magic(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    // Read 6 bytes: 4 magic + 2 version LE
    let mut buf = [0u8; 6];
    f.read_exact(&mut buf).is_ok()
        && &buf[..4] == MAGIC
        && u16::from_le_bytes([buf[4], buf[5]]) == VERSION
}

/// CACHE-01/02: Check that a file starts with the zstd frame magic (0xFD2FB528 LE).
/// A zero-byte file from a crash, or stale data from another format, fails this check.
fn check_zstd_magic(path: &Path) -> bool {
    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4];
    f.read_exact(&mut buf).is_ok() && buf == ZSTD_MAGIC
}

/// Read the array index header from an indexed file.
#[allow(clippy::type_complexity)]
fn read_index(path: &Path) -> io::Result<Option<(File, Vec<([u8; 16], u64, u64)>)>> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Ok(None);
    }
    let mut ver = [0u8; 2];
    f.read_exact(&mut ver)?;
    if u16::from_le_bytes(ver) != VERSION {
        return Ok(None);
    }
    let mut n_buf = [0u8; 1];
    f.read_exact(&mut n_buf)?;
    let n = n_buf[0] as usize;
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        let mut name = [0u8; 16];
        let mut off = [0u8; 8];
        let mut len = [0u8; 8];
        f.read_exact(&mut name)?;
        f.read_exact(&mut off)?;
        f.read_exact(&mut len)?;
        entries.push((name, u64::from_le_bytes(off), u64::from_le_bytes(len)));
    }
    Ok(Some((f, entries)))
}

/// Find an entry by name and seek to it, returning (file, compressed_len).
fn seek_to_entry(path: &Path, entry_name: &str) -> io::Result<Option<(File, usize)>> {
    let Some((mut f, entries)) = read_index(path)? else {
        return Ok(None);
    };
    let name_bytes = entry_name.as_bytes();
    for (name, offset, len) in entries {
        if name[..name_bytes.len().min(16)] == name_bytes[..name_bytes.len().min(16)]
            && (name_bytes.len() >= 16 || name[name_bytes.len()] == 0)
        {
            f.seek(SeekFrom::Start(offset))?;
            let len_usize = usize::try_from(len).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("read_indexed_file: frame length {len} > usize::MAX"),
                )
            })?;
            return Ok(Some((f, len_usize)));
        }
    }
    Ok(None)
}

// ── Array read helpers ────────────────────────────────────────────────────────

fn read_u32_array(path: &Path, name: &str) -> io::Result<Option<Vec<u32>>> {
    let Some((f, len)) = seek_to_entry(path, name)? else {
        return Ok(None);
    };
    let raw = decompress_zstd_frame(f, len)?;
    Ok(Some(le_bytes_to_u32(&raw)))
}

fn read_u64_array(path: &Path, name: &str) -> io::Result<Option<Vec<u64>>> {
    let Some((f, len)) = seek_to_entry(path, name)? else {
        return Ok(None);
    };
    let raw = decompress_zstd_frame(f, len)?;
    Ok(Some(le_bytes_to_u64(&raw)))
}

fn read_delta_u32_array(path: &Path, name: &str) -> io::Result<Option<Vec<u32>>> {
    let Some((f, len)) = seek_to_entry(path, name)? else {
        return Ok(None);
    };
    let raw = decompress_zstd_frame(f, len)?;
    let zigzag = le_bytes_to_u32(&raw);
    Ok(Some(undelta_zigzag_u32(&zigzag)))
}

// ── Compression helpers ───────────────────────────────────────────────────────

/// A temp path next to `path`, unique to this process and write. Cache files
/// are written to a temp file and renamed into place; a fixed temp name let two
/// processes on the same dump (e.g. an MCP server and a CLI run) write the same
/// temp file at once, so one renamed interleaved bytes into place ("incomplete
/// frame") and the other found its temp file gone ("No such file or
/// directory").
fn unique_tmp(path: &Path) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{}.{seq}", std::process::id()));
    path.with_file_name(name)
}

fn write_zstd(path: &Path, data: &[u8]) -> io::Result<()> {
    let enc = zstd::encode_all(data, 3)?;
    let tmp = unique_tmp(path);
    fs::write(&tmp, enc)?;
    fs::rename(&tmp, path)
}

fn read_zstd(path: &Path) -> io::Result<Vec<u8>> {
    let compressed = fs::read(path)?;
    zstd::decode_all(compressed.as_slice())
}

fn zstd_compress_u32(data: &[u32]) -> io::Result<Vec<u8>> {
    let raw = u32_to_le_bytes(data);
    zstd::encode_all(raw.as_slice(), 3)
}

fn zstd_compress_u64(data: &[u64]) -> io::Result<Vec<u8>> {
    let raw = u64_to_le_bytes(data);
    zstd::encode_all(raw.as_slice(), 3)
}

/// Delta-encode a u32 array (zigzag u32 deltas), then zstd-3.
/// Nearly-sorted arrays (like edge targets after dominator ordering) compress 20–50×.
/// Uses zigzag encoding so u32::MAX sentinels (idom vroot) round-trip without truncation.
fn zstd_compress_delta_u32(data: &[u32]) -> io::Result<Vec<u8>> {
    let mut zigzag: Vec<u32> = Vec::with_capacity(data.len());
    let mut prev = 0i64;
    for &v in data {
        let d = v as i64 - prev;
        // zigzag: even = non-negative, odd = negative
        let z = ((d << 1) ^ (d >> 63)) as u32;
        zigzag.push(z);
        prev = v as i64;
    }
    let raw = u32_to_le_bytes(&zigzag);
    zstd::encode_all(raw.as_slice(), 3)
}

/// Delta-encode a u16 array using i32 deltas (not i16 — field-index jumps can exceed 32767),
/// then zstd-3.
fn zstd_compress_delta_u16(data: &[u16]) -> io::Result<Vec<u8>> {
    let mut deltas: Vec<i32> = Vec::with_capacity(data.len());
    let mut prev = 0i32;
    for &v in data {
        let delta = v as i32 - prev;
        deltas.push(delta);
        prev = v as i32;
    }
    let raw = i32_to_le_bytes(&deltas);
    zstd::encode_all(raw.as_slice(), 3)
}

fn read_delta_u16_array(path: &Path, name: &str) -> io::Result<Option<Vec<u16>>> {
    let Some((f, len)) = seek_to_entry(path, name)? else {
        return Ok(None);
    };
    let raw = decompress_zstd_frame(f, len)?;
    let deltas = le_bytes_to_i32(&raw);
    let mut out = Vec::with_capacity(deltas.len());
    let mut acc = 0i32;
    for d in deltas {
        acc += d;
        out.push(acc as u16);
    }
    Ok(Some(out))
}

fn undelta_zigzag_u32(zigzag: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(zigzag.len());
    let mut acc = 0i64;
    for &z in zigzag {
        // decode zigzag: even → non-negative, odd → negative
        let d = if z & 1 == 0 {
            (z >> 1) as i64
        } else {
            !((z >> 1) as i64)
        };
        acc += d;
        out.push(acc as u32);
    }
    out
}

fn decompress_zstd_frame(mut f: File, compressed_len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; compressed_len];
    f.read_exact(&mut buf)?;
    zstd::decode_all(buf.as_slice())
}

// ── Byte-reinterpretation helpers ─────────────────────────────────────────────

fn u32_to_le_bytes(data: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 4);
    for &v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn u64_to_le_bytes(data: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 8);
    for &v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn i32_to_le_bytes(data: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 4);
    for &v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn le_bytes_to_u32(data: &[u8]) -> Vec<u32> {
    data.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn le_bytes_to_u64(data: &[u8]) -> Vec<u64> {
    data.chunks_exact(8)
        .map(|c| u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
        .collect()
}

fn le_bytes_to_i32(data: &[u8]) -> Vec<i32> {
    data.chunks_exact(4)
        .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

// ── Hash / filesystem helpers ──────────────────────────────────────────────────

/// Hash a dump file for cache-busting: hex(first-512-bytes ++ file-size-le8 ++ mtime-ns-le8).
fn dump_hash(path: &Path) -> io::Result<String> {
    let meta = fs::metadata(path)?;
    let file_size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_nanos().try_into().unwrap_or(u64::MAX))
        })
        .ok_or_else(|| {
            io::Error::other("mtime unavailable — cannot compute reliable cache hash")
        })?;

    let mut f = File::open(path)?;
    let mut header = [0u8; 512];
    let n = f.read(&mut header)?;
    let header = &header[..n];

    // Simple but collision-resistant hash: FNV-1a over all input bytes.
    let mut h: u64 = 14695981039346656037u64;
    for &b in header {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    for &b in &file_size.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    for &b in &mtime_ns.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    Ok(format!("{h:016x}"))
}

fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    rd.filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

// ── Delta-u64 codec (offsets.bin) ─────────────────────────────────────────────

/// Decode an `i64`-delta + zstd stream (written by [`encode_delta_u64_zstd`])
/// back to `u64` values. Returns `None` when the named entry is absent.
#[cfg(feature = "native")]
fn read_delta_u64_array(path: &std::path::Path, name: &str) -> io::Result<Option<Vec<u64>>> {
    let Some((f, len)) = seek_to_entry(path, name)? else {
        return Ok(None);
    };
    let raw = decompress_zstd_frame(f, len)?;
    let mut out = Vec::with_capacity(raw.len() / 8);
    let mut acc = 0i64;
    for c in raw.chunks_exact(8) {
        let d = i64::from_le_bytes(c.try_into().expect("chunks_exact(8)"));
        acc = acc.wrapping_add(d);
        out.push(acc as u64);
    }
    Ok(Some(out))
}

/// Delta-encode a `u64` slice as little-endian `i64` deltas and compress with
/// zstd-3. Object record offsets are near-monotonic in dense-id order, so the
/// deltas are small and compress well.
#[cfg(feature = "native")]
fn encode_delta_u64_zstd(data: &[u64]) -> io::Result<Vec<u8>> {
    use std::io::Write;
    const STAGE_BYTES: usize = 256 * 1024;
    let mut enc = zstd::Encoder::new(Vec::new(), 3)?;
    let mut buf: Vec<u8> = Vec::with_capacity(STAGE_BYTES);
    let mut prev = 0i64;
    for &v in data {
        let d = (v as i64).wrapping_sub(prev);
        prev = v as i64;
        buf.extend_from_slice(&d.to_le_bytes());
        if buf.len() >= STAGE_BYTES {
            enc.write_all(&buf)?;
            buf.clear();
        }
    }
    if !buf.is_empty() {
        enc.write_all(&buf)?;
    }
    enc.finish()
}

#[cfg(test)]
mod query_table_tests {
    use super::*;

    fn dir() -> (tempfile::TempDir, CacheDir) {
        let d = tempfile::tempdir().unwrap();
        let c = CacheDir {
            path: d.path().to_path_buf(),
        };
        (d, c)
    }

    fn arrays<'a>(q: Option<&'a QueryTableFrames>) -> ArraysForCache<'a> {
        ArraysForCache {
            shallow: &[16, 24, 32],
            class_idx: &[0, 1, 1],
            idom: &[3, 0, 0, 3],
            retained: &[72, 24, 32],
            dc_off: &[0, 1, 1, 1],
            dc_tgt: &[1],
            n_objects: 3,
            query_tables: q,
        }
    }

    #[test]
    fn query_tables_round_trip_through_arrays_bin() {
        let (_d, c) = dir();
        let q = encode_query_tables(&[0, 3, 2], &[7, 0, 5]).unwrap();
        c.write_arrays(&arrays(Some(&q))).unwrap();
        assert!(c.has_query_tables());
        let (kind, ids) = c.read_query_tables().unwrap().unwrap();
        assert_eq!(kind, vec![0, 3, 2]);
        assert_eq!(ids, vec![7, 0, 5]);
        // The other arrays are untouched by the extra entries.
        assert_eq!(c.read_shallow().unwrap().unwrap(), vec![16, 24, 32]);
        assert_eq!(c.read_retained().unwrap().unwrap(), vec![72, 24, 32]);
    }

    #[test]
    fn a_cache_without_the_tables_says_so_and_can_be_backfilled() {
        let (_d, c) = dir();
        c.write_arrays(&arrays(None)).unwrap();
        assert!(!c.has_query_tables());
        assert_eq!(c.read_query_tables().unwrap(), None);
        let q = encode_query_tables(&[1, 1, 0], &[2, 2, 9]).unwrap();
        c.add_query_tables(&q).unwrap();
        assert!(c.has_query_tables());
        assert_eq!(c.read_query_tables().unwrap().unwrap().1, vec![2, 2, 9]);
        // Every pre-existing frame survived the rewrite byte-for-byte.
        assert_eq!(c.read_shallow().unwrap().unwrap(), vec![16, 24, 32]);
        assert_eq!(c.read_idom().unwrap().unwrap(), vec![3, 0, 0, 3]);
        assert_eq!(c.read_retained().unwrap().unwrap(), vec![72, 24, 32]);
        // Adding again replaces rather than duplicates.
        let q2 = encode_query_tables(&[0, 0, 0], &[1, 1, 1]).unwrap();
        c.add_query_tables(&q2).unwrap();
        assert_eq!(c.read_query_tables().unwrap().unwrap().1, vec![1, 1, 1]);
    }

    #[test]
    fn the_cache_version_is_the_one_that_added_the_tables() {
        // A bump invalidates caches written before `kind`/`class_ids` existed.
        const _: () = assert!(VERSION >= 34);
    }
}
