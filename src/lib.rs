//! Library interface for hprof-analyzer, used by the hprof-wasm WASM crate.

#[doc(hidden)]
pub mod bitset;
#[doc(hidden)]
pub mod blockvec;
#[cfg(feature = "native")]
pub mod cache;
#[doc(hidden)]
pub mod chunkvec;
pub mod classify;
#[doc(hidden)]
pub mod collection_config;
pub mod collections;
pub mod cvec;
#[doc(hidden)]
pub mod dominator;
#[cfg(feature = "native")]
pub mod export_db;
#[cfg(feature = "native")]
pub mod gzindex;
#[cfg(feature = "native")]
pub mod heap_ops;
#[cfg(feature = "native")]
pub mod heap_server;
#[doc(hidden)]
pub mod id_map;
#[cfg(feature = "native")]
pub mod mcp;
#[doc(hidden)]
pub mod md;
#[cfg(test)]
mod md_test;
pub mod named_queries;
#[cfg(feature = "native")]
pub mod objread;
pub mod opts;
#[doc(hidden)]
pub mod pass1;
pub use pass1::Pass1;
#[doc(hidden)]
pub mod pass2;
pub mod pii;
#[doc(hidden)]
pub mod progress;
pub mod query;
#[doc(hidden)]
pub mod reader;
pub mod redact;
pub mod secrets;
pub mod source;
#[doc(hidden)]
pub mod testing;
pub use source::HprofSource;
pub mod report;
#[doc(hidden)]
pub mod retained;
#[doc(hidden)]
pub mod rpo_dfs;
pub mod run_oql;
#[doc(hidden)]
pub mod sweep;
#[doc(hidden)]
pub mod trace;
pub mod types;
#[doc(hidden)]
pub mod unreachable_retained;
#[doc(hidden)]
pub mod vbyte;

pub use opts::{AnalyzeOptions, DetailLevel, OutputFormat};

/// Render a pre-serialized report JSON into a self-contained HTML document.
///
/// The HTML is identical to `hprof-analyzer analyze --format html` output:
/// the same React bundle and bootstrap are embedded. Used by the WASM crate's
/// `generate_report_html()` and by the CLI's `html.rs::render_html`.
pub fn render_report_html(source_name: &str, report_json: &str) -> String {
    use base64::Engine as _;
    use std::io::Write as _;

    static BUNDLE_DEFLATED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bundle.deflate"));

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn deflate_b64(bytes: &[u8]) -> String {
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(9));
        enc.write_all(bytes).expect("deflate write");
        b64(&enc.finish().expect("deflate finish"))
    }

    let data_b64 = deflate_b64(report_json.as_bytes());
    let bundle_b64 = b64(BUNDLE_DEFLATED);

    let title = source_name
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Heap Dump Analysis: {title}</title>
<style>
:root {{ color-scheme: light dark; }}
html, body {{ margin: 0; padding: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif; }}
#root {{ padding: 0; }}
#hprof-fallback {{ padding: 1rem; }}
</style>
</head>
<body>
<div id="root"><div id="hprof-fallback">Loading heap dump report&hellip;</div></div>
<script type="application/octet-stream" id="report-data">{data_b64}</script>
<script type="application/octet-stream" id="app-bundle">{bundle_b64}</script>
<script>{BOOTSTRAP_JS}</script>
</body>
</html>
"#
    )
}

const BOOTSTRAP_JS: &str = r#"(function(){function b64ToBytes(b64){var bin=atob(b64);var len=bin.length;var out=new Uint8Array(len);for(var i=0;i<len;i++)out[i]=bin.charCodeAt(i);return out;}async function inflate(b64){var bytes=b64ToBytes(b64);if(typeof DecompressionStream==="function"){var ds=new DecompressionStream("deflate-raw");var stream=new Response(new Blob([bytes]).stream().pipeThrough(ds));var buf=await stream.arrayBuffer();return new Uint8Array(buf);}return tinfl(bytes);}function tinfl(input){var out=[],op=0,ip=0,bitBuf=0,bitCnt=0;function need(n){while(bitCnt<n){bitBuf|=input[ip++]<<bitCnt;bitCnt+=8;}}function bits(n){need(n);var v=bitBuf&((1<<n)-1);bitBuf>>=n;bitCnt-=n;return v;}function build(lens){var max=0;for(var i=0;i<lens.length;i++)if(lens[i]>max)max=lens[i];var cnt=new Array(max+1).fill(0);for(i=0;i<lens.length;i++)cnt[lens[i]]++;cnt[0]=0;var next=new Array(max+1).fill(0),code=0;for(i=1;i<=max;i++){code=(code+cnt[i-1])<<1;next[i]=code;}var codes={};for(i=0;i<lens.length;i++){var l=lens[i];if(l){codes[l+"_"+next[l]]=i;next[l]++;}}return{codes:codes,max:max};}function decode(t){var code=0;for(var l=1;l<=t.max;l++){code=(code<<1)|bits(1);var s=t.codes[l+"_"+code];if(s!==undefined)return s;}throw"bad code";}var LB=[3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258];var LE=[0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0];var DB=[1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577];var DE=[0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13];var CLO=[16,17,18,0,8,7,9,6,10,5,11,4,12,3,13,2,14,1,15];while(true){var last=bits(1),type=bits(2);if(type===0){bitBuf=0;bitCnt=0;var lenv=input[ip]|(input[ip+1]<<8);ip+=4;for(var k=0;k<lenv;k++)out[op++]=input[ip++];}else{var lt,dt;if(type===1){var ll=[];for(var i=0;i<288;i++)ll.push(i<144?8:i<256?9:i<280?7:8);var dl=[];for(i=0;i<30;i++)dl.push(5);lt=build(ll);dt=build(dl);}else{var hlit=bits(5)+257,hdist=bits(5)+1,hclen=bits(4)+4;var cl=new Array(19).fill(0);for(i=0;i<hclen;i++)cl[CLO[i]]=bits(3);var ct=build(cl);var all=[];while(all.length<hlit+hdist){var s2=decode(ct);if(s2<16)all.push(s2);else if(s2===16){var r=bits(2)+3,p=all[all.length-1];while(r--)all.push(p);}else if(s2===17){var r2=bits(3)+3;while(r2--)all.push(0);}else{var r3=bits(7)+11;while(r3--)all.push(0);}}lt=build(all.slice(0,hlit));dt=build(all.slice(hlit));}while(true){var sym=decode(lt);if(sym===256)break;if(sym<256){out[op++]=sym;}else{sym-=257;var length=LB[sym]+bits(LE[sym]);var ds2=decode(dt);var dist=DB[ds2]+bits(DE[ds2]);for(var c=0;c<length;c++){out[op]=out[op-dist];op++;}}}}if(last)break;}return new Uint8Array(out);}window.hprofInflate=inflate;var dec=new TextDecoder("utf-8");window.hprofDecodeText=function(b64){return inflate(b64).then(function(u8){return dec.decode(u8);});};var dataEl=document.getElementById("report-data");window.__HPROF_DATA_B64__=dataEl?dataEl.textContent.trim():"";var bundleEl=document.getElementById("app-bundle");var bundleB64=bundleEl?bundleEl.textContent.trim():"";window.hprofDecodeText(bundleB64).then(function(src){var s=document.createElement("script");s.textContent=src;document.body.appendChild(s);}).catch(function(e){var fb=document.getElementById("hprof-fallback");if(fb)fb.textContent="Failed to load report bundle: "+e;});})();"#;

