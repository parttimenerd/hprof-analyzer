//! Analysis options and detail-level presets, shared between the CLI binary
//! and the WASM library crate.

/// Controls the capture tier for --obj-graph and the collection-detail caps
/// for --collections / --full-analysis. Larger tiers produce richer reports
/// (more element-type samples, more collections tracked, more holder edges)
/// at the cost of more RSS and wall time during the analysis.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum ReportSize {
    Small, // obj-graph: edge_cap=100; collections: minimum-RSS caps
    #[default]
    Default, // obj-graph: edge_cap=150; collections: balanced caps (default)
    Large, // obj-graph: edge_cap=300; collections: 2× balanced caps
    Max,   // obj-graph: edge_cap=500; collections: original caps (most detail)
}

impl ReportSize {
    pub fn edge_cap(self) -> usize {
        match self {
            ReportSize::Small => 100,
            ReportSize::Default => 150,
            ReportSize::Large => 300,
            ReportSize::Max => 500,
        }
    }
    pub fn tier_name(self) -> &'static str {
        match self {
            ReportSize::Small => "small",
            ReportSize::Default => "default",
            ReportSize::Large => "large",
            ReportSize::Max => "max",
        }
    }

    /// Max holder→pointee edges collected under --collections (16 B each).
    pub fn field_ref_cap(self) -> usize {
        match self {
            ReportSize::Small => 1_000_000,   //  16 MB
            ReportSize::Default => 2_500_000, //  40 MB
            ReportSize::Large => 5_000_000,   //  80 MB
            ReportSize::Max => 10_000_000,    // 160 MB (original)
        }
    }

    /// Max container records collected under --collections.
    pub fn container_cap(self) -> usize {
        match self {
            ReportSize::Small => 150_000,
            ReportSize::Default => 375_000,
            ReportSize::Large => 750_000,
            ReportSize::Max => 1_500_000, // original
        }
    }

    /// Max node/entry wrapper objects stored in the node-KV map.
    pub fn node_kv_cap(self) -> usize {
        match self {
            ReportSize::Small => 500_000,
            ReportSize::Default => 1_250_000,
            ReportSize::Large => 2_500_000,
            ReportSize::Max => 5_000_000, // original
        }
    }

    /// Max element slots sampled per collection for the value-type breakdown.
    pub fn coll_values_per_collection(self) -> usize {
        match self {
            ReportSize::Small => 64,
            ReportSize::Default => 256,
            ReportSize::Large => 512,
            ReportSize::Max => 4_096, // original
        }
    }

    /// Max distinct collections whose element types are tallied.
    pub fn coll_values_group_cap(self) -> usize {
        match self {
            ReportSize::Small => 10_000,
            ReportSize::Default => 50_000,
            ReportSize::Large => 100_000,
            ReportSize::Max => 200_000, // original
        }
    }
}

/// Output format for the analysis report.
#[derive(Clone, Copy, PartialEq)]
pub enum OutputFormat {
    /// Human-readable Markdown.
    Md,
    /// Markdown with embedded graph/chart blocks.
    MdGraphs,
    /// Canonical Report JSON (deterministic field order).
    Json,
    /// Standalone HTML.
    Html,
}

/// Default depth cap for bounded `path()` walks in edge-query planning; the
/// `--query-path-depth` flag overrides it. Aliases `query::DEFAULT_PATH_DEPTH_CAP`
/// so there is exactly one numeric source of truth.
pub const DEFAULT_QUERY_PATH_DEPTH: usize = crate::query::DEFAULT_PATH_DEPTH_CAP;