/// Run full analysis returning (Report, per-object retained-size vec).
pub fn analyze_to_report_with_retained(
    source: &crate::source::HprofSource,
    opts: &AnalyzeOptions,
) -> std::io::Result<(crate::report::Report, Vec<u64>)> {
    analyze_to_report_inner(source, opts, &mut |_, _| {})
}

/// Like `analyze_to_report_with_retained` but fires `progress(phase, fraction)`
/// at key boundaries so callers can update a progress indicator.
/// Phases fired: "pass1", "pass2", "rpo", "inbound", "dominators", "retained".
pub fn analyze_to_report_with_progress(
    source: &crate::source::HprofSource,
    opts: &AnalyzeOptions,
    progress: &mut dyn FnMut(&str, f32),
) -> std::io::Result<(crate::report::Report, Vec<u64>)> {
    analyze_to_report_inner(source, opts, progress)
}

/// Data retained after `build_exploration`, used for per-object BFS queries.
pub struct ExplorationResult {
    /// Block-sampled byte offsets into `inb_data`; one entry per INB_BLOCK nodes.
    pub inb_block_off: Vec<u64>,
    /// Vbyte-encoded inbound parent lists.
    pub inb_data: Vec<u8>,
    /// Dense indices that are GC roots (BFS stop condition).
    pub gc_root_set: std::collections::HashSet<u32>,
    /// GC root dense indices (1:1 with gc_root_types).
    pub gc_root_indices: Vec<u32>,
    /// GC root type tag per gc_root_index.
    pub gc_root_types: Vec<u8>,
    /// Object count.
    pub n: usize,
    /// Dense index → retained heap (bytes). May be zeros if retained not computed.
    pub retained: Vec<u64>,
    /// Dense index → class name string.
    pub class_names_by_idx: Vec<String>,
    /// Dense index → shallow heap (u32).
    pub shallow: Vec<u32>,
    /// pre-order → dense index mapping (rpo.vertex).
    pub rpo_vertex: Vec<u32>,
    /// Dense index → pre-order (inverse of rpo_vertex; u32::MAX = not in RPO).
    pub dense_to_pre: Vec<u32>,
    /// INB_BLOCK constant (needed by decoder).
    pub inb_block: usize,
    /// Forward CSR row pointers (len n+1). fwd_offsets[i]..fwd_offsets[i+1] slices
    /// fwd_targets for object i's out-edges.
    pub fwd_offsets: Vec<u32>,
    /// Forward CSR edge targets (parallel to fwd_field_name_idx when Some).
    pub fwd_targets: Vec<u32>,
    /// Per-edge field-name pool index, parallel to fwd_targets.
    /// None when --ref-paths was not used (all edges unnamed).
    pub fwd_field_name_idx: Option<Vec<u16>>,
    /// Deduped field-name strings; index 0 is always "" (unnamed).
    pub field_name_pool: Vec<String>,
    /// Dense index → HPROF object address (memory address). May be empty if
    /// id_map was already freed before `build_exploration` was called.
    pub addrs: Vec<u64>,
}

/// Build inbound CSR for interactive exploration (no report, no dominators).
/// Called by the WASM session's `enable_exploration()`.
pub fn build_exploration(
    source: &crate::source::HprofSource,
    retained: &[u64],
) -> std::io::Result<ExplorationResult> {
    let p1 = pass1::Pass1::run(source, false)?;
    let n = p1.class_ids.len();

    let compress = cvec::Codec::Deflate1;
    let opts = AnalyzeOptions::default();
    let mut no_in_sets = std::collections::HashMap::new();
    let mut no_exists_bools = std::collections::HashMap::new();
    let (
        mut g,
        mut inbound,
        shallow_c,
        class_idx_c,
        _alloc_serial_c,
        _query_state,
        _refwalk_csr,
        _string_values,
        _string_values_truncated,
    ) = pass2::Pass2::build(
        source,
        p1,
        compress,
        &opts,
        &[],
        &mut no_in_sets,
        &mut no_exists_bools,
    )?;

    // Extract object addresses before id_map is compressed away.
    let addrs: Vec<u64> = if let Some(ref m) = inbound.id_map {
        (0..n).map(|i| m.addr_at(i)).collect()
    } else {
        vec![]
    };

    inbound.compress_id_map(compress)?;

    let rpo = rpo_dfs::rpo_dfs(n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets);

    // Clone forward CSR before it's consumed by build_from_fwd.
    let saved_fwd_offsets: Vec<u32> = g.fwd_offsets.clone();
    let total_edges = g.fwd_offsets.last().copied().unwrap_or(0) as usize;
    let saved_fwd_targets: Vec<u32> = (0..total_edges).map(|i| g.fwd_targets.get(i)).collect();
    let saved_fwd_field_name_idx: Option<Vec<u16>> = g.fwd_field_name_idx.clone();
    let saved_field_name_pool: Vec<String> = g
        .field_name_pool
        .clone()
        .unwrap_or_else(|| vec![String::new()]);

    let (inb_block_off, inb_data) = inbound.build_from_fwd(
        std::mem::take(&mut g.fwd_offsets),
        std::mem::take(&mut g.fwd_targets),
        &rpo.dfn,
    )?;

    // Rebuild vertex from dfn before we lose dfn
    let rpo_vertex = rpo_dfs::rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());

    // Build dense_to_pre inverse mapping
    let mut dense_to_pre = vec![u32::MAX; n];
    for (pre, &dense) in rpo_vertex.iter().enumerate() {
        if (dense as usize) < n {
            dense_to_pre[dense as usize] = pre as u32;
        }
    }

    let gc_root_set: std::collections::HashSet<u32> = g.gc_root_indices.iter().copied().collect();

    // Decompress shallow + class_idx for class name lookup
    let shallow: Vec<u32> = shallow_c.restore()?;
    let class_idx: Vec<u32> = class_idx_c.restore()?;

    let class_names_by_idx: Vec<String> = class_idx
        .iter()
        .map(|&ci| {
            let ci = ci as usize;
            if ci < g.class_names.len() {
                g.class_names[ci]
                    .replace('/', ".")
                    .replace("[[", "[")
                    .to_string()
            } else {
                format!("obj#{}", ci)
            }
        })
        .collect();

    let retained_vec: Vec<u64> = if retained.len() == n {
        retained.to_vec()
    } else {
        vec![0u64; n]
    };

    Ok(ExplorationResult {
        inb_block_off,
        inb_data,
        gc_root_set,
        gc_root_indices: g.gc_root_indices.clone(),
        gc_root_types: g.gc_root_types.clone(),
        n,
        retained: retained_vec,
        class_names_by_idx,
        shallow,
        rpo_vertex,
        dense_to_pre,
        inb_block: pass2::INB_BLOCK,
        fwd_offsets: saved_fwd_offsets,
        fwd_targets: saved_fwd_targets,
        fwd_field_name_idx: saved_fwd_field_name_idx,
        field_name_pool: saved_field_name_pool,
        addrs,
    })
}

fn analyze_to_report_inner(
    source: &crate::source::HprofSource,
    opts: &AnalyzeOptions,
    progress: &mut dyn FnMut(&str, f32),
) -> std::io::Result<(crate::report::Report, Vec<u64>)> {
    // Slow path for dumps still being written: wait, then restart.
    crate::source::with_stable_dump(source, |s| analyze_to_report_once(s, opts, progress))
}

fn analyze_to_report_once(
    source: &crate::source::HprofSource,
    opts: &AnalyzeOptions,
    progress: &mut dyn FnMut(&str, f32),
) -> std::io::Result<(crate::report::Report, Vec<u64>)> {
    use std::io;
    // Wall-clock timing of the post-pass2 "dark phase" (dominators/retained/leak/
    // build_model) to localize the runtime sink. Gated on HPROF_TIMING like the
    // pass2 t_phase! markers; zero cost otherwise. Wall-relative to this fn's start.
    #[cfg(not(target_family = "wasm"))]
    let _t_pipe = std::time::Instant::now();
    macro_rules! t_pipe {
        ($label:expr) => {
            if crate::trace::perf_enabled() {
                crate::trace::mark(&format!("pipeline/{}", $label));
            }
            #[cfg(not(target_family = "wasm"))]
            if std::env::var_os("HPROF_TIMING").is_some() {
                eprintln!(
                    "[timing] {}: {:.3}s",
                    $label,
                    _t_pipe.elapsed().as_secs_f64()
                );
            }
        };
    }
    let p1 = pass1::Pass1::run(source, false)?;
    let truncated_input = p1.truncated_input;
    let redacted = p1.redacted;
    progress("pass1", 1.0);
    t_pipe!("pass1 done");

    if p1.class_ids.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "dump has {} objects, exceeding the {} (u32::MAX) limit of the \
                 analyzer's index scheme; cannot analyze",
                p1.class_ids.len(),
                u32::MAX
            ),
        ));
    }

    let compress = cvec::Codec::Deflate1;

    let mut no_in_sets = std::collections::HashMap::new();
    let mut no_exists_bools = std::collections::HashMap::new();
    let (
        mut g,
        mut inbound,
        shallow_c,
        class_idx_c,
        alloc_serial_c,
        _query_state,
        _refwalk_csr,
        _string_values,
        _string_values_truncated,
    ) = pass2::Pass2::build(
        source,
        p1,
        compress,
        opts,
        &[],
        &mut no_in_sets,
        &mut no_exists_bools,
    )?;
    progress("pass2", 1.0);
    t_pipe!("pass2 done");

    inbound.compress_id_map(compress)?;

    // parent_pre is compressed as the DFS emits it (never dense next to the
    // forward CSR + dfn); restores to the identical array. See run_once.
    let (rpo, streamed_parent_pre) = if compress != cvec::Codec::None {
        let parent_pre_codec = compress;
        let mut b = cvec::CompressedU32Builder::new(parent_pre_codec)?;
        let dfn = rpo_dfs::rpo_dfs_into(
            g.n,
            &g.gc_root_indices,
            &g.fwd_offsets,
            &g.fwd_targets,
            &mut |p| b.push(p),
        )?;
        (
            rpo_dfs::RpoResult {
                parent_pre: Vec::new(),
                dfn,
                vertex: Vec::new(),
            },
            Some(b),
        )
    } else {
        (
            rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets),
            None,
        )
    };
    progress("rpo", 1.0);
    t_pipe!("rpo done");

    {
        g.unreachable_retained = unreachable_retained::compute_unreachable_retained(
            g.n,
            &rpo.dfn,
            &g.fwd_offsets,
            &g.fwd_targets,
            &shallow_c,
            &class_idx_c,
            g.class_names.len(),
            &g.class_obj_class_idx,
            &g.class_names,
            opts.force_unreachable_dominator,
        )?;
    }
    t_pipe!("unreachable_retained done");

    // ── Normal path ─────────────────────────────────────────────────────────────

    let mut rpo = rpo;
    let (parent_pre_count, parent_pre_c) = match streamed_parent_pre {
        Some(b) => (b.len(), Some(b.finish()?)),
        None => (rpo.parent_pre.len(), None),
    };

    // build_from_fwd needs dfn alive; it is cleared afterward (matching run()).
    // When --field-stats is requested, save the fwd CSR before inbound consumes it.
    // build_field_stats is called right after retained is populated, then the copy is freed
    // before build_model to avoid keeping ~2 GB extra through that function's allocations.
    let field_stats_fwd: Option<(Vec<u32>, crate::chunkvec::ChunkU32)> = if opts.field_stats {
        let total_edges = g.fwd_offsets.last().copied().unwrap_or(0) as usize;
        let fwd_off_copy = g.fwd_offsets.clone();
        let mut fwd_tgt_copy = crate::chunkvec::ChunkU32::zeroed(total_edges);
        for i in 0..total_edges {
            fwd_tgt_copy.set(i, g.fwd_targets.get(i));
        }
        Some((fwd_off_copy, fwd_tgt_copy))
    } else {
        None
    };
    let (inb_block_off, inb_data) = inbound.build_from_fwd(
        std::mem::take(&mut g.fwd_offsets),
        std::mem::take(&mut g.fwd_targets),
        &rpo.dfn,
    )?;
    progress("inbound", 1.0);
    t_pipe!("inbound done");

    // Rebuild vertex while dfn is still live; then free dfn.
    let count = parent_pre_count;
    rpo.vertex = rpo_dfs::rebuild_vertex(&rpo.dfn, count);
    rpo.dfn = Vec::new();

    if let Some(c) = parent_pre_c {
        rpo.parent_pre = c.restore()?;
    }

    g.idom =
        dominator::compute_dominators(g.n, rpo, &g.gc_root_indices, &inb_block_off, &inb_data)?;
    progress("dominators", 1.0);
    drop(inb_block_off);
    drop(inb_data);

    let (dc_off, dc_tgt) = retained::build_dom_children_csr(g.n, &g.idom);
    let dc = retained::DomChildren::Dense {
        off: dc_off,
        tgt: dc_tgt,
    };
    t_pipe!("dominators+dom_csr done");

    if compress != cvec::Codec::None {
        g.shallow = shallow_c.restore()?;
        g.class_idx = class_idx_c.restore()?;
    }
    drop(shallow_c);
    drop(class_idx_c);

    let class_count = g.class_names.len();
    let (retained, has_same, depth_counts, loader_retained) =
        retained::compute_retained_with_loaders(
            g.n,
            &g.shallow,
            &g.class_idx,
            class_count,
            &g.class_obj_class_idx,
            g.jlc_idx,
            &dc,
            &g.class_loader_id,
        );
    g.loader_retained = loader_retained;
    progress("retained", 1.0);
    g.retained = retained;
    g.has_same_class_ancestor = has_same;
    t_pipe!("retained done");

    // If --field-stats was requested, compute field_stats now using the saved fwd
    // copy, then drop the copy immediately. This frees the ~2 GB clone before
    // build_model runs, reducing the peak RSS compared to restoring it into g and
    // keeping it alive through all the heavy build_model allocations.
    let precomputed_field_stats: Option<crate::report::FieldStats> =
        if let Some((fwd_off, fwd_tgt)) = field_stats_fwd {
            // Temporarily place saved fwd data into g for build_field_stats.
            g.fwd_offsets = fwd_off;
            g.fwd_targets = fwd_tgt;
            let fs = crate::report::build_field_stats(&g);
            // Immediately free the copy — we no longer need it.
            g.fwd_offsets = Vec::new();
            g.fwd_targets = crate::chunkvec::ChunkU32::default();
            Some(fs)
        } else {
            None
        };
    t_pipe!("field_stats done");

    let alloc_sites = if !report::alloc_traces_have_frames(&g) {
        // Only frameless (dummy) traces: nothing to aggregate, skip the stream.
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(report::AllocSites {
            traces_present: false,
            sites: vec![],
        })
    } else if let Some(c) = alloc_serial_c {
        let mut agg = report::AllocAgg::new(&g, opts.alloc_sites_top);
        c.for_each_u32(|serial| agg.push(serial))?;
        let a = agg.finish();
        g.alloc_frames_by_serial = None;
        Some(a)
    } else {
        let a = report::build_alloc_sites(&g, opts.alloc_sites_top);
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(a)
    };
    t_pipe!("alloc_sites done");

    let mut report = report::build_model(
        &mut g,
        dc,
        opts.leak_children_cap,
        &depth_counts,
        opts,
        alloc_sites,
        precomputed_field_stats,
        redacted,
    );
    report.truncated_input = truncated_input;
    t_pipe!("build_model done");
    // dc_off and dc_tgt were moved into build_model and freed early inside it.

    // Extract the per-object retained-size array before g is dropped.
    // The caller (analyze_to_report_with_retained) stores this for OQL reuse.
    let retained = std::mem::take(&mut g.retained);

    // Catch a change during the last pass (see source::FileGuard).
    source.verify_unchanged()?;
    Ok((report, retained))
}