/// Always-applied per-analysis caps, populated from `--detail`. All four heavy
/// analyses (root paths, alloc sites, thread locals, dominator tree) now run
/// unconditionally; these caps bound their output size. `--detail default`
/// reproduces the historical cap values so MAT/golden parity is unchanged.
#[derive(Clone)]
pub struct AnalyzeOptions {
    pub root_path_max_depth: usize,
    pub alloc_sites_top: usize,
    pub thread_locals_per_thread: usize,
    pub dominator_tree_max_nodes: usize,
    pub dominator_tree_max_depth: usize,
    pub leak_children_cap: usize,
    pub top_consumers: usize,
    /// How many histogram rows (sorted by retained desc) get a root-path chain.
    /// Capped to avoid O(k×n) scan regression on dumps with many unique classes.
    pub hist_root_path_top: usize,
    pub find_duplicates: bool,
    pub collections: bool,
    pub collection_config: Option<std::path::PathBuf>,
    pub coll_descs: Vec<crate::pass2::CollDesc>,
    /// Inline OQL query strings (from `--query`, repeatable).
    pub queries: Vec<String>,
    /// Optional file of OQL queries, one per non-empty/non-comment line.
    pub query_file: Option<String>,
    /// Max hops for OQL `path(a, b)` bounded walks (always > 0).
    pub query_path_depth: usize,
    /// Restrict OQL result rows to GC-reachable objects (Eclipse MAT parity).
    /// The `query` subcommand sets this by default; analyze leaves it off so the
    /// report stays byte-identical unless `--reachable-only` is passed.
    pub reachable_only: bool,
    /// Store field-name labels on forward edges so root-path steps show
    /// `ParentClass.fieldName → ChildClass`. Gated: adds ~2 bytes per edge
    /// (~100–500 MB extra RSS on multi-GB dumps).
    pub ref_paths: bool,
    /// Capture outbound-reference graph + dominator subtree for the top biggest
    /// objects. Enables click-through in the HTML report. Adds ~1-3 MB to the
    /// report JSON; captured in ~30 MB of peak RAM freed after build_model.
    pub obj_graph: bool,
    /// Capture tier for --obj-graph: controls edge_cap per object.
    /// small=100 edges (default), medium=150, large=300.
    pub report_size: ReportSize,
    /// Embed the React bundle as an uncompressed inline <script> in the HTML
    /// report so it is human-readable and editable in DevTools. Output is much
    /// larger but easier to inspect/modify. Implies HTML output format.
    pub dev_report: bool,
    /// Read the React bundle from this path at runtime instead of using the
    /// compile-time embedded bytes. Lets JS/CSS changes take effect without
    /// rebuilding the binary. Only meaningful with dev_report=true.
    pub bundle_path: Option<std::path::PathBuf>,
    /// Skip build_model + render. Used by `mat caches` which discards the report.
    pub skip_report: bool,
    /// Compute per-class reference-field statistics (null/non-null counts, total
    /// retained size of pointees). Opt-in; off by default. Adds O(n) pass.
    pub field_stats: bool,
    /// Force the unreachable-forest dominator pass even when the unreachable set
    /// exceeds the auto-skip threshold. Set by --full-analysis. When false (default)
    /// the pass is skipped on dumps where unreachable objects exceed 500K, falling
    /// back to a shallow-by-class aggregate to keep wall time bounded.
    pub force_unreachable_dominator: bool,
    /// Make the disk cache query-ready (`--cache`): also persist the per-object
    /// `kind` and `class_ids` tables in `arrays.bin` (about 0.4 MB per million
    /// objects), so later OQL queries (`query`, REPL, server, MCP) start from
    /// the cache instead of re-parsing the dump. On an existing cache that
    /// lacks them this costs one extra pass 1. Off by default;
    /// `HPROF_QUERY_CACHE=1` turns it on everywhere (e.g. for the MCP server).
    /// See docs/QUERY-CACHE.md.
    pub query_cache: bool,
    /// User-defined categories, already resolved at CLI-parse time (file
    /// `[[category]]` entries merged with any `--category name=prefix` CLI
    /// entries, user entries first — see `resolve_categories` in main.rs and
    /// `classify.rs` module docs). Unlike `collection_config`, there is no
    /// later-stage need to re-read the source config path (nothing re-derives
    /// categories after this point), so only the resolved list is carried,
    /// not the path it came from. Library callers (WASM, MCP, tests) can also
    /// populate this directly without a config file. Empty means "built-ins
    /// only" (`framework`, `jdk`, else `other`).
    pub categories: Vec<crate::classify::CategoryDef>,
}

impl Default for AnalyzeOptions {
    /// The `--detail default` preset (historical cap values).
    fn default() -> Self {
        DetailLevel::Default.options()
    }
}

impl AnalyzeOptions {
    /// Parse `"NAME=PREFIX"` specs (same format as `--category`) and set
    /// `categories`. Called from the binary's `heap` subcommand to avoid a
    /// crate-path mismatch between `opts::CategoryDef` and
    /// `hprof_analyzer::classify::CategoryDef`.
    #[allow(dead_code)]
    pub fn with_category_specs(mut self, specs: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        for spec in specs {
            let spec = spec.as_ref();
            let Some((name, prefix)) = spec.split_once('=') else {
                continue;
            };
            if name.is_empty() || prefix.is_empty() {
                continue;
            }
            self.categories
                .push(crate::classify::CategoryDef::prefix(name, &[prefix]));
        }
        self
    }