/// Run full analysis with disk caching (native only).
///
/// On first call: runs the full pipeline (5–15 min), writes cache files.
/// On subsequent calls: loads from cache in ~1 s.
///
/// `progress(stage)` is called with stage names during a fresh analysis;
/// ignored when loading from cache.
#[cfg(feature = "native")]
pub fn analyze_with_cache(
    path: &std::path::Path,
    opts: &AnalyzeOptions,
    mode: cache::CacheMode,
    mut progress: impl FnMut(&str),
) -> std::io::Result<cache::CachedSession> {
    // Slow path for dumps still being written (see source::FileGuard): the
    // cache written so far describes a partial file, so clear it, wait until
    // the dump is stable, and restart.
    let stat = || {
        std::fs::metadata(path)
            .map(|m| (m.len(), m.modified().ok()))
            .ok()
    };
    let mut restarts = 0;
    let started = std::time::Instant::now();
    loop {
        let before = stat();
        // The cache dir is keyed by (size, mtime): once the dump has changed,
        // `CacheDir::for_dump` names a NEW dir, so remember the one this
        // attempt writes to remove it if the attempt is discarded.
        let attempt_dir = cache::CacheDir::for_dump(path)?.path;
        match crate::source::retrying_truncated(|| {
            analyze_with_cache_once(path, opts, mode, &mut progress)
        }) {
            // Any failure on a file that changed during the attempt is a
            // symptom of reading it too early (see source::with_stable_dump).
            Err(e) if crate::source::may_restart(restarts, started) => {
                let p = path
                    .to_str()
                    .ok_or_else(|| std::io::Error::other("non-UTF8 path"))?;
                let changed = crate::source::is_dump_changed(&e) || stat() != before;
                if !changed && !crate::source::recently_modified(p) {
                    return Err(e);
                }
                if !changed {
                    // Failed on a file that was just written (e.g. the JVM
                    // created it but has not flushed the first block yet).
                    crate::source::wait_until_stable(p)?;
                    if stat() == before {
                        return Err(e);
                    }
                }
                restarts += 1;
                eprintln!(
                    "[warn] {e}\n[warn] clearing the partial cache, waiting until the dump \
                     stops changing, then restarting (attempt {})",
                    restarts + 1
                );
                if attempt_dir.exists() {
                    std::fs::remove_dir_all(&attempt_dir)?;
                }
                crate::source::wait_until_stable(p)?;
            }
            other => return other,
        }
    }
}

#[cfg(feature = "native")]
fn analyze_with_cache_once(
    path: &std::path::Path,
    opts: &AnalyzeOptions,
    mode: cache::CacheMode,
    mut progress: impl FnMut(&str),
) -> std::io::Result<cache::CachedSession> {
    use cache::{CacheDir, CachedSession};

    let cache = CacheDir::for_dump(path)?;

    // Fast path: load from cache.
    if cache.is_valid(mode) {
        let report = cache
            .read_report()?
            .ok_or_else(|| std::io::Error::other("cache corrupt: missing report"))?;
        let pass1 = cache
            .read_pass1()?
            .ok_or_else(|| std::io::Error::other("cache corrupt: missing pass1"))?;
        let class_names = cache.read_class_names()?.unwrap_or_default();
        let class_idx_addrs = cache.read_class_idx_addrs()?.unwrap_or_default();
        let field_name_pool = cache.read_field_name_pool().unwrap_or(None);
        let session = CachedSession {
            dump_path: path.to_path_buf(),
            report,
            pass1,
            cache,
            mode,
            class_names,
            class_idx_addrs,
            field_name_pool,
        };
        // Back-fill offsets.bin for caches that predate offset capture, and
        // gz_index.bin for gz dumps. Both are skipped when already present.
        if !session.cache.has_hprof_offsets() {
            let source = HprofSource::from(
                path.to_str()
                    .ok_or_else(|| std::io::Error::other("non-UTF8 path"))?,
            );
            progress("offsets");
            if let Ok(mut p1_fresh) = pass1::Pass1::run(&source, true) {
                let off = std::mem::take(&mut p1_fresh.hprof_offsets);
                if !off.is_empty() {
                    let _ = session.cache.write_hprof_offsets(&off);
                }
            }
        }
        if objread::is_gz_path(path) && !session.cache.has_gz_index() {
            progress("gz-index");
            let _ = session.cache.write_gz_index(path);
        }
        // `--cache`: make an older cache query-ready (one extra pass 1 over the dump).
        if opts.query_cache && !session.cache.has_query_tables() {
            let source = HprofSource::from(
                path.to_str()
                    .ok_or_else(|| std::io::Error::other("non-UTF8 path"))?,
            );
            progress("query tables");
            let p1 = pass1::Pass1::run(&source, false)?;
            let frames = cache::encode_query_tables(&p1.kind, &p1.class_ids)?;
            session.cache.add_query_tables(&frames)?;
        }
        return Ok(session);
    }

    // Slow path: run full pipeline, then write cache.
    progress("pass1");
    let source = HprofSource::from(
        path.to_str()
            .ok_or_else(|| std::io::Error::other("non-UTF8 path"))?,
    );
    // Do NOT capture hprof_offsets during the main analysis pass. Offsets are
    // only needed for objread (heap inspect / OQL). Capturing them here would
    // allocate a 2.5+ GB Vec<u64> that sits live alongside p1's IdMap throughout
    // the full analysis pipeline, raising peak RSS by ~4 GB on large dumps.
    // Instead write offsets.bin with a separate short pass1 run after the main
    // analysis completes (when p1 is already freed).
    let p1 = pass1::Pass1::run(&source, false)?;

    // Write pass1.bin NOW (while p1 is alive) then read it back after analysis
    // to form the CachedSession.pass1 snapshot. This avoids holding both the
    // original Pass1 and a full clone simultaneously, which costs ~1.5 GB
    // (IdMap offsets Vec<u32> alone is ~1.3 GB for 320M objects).
    let snap = pass1::Pass1Snapshot::from_pass1(&p1);
    cache.write_pass1(&snap)?;
    drop(snap);
    // `--cache`: per-object kind + class ids, compressed now (while pass 1's
    // arrays are alive) and written into arrays.bin with the other arrays.
    let query_frames = if opts.query_cache {
        Some(cache::encode_query_tables(&p1.kind, &p1.class_ids)?)
    } else {
        None
    };

    let mut prog_fn = |stage: &str, _frac: f32| progress(stage);
    let (report, _retained, class_names) = analyze_to_report_inner_with_cache(
        &source,
        p1,
        opts,
        &mut prog_fn,
        &cache,
        mode,
        query_frames.as_ref(),
    )?;

    cache.write_report(&report)?;
    if let Err(e) = cache.write_class_names(&class_names) {
        eprintln!("hprof-cache: failed to write class_names.json.zst: {e}");
    }

    // Write offsets.bin with a separate pass1 run now that p1 is freed.
    // This adds ~20-40 s wall time but keeps the main analysis RSS low.
    if !cache.has_hprof_offsets() {
        progress("offsets");
        if let Ok(mut p1_off) = pass1::Pass1::run(&source, true) {
            let off = std::mem::take(&mut p1_off.hprof_offsets);
            if !off.is_empty() {
                if let Err(e) = cache.write_hprof_offsets(&off) {
                    eprintln!("hprof-cache: failed to write offsets.bin: {e}");
                }
            }
        }
    }

    if objread::is_gz_path(path) && !cache.has_gz_index() {
        progress("gz-index");
        if let Err(e) = cache.write_gz_index(path) {
            eprintln!("hprof-cache: failed to write gz_index.bin: {e}");
        }
    }

    // Read the pass1 snapshot back from the cache file we just wrote.
    let pass1 = cache
        .read_pass1()?
        .ok_or_else(|| std::io::Error::other("cache corrupt: missing pass1 after write"))?;
    let class_idx_addrs = cache.read_class_idx_addrs()?.unwrap_or_default();
    let field_name_pool = cache.read_field_name_pool().unwrap_or(None);

    Ok(CachedSession {
        dump_path: path.to_path_buf(),
        report,
        pass1,
        cache,
        mode,
        class_names,
        class_idx_addrs,
        field_name_pool,
    })
}

/// Parse and run an OQL query string against a dump file (native only).
///
/// Handles parse → plan → optimize → execute. Returns one `QueryResult` per
/// SELECT (or UNION branch). The `reachable_only` flag prunes unreachable objects
/// from results (pass `true` for normal use; `false` for `--all`).
#[cfg(feature = "native")]
pub fn run_oql_query(
    dump_path: &str,
    oql: &str,
    reachable_only: bool,
    opts: &AnalyzeOptions,
) -> std::io::Result<Vec<query::model::QueryResult>> {
    let q = query::parse::parse_or_report(oql)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let plan = query::plan::plan_query_with_opts(&q, opts::DEFAULT_QUERY_PATH_DEPTH, opts)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.0))?;
    let plan = query::optimize::optimize(plan, &q, &query::optimize::SchemaStats::default());
    let flat_plans = vec![(q, plan)];
    // VALUES-only queries (e.g. `SELECT * FROM (VALUES (1,"a"),(2,"b")) AS t(id,name)`)
    // have no heap FROM source. Short-circuit them here so the escalated path
    // doesn't scan the whole heap and return garbage (all-null, one-row-per-object)
    // results for what should be a tiny inline table.
    if let Some(results) = query::run::run_values_only_shortcircuit(&flat_plans) {
        return Ok(results);
    }
    // Warm path: a query index in the disk cache answers without a dump scan.
    if let Ok(results) = run_oql::run_oql_warm(dump_path, &flat_plans, reachable_only)? {
        return Ok(results);
    }
    let (flat, union_groups) = query::run::expand_union_queries(&flat_plans);
    // `reachable_only` travels two ways: as its own argument, and — for the
    // scan — as `opts.reachable_only`, which arms the per-row source-index
    // sidecar the final pruning keys off (`src/run_oql.rs`). If the two
    // disagree the flag silently does nothing. They did: the CLI passed `true`
    // here while handing down `AnalyzeOptions::default()`, whose
    // `reachable_only` is `false`, so `heap query` never pruned a row and
    // reported 762 `java.lang.Thread` objects where MAT reports 753. Derive
    // one from the other rather than trusting callers to keep them in sync.
    let opts = AnalyzeOptions {
        reachable_only,
        ..opts.clone()
    };
    run_oql::run_oql_escalated(dump_path, &flat, &union_groups, reachable_only, &opts)
}