    /// Load `[[category]]` entries from a TOML config file and append them after
    /// any already set (e.g. from `with_category_specs`). A missing or unreadable
    /// file is silently ignored (same behaviour as the CLI path).
    #[allow(dead_code)]
    pub fn with_category_config(mut self, path: Option<&std::path::Path>) -> Self {
        let extra = crate::collection_config::load_config_categories(path);
        self.categories.extend(extra);
        self
    }
}

/// Output-size preset. `Default` reproduces the historical cap values so
/// MAT/golden parity is unchanged; `Minimal`/`Max` scale the caps down/up.
#[derive(Clone, Copy, PartialEq)]
pub enum DetailLevel {
    Minimal,
    Default,
    Max,
}

impl DetailLevel {
    pub fn options(self) -> AnalyzeOptions {
        // (root_depth, alloc_top, thread_locals, dom_nodes, dom_depth,
        //  leak_children, top_consumers, hist_root_path_top)
        let (rd, at, tl, dn, dd, lc, tc, hrpt) = match self {
            DetailLevel::Minimal => (10, 15, 5, 500, 10, 15, 10, 10),
            DetailLevel::Default => (30, 50, 20, 5000, 20, 50, 20, 20),
            DetailLevel::Max => (200, 500, 100, 100_000, 50, 500, 100, 100),
        };
        AnalyzeOptions {
            root_path_max_depth: rd,
            alloc_sites_top: at,
            thread_locals_per_thread: tl,
            dominator_tree_max_nodes: dn,
            dominator_tree_max_depth: dd,
            leak_children_cap: lc,
            top_consumers: tc,
            hist_root_path_top: hrpt,
            find_duplicates: false,
            collections: false,
            collection_config: None,
            // BUGFIX: this used to be `Vec::new()`, which meant every entry
            // point EXCEPT the top-level `analyze` CLI command (the only call
            // site that explicitly calls `collection_config::load_collection_descs`,
            // see main.rs) silently got zero collection-class recognition —
            // `heap report`/`heap summary`/the MCP server/the WASM browser
            // explorer/the HTTP `server` subcommand all built `AnalyzeOptions`
            // via `::default()` or a bare `DetailLevel::options()`, so
            // `ArrayList`/`HashMap`/etc. were never classified as
            // `ClassRole::Collection` (see `pass2::fielddecode::classify`),
            // regardless of flags passed. Concretely this made the always-on
            // `EmptyCollectionCemetery` triage rule (and `collections_by_size`,
            // `kind_summary`, `map_collision_ratio`, `OverCapacityCollections`)
            // silently empty through every path but `analyze`. Seeding the
            // built-in list here (no file I/O — just the static JDK/Trove/
            // Eclipse descriptor table) fixes every call site uniformly. The
            // `analyze` CLI path still separately calls
            // `load_collection_descs(explicit_path)` to additionally merge in
            // a user's `.hprof-analyzer.toml`/`--collection-config` entries,
            // which this default intentionally does not attempt (no path to
            // search from library code with no CLI context).
            coll_descs: crate::pass2::builtin_coll_descs(),
            queries: Vec::new(),
            query_file: None,
            query_path_depth: DEFAULT_QUERY_PATH_DEPTH,
            reachable_only: false,
            ref_paths: false,
            obj_graph: false,
            report_size: ReportSize::Default,
            dev_report: false,
            bundle_path: None,
            skip_report: false,
            field_stats: false,
            force_unreachable_dominator: false,
            query_cache: std::env::var_os("HPROF_QUERY_CACHE").is_some_and(|v| v != "0"),
            categories: Vec::new(),
        }
    }
}

/// clap `ValueEnum` for `--detail` (native builds only; clap is a native dependency).
#[cfg(feature = "native")]
impl clap::ValueEnum for DetailLevel {
    fn value_variants<'a>() -> &'a [Self] {
        &[DetailLevel::Minimal, DetailLevel::Default, DetailLevel::Max]
    }
    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(match self {
            DetailLevel::Minimal => clap::builder::PossibleValue::new("minimal"),
            DetailLevel::Default => clap::builder::PossibleValue::new("default"),
            DetailLevel::Max => clap::builder::PossibleValue::new("max"),
        })
    }
}