/// Render one section of a Report to Markdown text.
///
/// Render a single section of the report as Markdown.
///
/// Supported sections: `leaks`, `top`, `threads`, `overview`, `triage`, `waste`,
/// `indicators`, `retainers`, `arrays`, `collections`, `references`, `dominators`,
/// `components`, `alloc_sites`, `thread_locals`, `framework`, `field_stats`,
/// `categories`, `static-collections`, `resources`, `top-objects`, `top-classes`,
/// `gc-roots`, `classloaders`, `strings`, `packages`, `culprits`,
/// `self-referential`, or `all` (default — full report).
pub fn render_report_section(r: &report::Report, section: &str) -> String {
    use report::render_md;
    let mut out = String::new();
    match section {
        "leaks" => {
            render_md::render_leak_suspects_with_culprits(&r.leaks, &r.primary_culprits, &mut out)
        }
        "top" => render_md::render_top_consumers(&r.top, r.overview.total_shallow, &mut out),
        "threads" => render_md::render_threads(&r.threads, false, &mut out),
        "overview" => {
            // Pass the direct-byte-buffer capacity so the Off-Heap / On-Heap row
            // renders identically to the full report (which uses the same value).
            render_md::render_system_overview(
                &r.overview,
                r.leak_indicators.direct_byte_buffer_capacity_sum,
                &r.category_rollup,
                &mut out,
            )
        }
        "triage" => render_md::render_oom_triage(r, &mut out),
        "waste" => render_md::render_waste_summary(r, &mut out),
        "indicators" => render_md::render_leak_indicators(&r.leak_indicators, &mut out),
        "retainers" => render_md::render_top_retainers(&r.top_retainers, &mut out),
        "arrays" => render_md::render_arrays_by_size(
            &r.arrays_by_size,
            r.overview.total_shallow,
            false,
            &mut out,
        ),
        "collections" => render_md::render_collections(
            &r.collections,
            &r.collection_attribution,
            false,
            &mut out,
        ),
        "references" => render_md::render_references(&r.references, false, &mut out),
        "dominators" => {
            render_md::render_dominator_analysis(&r.dominator_analysis, false, &mut out)
        }
        "components" => render_md::render_top_components(&r.top_components, false, &mut out),
        "alloc_sites" => {
            if let Some(a) = &r.alloc_sites {
                render_md::render_alloc_sites(a, false, &mut out);
            } else {
                out.push_str("No allocation sites in this dump.\n");
            }
        }
        "thread_locals" => {
            render_md::render_thread_local_analysis(&r.thread_local_analysis, &mut out)
        }
        "framework" => render_md::render_framework_analysis(&r.framework_analysis, &mut out),
        "field_stats" => render_md::render_fields_by_size(&r.fields_by_size, false, &mut out),
        "categories" => render_md::render_category_rollup(&r.category_rollup, "##", &mut out),
        "static-collections" => render_md::render_static_collections(&r.overview, &mut out),
        "resources" => render_md::render_resource_handles(&r.overview, &mut out),
        // ── Synthesized sections (Markdown rendering) ────────────────────
        "top-objects" => {
            out.push_str("## Top Objects by Retained Size\n\n");
            out.push_str("| # | Class | Shallow | Retained |\n");
            out.push_str("|---|-------|---------|----------|\n");
            for (i, obj) in r.top.biggest_objects.iter().take(20).enumerate() {
                out.push_str(&format!(
                    "| {} | {} | {} | {} |\n",
                    i + 1,
                    obj.display_class,
                    report::format_bytes(obj.shallow),
                    report::format_bytes(obj.retained),
                ));
            }
        }
        "top-classes" => {
            out.push_str("## Top Classes by Retained Size\n\n");
            out.push_str("| # | Class | Instances | Retained |\n");
            out.push_str("|---|-------|-----------|----------|\n");
            for (i, c) in r.top.biggest_classes.iter().take(20).enumerate() {
                out.push_str(&format!(
                    "| {} | {} | {} | {} |\n",
                    i + 1,
                    c.pretty_class,
                    c.instances,
                    report::format_bytes(c.retained),
                ));
            }
        }
        "gc-roots" => {
            out.push_str("## GC Roots\n\n");
            out.push_str(&format!("Total GC roots: {}\n\n", r.overview.gc_roots));
            if !r.overview.gc_roots_by_type.is_empty() {
                out.push_str("| Root Type | Count |\n");
                out.push_str("|-----------|-------|\n");
                for row in &r.overview.gc_roots_by_type {
                    out.push_str(&format!("| {} | {} |\n", row.root_type, row.count));
                }
            }
        }
        "classloaders" => {
            out.push_str("## Class Loaders\n\n");
            out.push_str(&format!(
                "Class loaders: {}\n\n",
                r.overview.classloaders_loaded
            ));
            if !r.overview.loader_rollup.is_empty() {
                out.push_str("| Loader | Loaded Classes | Retained |\n");
                out.push_str("|--------|----------------|----------|\n");
                for lr in &r.overview.loader_rollup {
                    let label = lr.loader_label.as_deref().unwrap_or("<unknown>");
                    out.push_str(&format!(
                        "| {} | {} | {} |\n",
                        label,
                        lr.class_count,
                        report::format_bytes(lr.retained),
                    ));
                }
            }
            if !r.overview.duplicate_classes.is_empty() {
                out.push_str(&format!(
                    "\nDuplicate classes: {}\n",
                    r.overview.duplicate_classes.len()
                ));
            }
        }
        "strings" => {
            out.push_str("## String Analysis\n\n");
            let str_row = r
                .overview
                .histogram
                .iter()
                .find(|h| h.pretty_class == "java.lang.String");
            let backing_row = r
                .overview
                .histogram
                .iter()
                .find(|h| h.pretty_class == "byte[]" || h.pretty_class == "char[]");
            if let Some(s) = str_row {
                out.push_str(&format!(
                    "- **String instances:** {} ({})\n",
                    s.instances,
                    report::format_bytes(s.shallow)
                ));
            }
            if let Some(b) = backing_row {
                out.push_str(&format!(
                    "- **Backing arrays ({}):** {} ({})\n",
                    b.pretty_class,
                    b.instances,
                    report::format_bytes(b.shallow)
                ));
            }
            if let Some(d) = &r.overview.duplicate_strings {
                out.push_str(&format!(
                    "- **Duplicate strings:** {} values wasting ~{}\n",
                    d.duplicated_values,
                    report::format_bytes(d.approx_wasted_bytes)
                ));
            }
        }
        "packages" => {
            out.push_str("## Biggest Packages\n\n");
            if r.top.biggest_packages.children.is_empty() {
                out.push_str("_(No package data available.)_\n");
            } else {
                out.push_str("| Package | Retained |\n");
                out.push_str("|---------|----------|\n");
                for p in &r.top.biggest_packages.children {
                    out.push_str(&format!(
                        "| {} | {} |\n",
                        if p.name.is_empty() { "<root>" } else { &p.name },
                        report::format_bytes(p.retained_heap),
                    ));
                }
            }
        }
        "culprits" => {
            out.push_str("## Primary Culprits\n\n");
            if r.primary_culprits.is_empty() {
                out.push_str("_(No culprits identified.)_\n");
            } else {
                out.push_str("| Class | Retained | % of Heap |\n");
                out.push_str("|-------|----------|----------|\n");
                for c in &r.primary_culprits {
                    out.push_str(&format!(
                        "| {} | {} | {:.1}% |\n",
                        c.class_name,
                        report::format_bytes(c.retained),
                        c.retained_pct,
                    ));
                }
            }
        }
        "self-referential" => {
            out.push_str("## Self-Referential Classes\n\n");
            if r.self_referential_classes.is_empty() {
                out.push_str("_(No self-referential class patterns detected.)_\n");
            } else {
                out.push_str("| Class | Instances | Retained |\n");
                out.push_str("|-------|-----------|----------|\n");
                for c in &r.self_referential_classes {
                    out.push_str(&format!(
                        "| {} | {} | {} |\n",
                        c.pretty_class,
                        c.instances,
                        report::format_bytes(c.retained),
                    ));
                }
            }
        }
        "all" => return render_md::render_markdown(r),
        other => {
            return format!(
                "Unknown section {:?}. Valid sections: leaks, top, threads, overview, triage, \
                 waste, indicators, retainers, arrays, collections, references, dominators, \
                 components, alloc_sites, thread_locals, framework, field_stats, categories, \
                 top-objects, top-classes, gc-roots, classloaders, strings, packages, culprits, \
                 self-referential, static-collections, resources, all",
                other
            );
        }
    }
    out
}

/// Transpose a forward CSR (`fwd_off`/`fwd_tgt`) into a simple inbound CSR
/// (`inb_off`/`inb_tgt`), where `inb_tgt[inb_off[i]..inb_off[i+1]]` lists the
/// dense indices that reference object `i`. This is the format the graph cache
/// (`GraphForCache`) stores for MCP `find_incoming_references` — a plain u32 CSR,
/// not the blocked byte-offset form `build_from_fwd` produces for the dominator
/// pass. `n` is the object count.
// Only reached from the graph-cache write inside the `native` build
// (`analyze_to_report_inner_with_cache`); the unit tests use it in every
// configuration, so keep it compiled for tests too.
#[cfg(any(feature = "native", test))]
fn build_simple_inbound_csr(fwd_off: &[u32], fwd_tgt: &[u32], n: usize) -> (Vec<u32>, Vec<u32>) {
    let mut inb_off = vec![0u32; n + 1];
    for &t in fwd_tgt {
        let t = t as usize;
        if t < n {
            inb_off[t + 1] += 1;
        }
    }
    for i in 0..n {
        inb_off[i + 1] += inb_off[i];
    }
    let total = inb_off[n] as usize;
    let mut inb_tgt = vec![0u32; total];
    let mut cursor = inb_off.clone();
    for s in 0..n {
        let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
        for &t in &fwd_tgt[lo..hi] {
            let t = t as usize;
            if t < n {
                let slot = cursor[t] as usize;
                inb_tgt[slot] = s as u32;
                cursor[t] += 1;
            }
        }
    }
    (inb_off, inb_tgt)
}

/// arrays at the appropriate point in the pipeline (native only).
#[cfg(feature = "native")]
fn analyze_to_report_inner_with_cache(
    source: &HprofSource,
    p1: pass1::Pass1,
    opts: &AnalyzeOptions,
    progress: &mut dyn FnMut(&str, f32),
    cache: &cache::CacheDir,
    mode: cache::CacheMode,
    query_tables: Option<&cache::QueryTableFrames>,
) -> std::io::Result<(crate::report::Report, Vec<u64>, Vec<String>)> {
    use cache::{ArraysForCache, GraphForCache};
    use std::io;
    let truncated_input = p1.truncated_input;
    let redacted = p1.redacted;
    progress("pass1", 1.0);

    if p1.class_ids.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "dump has {} objects, exceeding the {} (u32::MAX) limit of the \
                 analyzer's index scheme; cannot analyze",
                p1.class_ids.len(),
                u32::MAX
            ),
        ));
    }

    let compress = cvec::Codec::Deflate1;
    let mut no_in_sets = std::collections::HashMap::new();
    let mut no_exists_bools = std::collections::HashMap::new();
    // GAP 1: in graph mode (`heap load --with-graph`, MCP with_graph:true) the
    // forward CSR is already built + persisted, so also capture per-edge field
    // names (bounded by the pass2 FIELD_NAME_EDGE_CAP for RSS). This lets the
    // leak-suspect builder resolve the static-field NAME (e.g. `.CACHE`), not
    // just the owning class, for `Suspect.owner_static_field`.
    let effective_opts;
    let opts = if mode == cache::CacheMode::Graph && !opts.obj_graph {
        effective_opts = AnalyzeOptions {
            obj_graph: true,
            ..opts.clone()
        };
        &effective_opts
    } else {
        opts
    };
    let (
        mut g,
        mut inbound,
        shallow_c,
        class_idx_c,
        alloc_serial_c,
        _query_state,
        _refwalk_csr,
        _string_values,
        _string_values_truncated,
    ) = pass2::Pass2::build(
        source,
        p1,
        compress,
        opts,
        &[],
        &mut no_in_sets,
        &mut no_exists_bools,
    )?;
    progress("pass2", 1.0);

    inbound.compress_id_map(compress)?;

    // Build and cache dense-class-index → class-object-address table (before inbound is consumed).
    {
        let num_cls = g.class_names.len();
        let mut idx_to_addr = vec![0u64; num_cls];
        for (&addr, &idx) in &inbound.class_addr_to_hist {
            if (idx as usize) < num_cls {
                idx_to_addr[idx as usize] = addr;
            }
        }
        if let Err(e) = cache.write_class_idx_addrs(&idx_to_addr) {
            eprintln!("hprof-cache: failed to write class_idx_addrs.bin.zst: {e}");
        }
    }

    // parent_pre is compressed as the DFS emits it (never dense next to the
    // forward CSR + dfn); restores to the identical array. See run_once.
    let (rpo, streamed_parent_pre) = if compress != cvec::Codec::None {
        let parent_pre_codec = compress;
        let mut b = cvec::CompressedU32Builder::new(parent_pre_codec)?;
        let dfn = rpo_dfs::rpo_dfs_into(
            g.n,
            &g.gc_root_indices,
            &g.fwd_offsets,
            &g.fwd_targets,
            &mut |p| b.push(p),
        )?;
        (
            rpo_dfs::RpoResult {
                parent_pre: Vec::new(),
                dfn,
                vertex: Vec::new(),
            },
            Some(b),
        )
    } else {
        (
            rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets),
            None,
        )
    };
    progress("rpo", 1.0);

    {
        g.unreachable_retained = unreachable_retained::compute_unreachable_retained(
            g.n,
            &rpo.dfn,
            &g.fwd_offsets,
            &g.fwd_targets,
            &shallow_c,
            &class_idx_c,
            g.class_names.len(),
            &g.class_obj_class_idx,
            &g.class_names,
            opts.force_unreachable_dominator,
        )?;
    }

    // Early fwd CSR drop: for large dumps that will use the rescan-inbound path
    // AND have no features that need the fwd CSR between here and inbound dispatch,
    // drop fwd NOW — before compress_parent_pre — to remove ~7-8 GB from the peak.
    // Guards: no graph cache (needs fwd clone), no field_stats (needs fwd copy),
    // no obj_graph (captured below from live fwd), large enough for rescan path.
    let use_rescan_inbound = !opts.obj_graph
        && !opts.field_stats
        && mode != cache::CacheMode::Graph
        && inbound.total_inb > 1_000_000_000;
    if use_rescan_inbound {
        drop(std::mem::take(&mut g.fwd_targets));
        drop(std::mem::take(&mut g.fwd_offsets));
    }

    let mut rpo = rpo;
    let (parent_pre_count, parent_pre_c) = match streamed_parent_pre {
        Some(b) => (b.len(), Some(b.finish()?)),
        None => (rpo.parent_pre.len(), None),
    };

    // Save fwd CSR for graph cache before inbound consumes it.
    let fwd_for_cache: Option<(Vec<u32>, Vec<u32>)> = if mode == cache::CacheMode::Graph {
        let total_edges = g.fwd_offsets.last().copied().unwrap_or(0) as usize;
        let fwd_off = g.fwd_offsets.clone();
        let fwd_tgt: Vec<u32> = (0..total_edges).map(|i| g.fwd_targets.get(i)).collect();
        Some((fwd_off, fwd_tgt))
    } else {
        None
    };
    let field_stats_fwd: Option<(Vec<u32>, crate::chunkvec::ChunkU32)> = if opts.field_stats {
        let total_edges = g.fwd_offsets.last().copied().unwrap_or(0) as usize;
        let fwd_off_copy = g.fwd_offsets.clone();
        let mut fwd_tgt_copy = crate::chunkvec::ChunkU32::zeroed(total_edges);
        for i in 0..total_edges {
            fwd_tgt_copy.set(i, g.fwd_targets.get(i));
        }
        Some((fwd_off_copy, fwd_tgt_copy))
    } else {
        None
    };
    let (inb_block_off, inb_data) = if use_rescan_inbound {
        // fwd already dropped above; rescan HPROF to build inbound without
        // coexisting fwd (~7-8 GB) and inb_flat (~6 GB).
        inbound.build_mat_scan(&rpo.dfn, |_src, _fwd| Ok(()))?
    } else {
        inbound.build_from_fwd(
            std::mem::take(&mut g.fwd_offsets),
            std::mem::take(&mut g.fwd_targets),
            &rpo.dfn,
        )?
    };
    progress("inbound", 1.0);

    let count = parent_pre_count;
    rpo.vertex = rpo_dfs::rebuild_vertex(&rpo.dfn, count);
    rpo.dfn = Vec::new();

    if let Some(c) = parent_pre_c {
        rpo.parent_pre = c.restore()?;
    }

    g.idom =
        dominator::compute_dominators(g.n, rpo, &g.gc_root_indices, &inb_block_off, &inb_data)?;
    progress("dominators", 1.0);
    drop(inb_block_off);
    drop(inb_data);

    let (dc_off, dc_tgt) = retained::build_dom_children_csr(g.n, &g.idom);
    let dc = retained::DomChildren::Dense {
        off: dc_off,
        tgt: dc_tgt,
    };

    if compress != cvec::Codec::None {
        g.shallow = shallow_c.restore()?;
        g.class_idx = class_idx_c.restore()?;
    }
    drop(shallow_c);
    drop(class_idx_c);

    let class_count = g.class_names.len();
    let (retained, has_same, depth_counts, loader_retained) =
        retained::compute_retained_with_loaders(
            g.n,
            &g.shallow,
            &g.class_idx,
            class_count,
            &g.class_obj_class_idx,
            g.jlc_idx,
            &dc,
            &g.class_loader_id,
        );
    g.loader_retained = loader_retained;
    progress("retained", 1.0);
    g.retained = retained;
    g.has_same_class_ancestor = has_same;

    // Write arrays cache (shallow, class_idx, idom, retained, dc_off, dc_tgt).
    let arrays = ArraysForCache {
        shallow: &g.shallow,
        class_idx: &g.class_idx,
        idom: &g.idom,
        retained: &g.retained,
        dc_off: dc.dense_parts().0,
        dc_tgt: dc.dense_parts().1,
        n_objects: g.n,
        query_tables,
    };
    if let Err(e) = cache.write_arrays(&arrays) {
        eprintln!("hprof-cache: failed to write arrays.bin: {e}");
    }

    // Write graph cache (forward edges + inbound CSR for MCP find_incoming_references).
    if mode == cache::CacheMode::Graph {
        if let Some((fwd_off, fwd_tgt)) = fwd_for_cache {
            let (inb_off, inb_tgt) = build_simple_inbound_csr(&fwd_off, &fwd_tgt, g.n);
            let graph = GraphForCache {
                fwd_off: &fwd_off,
                fwd_tgt: &fwd_tgt,
                inb_off: &inb_off,
                inb_tgt: &inb_tgt,
                fwd_field_idx: g.fwd_field_name_idx.as_deref(),
            };
            if let Err(e) = cache.write_graph(&graph) {
                eprintln!("hprof-cache: failed to write graph.bin: {e}");
            }
        }
        // Persist the field-name pool when present (non-empty beyond the "" sentinel).
        if let Some(pool) = g.field_name_pool.as_ref().filter(|p| p.len() > 1) {
            if let Err(e) = cache.write_field_name_pool(pool) {
                eprintln!("hprof-cache: failed to write field_name_pool: {e}");
            }
        }
    }

    let precomputed_field_stats: Option<crate::report::FieldStats> =
        if let Some((fwd_off, fwd_tgt)) = field_stats_fwd {
            g.fwd_offsets = fwd_off;
            g.fwd_targets = fwd_tgt;
            let fs = crate::report::build_field_stats(&g);
            g.fwd_offsets = Vec::new();
            g.fwd_targets = crate::chunkvec::ChunkU32::default();
            Some(fs)
        } else {
            None
        };

    let alloc_sites = if !report::alloc_traces_have_frames(&g) {
        // Only frameless (dummy) traces: nothing to aggregate, skip the stream.
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(report::AllocSites {
            traces_present: false,
            sites: vec![],
        })
    } else if let Some(c) = alloc_serial_c {
        let mut agg = report::AllocAgg::new(&g, opts.alloc_sites_top);
        c.for_each_u32(|serial| agg.push(serial))?;
        let a = agg.finish();
        g.alloc_frames_by_serial = None;
        Some(a)
    } else {
        let a = report::build_alloc_sites(&g, opts.alloc_sites_top);
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(a)
    };

    let mut report = report::build_model(
        &mut g,
        dc,
        opts.leak_children_cap,
        &depth_counts,
        opts,
        alloc_sites,
        precomputed_field_stats,
        redacted,
    );
    report.truncated_input = truncated_input;

    let retained = std::mem::take(&mut g.retained);
    let class_names: Vec<String> = std::mem::take(&mut g.class_names)
        .into_iter()
        .map(|n| crate::report::format::pretty_class_name(&n))
        .collect();
    source.verify_unchanged()?;
    Ok((report, retained, class_names))
}

#[cfg(test)]
mod lib_tests {
    use super::build_simple_inbound_csr;

    #[test]
    fn simple_inbound_csr_transposes_forward_edges() {
        // Forward CSR: 0 -> {1, 2}, 1 -> {2}, 2 -> {}.
        let fwd_off = vec![0u32, 2, 3, 3];
        let fwd_tgt = vec![1u32, 2, 2];
        let (inb_off, inb_tgt) = build_simple_inbound_csr(&fwd_off, &fwd_tgt, 3);
        // Inbound: 1 <- {0}, 2 <- {0, 1}, 0 <- {}.
        assert_eq!(inb_off, vec![0u32, 0, 1, 3]);
        assert_eq!(inb_tgt, vec![0u32, 0, 1]);
    }

    #[test]
    fn simple_inbound_csr_ignores_out_of_range_targets() {
        // A target of u32::MAX (or >= n) must not corrupt the CSR.
        let fwd_off = vec![0u32, 2, 2];
        let fwd_tgt = vec![0u32, u32::MAX];
        let (inb_off, inb_tgt) = build_simple_inbound_csr(&fwd_off, &fwd_tgt, 2);
        assert_eq!(inb_off, vec![0u32, 1, 1]);
        assert_eq!(inb_tgt, vec![0u32]);
    }
}
