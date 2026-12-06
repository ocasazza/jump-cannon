//! Shared application state.
//!
//! `AppState` is cloneable (single `Arc`) and stable for the server's
//! lifetime. The *graph data itself* (nodes/edges/derived caches) lives
//! inside an [`ArcSwap<GraphSnapshot>`] so the watcher task (see
//! `watcher.rs`) can atomically swap in a fresh snapshot after a vault
//! reload without coordinating with in-flight HTTP handlers.
//!
//! Handlers read by calling `state.snapshot()` (a single atomic load) at
//! the top of the function. The returned `Arc<GraphSnapshot>` is then
//! held for the duration of the request — even if a swap happens
//! mid-handler, the old snapshot stays alive until the last reader drops
//! its `Arc`.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use arc_swap::ArcSwap;
use bytes::Bytes;
use data_loader::{HostedImporter, ImportError, ImporterSchema, LoadResult, SearchDocument};
use vault_data::VaultGraph;

use crate::compute_broker::ComputeBroker;
use crate::gpu_session::GpuSessionHandle;
use crate::importer_catalog::ImporterCatalog;
use crate::progress::ProgressLog;
use crate::search_index::SearchIndex;

/// Sanitized importer identity associated with one exact snapshot revision.
/// Capability scopes stay in the host descriptor and are never exposed here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSource {
    pub id: String,
    pub name: String,
    pub version: String,
}

impl SnapshotSource {
    pub fn new(id: impl Into<String>, name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
        }
    }
}

/// Negotiated response content encoding for cached `/graph/*` endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentEncoding {
    Identity,
    Gzip,
    Zstd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CacheEncoding {
    Gzip,
    Zstd,
}

/// Everything derived from the on-disk vault. Built by
/// [`GraphSnapshot::build`] and swapped in atomically by the watcher
/// after each reload.
pub struct GraphSnapshot {
    /// Process-local identity for this complete graph materialization. Every
    /// rebuild receives a fresh non-zero value, even when the node count is
    /// unchanged, so independently fetched buffers and remote layout frames
    /// can prove that they belong to the same snapshot.
    pub revision: u64,
    pub graph: VaultGraph,
    /// Sanitized identity of the source that produced this exact graph.
    pub source: SnapshotSource,
    /// Importer-owned discovery schema associated with this exact revision.
    pub schema: ImporterSchema,
    /// Full-text index built from validated importer documents before the
    /// snapshot becomes visible.
    pub search_index: SearchIndex,
    /// Edge kind palette served at `/graph/edge-kinds`: index `k - 1` of the
    /// `k` stored per edge in the `edge_kinds` binary buffer (`0` = untyped).
    /// Declared edge types first, then any undeclared kinds the graph
    /// carries, sorted (see [`crate::binary::edge_kinds`]).
    pub edge_kind_palette: Vec<String>,
    /// Precomputed bulk-numeric binary buffers. Built once per snapshot;
    /// per-request handlers clone `Bytes` (O(1) refcount bump, zero copy).
    pub binary_cache: HashMap<String, Bytes>,
    ids_json: OnceLock<Bytes>,
    ids_bin: OnceLock<Bytes>,
    csr_bin: OnceLock<Bytes>,
    compressed_cache: RwLock<HashMap<(String, CacheEncoding), Bytes>>,
}

impl GraphSnapshot {
    /// Dense node index matching `VaultGraph.nodes` insertion order (O(1)).
    #[inline]
    pub fn id_to_idx(&self, id: &str) -> Option<u32> {
        self.graph.nodes.get_index_of(id).map(|i| i as u32)
    }

    /// Node id at dense index `idx` (O(1)).
    #[inline]
    pub fn idx_to_id(&self, idx: usize) -> Option<&str> {
        self.graph.nodes.get_index(idx).map(|(id, _)| id.as_str())
    }

    /// Dense-index ordered iterator over node ids without duplicating Strings.
    #[inline]
    pub fn node_ids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.graph.nodes.keys().map(String::as_str)
    }

    /// Cached JSON array of dense-ordered node ids for `/graph/ids`.
    pub fn ids_json(&self) -> Bytes {
        self.ids_json
            .get_or_init(|| {
                let ids: Vec<&str> = self.node_ids().collect();
                Bytes::from(serde_json::to_vec(&ids).expect("serialize node ids"))
            })
            .clone()
    }

    /// Cached length-prefixed UTF-8 node ids for `/graph/ids.bin`.
    pub fn ids_bin(&self) -> Bytes {
        self.ids_bin
            .get_or_init(|| Bytes::from(crate::binary::ids_bin_buffer(&self.graph)))
            .clone()
    }

    /// Cached symmetrized CSR adjacency buffer for `/graph/csr.bin` and compute worker pushes.
    pub fn csr_bin(&self) -> Bytes {
        self.csr_bin
            .get_or_init(|| {
                let edges = self
                    .binary_cache
                    .get("edges")
                    .map(Bytes::as_ref)
                    .unwrap_or(&[]);
                Bytes::from(crate::binary::csr_bin_buffer(
                    self.graph.nodes.len() as u32,
                    edges,
                ))
            })
            .clone()
    }

    /// Return `raw` or a lazily cached compressed variant for `encoding`.
    pub fn encoded_buffer(&self, key: &str, raw: &Bytes, encoding: ContentEncoding) -> Bytes {
        let cache_enc = match encoding {
            ContentEncoding::Identity => return raw.clone(),
            ContentEncoding::Gzip => CacheEncoding::Gzip,
            ContentEncoding::Zstd => CacheEncoding::Zstd,
        };
        if raw.is_empty() {
            return raw.clone();
        }
        let cache_key = (key.to_owned(), cache_enc);
        if let Ok(guard) = self.compressed_cache.read() {
            if let Some(buf) = guard.get(&cache_key) {
                return buf.clone();
            }
        }
        let compressed = match cache_enc {
            CacheEncoding::Gzip => {
                let mut enc = flate2::write::GzEncoder::new(
                    Vec::with_capacity(raw.len() / 3),
                    flate2::Compression::fast(),
                );
                enc.write_all(raw).expect("gzip encode to Vec");
                Bytes::from(enc.finish().expect("gzip finish"))
            }
            CacheEncoding::Zstd => {
                Bytes::from(zstd::bulk::compress(raw, 3).expect("zstd compress"))
            }
        };
        if let Ok(mut guard) = self.compressed_cache.write() {
            guard.entry(cache_key).or_insert_with(|| compressed.clone());
        }
        compressed
    }

    /// Build a fresh snapshot from a loaded `VaultGraph`. Recomputes all
    /// derived caches and reports granular progress through `progress`.
    pub fn build(
        mut graph: VaultGraph,
        source: SnapshotSource,
        schema: ImporterSchema,
        search_documents: Vec<SearchDocument>,
        progress: &dyn data_loader::ImportProgress,
    ) -> Result<Self, ImportError> {
        let nodes = graph.nodes.len();
        let edges = graph.edge_count();

        // --- Validation ---
        let st_val = progress.stage("Validating graph schema");
        schema.validate_output(&graph, &search_documents)?;
        graph.validate().map_err(|error| ImportError::Map {
            message: format!("invalid graph snapshot: {error}"),
        })?;
        progress.advance(st_val, None, &format!("{nodes} nodes, {edges} edges"));
        progress.finish(st_val);

        // --- Search index ---
        let st_idx = progress.stage("Building full-text search index");
        let doc_count = search_documents.len();
        progress.advance(st_idx, None, &format!("{doc_count} documents"));
        let search_index = SearchIndex::build_with_indices(&schema, &search_documents, |id| {
            graph.nodes.get_index_of(id).map(|i| i as u32)
        })
        .map_err(|error| ImportError::Map {
            message: format!("build discovery index: {error:#}"),
        })?;
        progress.finish(st_idx);

        // --- Meta summary (before dropping search_documents) ---
        let st_meta = progress.stage("Building facet summary");
        let meta_summary = Bytes::from(crate::server::build_meta_summary_bytes(
            &graph,
            &schema,
            &search_documents,
        )?);
        progress.finish(st_meta);

        // Free search_documents before allocating bulk numeric buffers.
        drop(search_documents);

        // Strip large text fields now stored in Tantivy from node frontmatter.
        let offloaded_keys: Vec<String> = search_index
            .offloaded_field_keys()
            .map(str::to_owned)
            .collect();
        if !offloaded_keys.is_empty() {
            for node in graph.nodes.values_mut() {
                let mut removed = false;
                for key in &offloaded_keys {
                    if node.meta.frontmatter.remove(key).is_some() {
                        removed = true;
                    }
                }
                if removed {
                    node.meta.frontmatter.shrink_to_fit();
                }
            }
        }
        static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);
        let revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
        assert_ne!(revision, 0, "graph revision counter exhausted");

        // --- Binary caches: positions + edges + metrics ---
        let metric_names = &[
            "degree", "indegree", "outdegree", "pagerank", "betweenness",
            "kcore", "community", "wcc",
        ];
        // community_levels + up to N community_l{k} levels
        let total_metrics = metric_names.len() + 1 + graph.community_levels.len();
        let st_metrics = progress.stage("Computing graph metrics");
        let mut binary_cache: HashMap<String, Bytes> = HashMap::new();
        binary_cache.insert("meta_summary".into(), meta_summary);

        #[allow(clippy::identity_op)]
        let mut metric_idx = 0;
        let done = |progress: &dyn data_loader::ImportProgress, st: u64, idx: &mut usize, label: &str| {
            *idx += 1;
            let frac = *idx as f32 / total_metrics as f32;
            progress.advance(st, Some(frac), label);
        };

        // Layout buffers (fast)
        binary_cache.insert(
            "positions".into(),
            Bytes::from(crate::binary::positions_buffer(&graph)),
        );
        binary_cache.insert(
            "edges".into(),
            Bytes::from(crate::binary::edges_buffer(&graph)),
        );
        let edge_kinds = crate::binary::edge_kinds(&graph, &schema.edge_types);
        binary_cache.insert("edge_kinds".into(), Bytes::from(edge_kinds.indices));
        done(progress, st_metrics, &mut metric_idx, "positions + edges");

        // Graph metrics
        for name in metric_names {
            if let Some(buf) = crate::binary::metric_buffer(&graph, name) {
                binary_cache.insert(name.to_string(), Bytes::from(buf));
            }
            done(progress, st_metrics, &mut metric_idx, name);
        }
        // Louvain dendrogram levels
        if let Some(buf) = crate::binary::metric_buffer(&graph, "community_levels") {
            binary_cache.insert("community_levels".to_string(), Bytes::from(buf));
        }
        done(progress, st_metrics, &mut metric_idx, "community_levels");
        for k in 0..graph.community_levels.len() {
            let name = format!("community_l{k}");
            if let Some(buf) = crate::binary::metric_buffer(&graph, &name) {
                let bytes = if k == 0 {
                    match binary_cache.get("community") {
                        Some(comm) if comm.as_ref() == buf.as_slice() => comm.clone(),
                        _ => Bytes::from(buf),
                    }
                } else {
                    Bytes::from(buf)
                };
                binary_cache.insert(name.clone(), bytes);
                done(progress, st_metrics, &mut metric_idx, &name);
            }
        }
        progress.finish(st_metrics);

        Ok(Self {
            revision,
            graph,
            source,
            schema,
            search_index,
            edge_kind_palette: edge_kinds.palette,
            binary_cache,
            ids_json: OnceLock::new(),
            ids_bin: OnceLock::new(),
            csr_bin: OnceLock::new(),
            compressed_cache: RwLock::new(HashMap::new()),
        })
    }
}

/// Cloneable handle to the shared application state.
#[derive(Clone)]
pub struct AppState {
    pub inner: Arc<AppStateInner>,
}

pub struct AppStateInner {
    pub vault_root: PathBuf,
    /// The active importer pipeline. Existing synchronous loaders are adapted
    /// through `data_loader`'s compatibility implementation.
    pub importer: HostedImporter,
    /// Atomically swappable graph + derived caches. The watcher task
    /// publishes new snapshots after each vault reload.
    pub snapshot: ArcSwap<GraphSnapshot>,
    /// When `Some`, /assets/* and / are read from this directory at request
    /// time (dev mode: edit JS/CSS/HTML, refresh browser, no rebuild).
    pub assets_dir: Option<PathBuf>,
    /// gRPC client to a `graph-compute` worker.
    pub compute_broker: ComputeBroker,
    /// On-demand GPU session controller (Kueue-admitted compute Job + Service
    /// lifecycle). `None` when the feature is disabled — no template mounted
    /// or no kube client — so local dev is completely unaffected (R11).
    pub gpu_session: Option<GpuSessionHandle>,
    /// Append-only event log mirrored by the frontend's `Progress` UI
    /// (poll via `GET /progress?since=<seq>`). Used by the watcher to
    /// surface "Scanning vault / Loading graph / Rebuilding search
    /// index" task bars in the footer.
    pub progress: Arc<ProgressLog>,
    /// Bounded, non-secret deployment source catalog exposed read-only at
    /// `GET /importers`. This never grants effects or changes the active
    /// process-lifetime importer.
    pub importer_catalog: ImporterCatalog,
    /// Push reload trigger for `WatchPlan::Push` importers. `Some` only when
    /// the host wired one via [`AppState::with_push_trigger`]; each received
    /// tick runs a full snapshot rebuild (see `watcher.rs`). Standalone
    /// graph-api never sets this — push sources without a trigger keep the
    /// old warn-and-disable behavior.
    pub push_trigger: Option<tokio::sync::watch::Receiver<u64>>,
}

impl AppState {
    pub fn new(
        vault_root: PathBuf,
        importer: HostedImporter,
        loaded: LoadResult,
        assets_dir: Option<PathBuf>,
        compute_broker: ComputeBroker,
        progress: Arc<ProgressLog>,
    ) -> Result<Self, ImportError> {
        Self::new_with_importer_catalog(
            vault_root,
            importer,
            loaded,
            assets_dir,
            compute_broker,
            progress,
            ImporterCatalog::default(),
        )
    }

    /// Construct application state with a validated deployment-owned source
    /// catalog. The legacy [`Self::new`] constructor intentionally remains so
    /// embedders and tests that do not need catalog metadata keep working.
    pub fn new_with_importer_catalog(
        vault_root: PathBuf,
        importer: HostedImporter,
        loaded: LoadResult,
        assets_dir: Option<PathBuf>,
        compute_broker: ComputeBroker,
        progress: Arc<ProgressLog>,
        importer_catalog: ImporterCatalog,
    ) -> Result<Self, ImportError> {
        let descriptor = importer.descriptor();
        let source = SnapshotSource::new(&descriptor.id, &descriptor.name, &descriptor.version);
        let snapshot = GraphSnapshot::build(
            loaded.graph,
            source,
            descriptor.schema,
            loaded.search_documents,
            &*progress,
        )?;
        Ok(Self {
            inner: Arc::new(AppStateInner {
                vault_root,
                importer,
                snapshot: ArcSwap::new(Arc::new(snapshot)),
                assets_dir,
                compute_broker,
                gpu_session: None,
                progress,
                importer_catalog,
                push_trigger: None,
            }),
        })
    }

    /// Attach a push-trigger receiver for a `WatchPlan::Push` importer.
    /// Consumes + returns self so the host can chain it onto the constructor
    /// before the state is shared; if the `Arc` is already shared the
    /// receiver is dropped with a warning (a startup ordering bug, not a
    /// runtime hazard).
    pub fn with_push_trigger(mut self, rx: tokio::sync::watch::Receiver<u64>) -> Self {
        match Arc::get_mut(&mut self.inner) {
            Some(inner) => inner.push_trigger = Some(rx),
            None => tracing::warn!("push trigger dropped: AppState already shared"),
        }
        self
    }

    /// Attach the GPU session controller handle. Consumes + returns self so
    /// `main` can chain it onto the constructor before the state is shared;
    /// if the `Arc` is already shared the handle is dropped with a warning
    /// (a startup ordering bug, not a runtime hazard).
    pub fn with_gpu_session(mut self, handle: Option<GpuSessionHandle>) -> Self {
        match Arc::get_mut(&mut self.inner) {
            Some(inner) => inner.gpu_session = handle,
            None => tracing::warn!("gpu session handle dropped: AppState already shared"),
        }
        self
    }

    /// Single atomic load of the current snapshot. Hold the returned
    /// `Arc` for the duration of the request — swaps elsewhere won't
    /// invalidate it.
    #[inline]
    pub fn snapshot(&self) -> Arc<GraphSnapshot> {
        self.inner.snapshot.load_full()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilt_snapshots_receive_distinct_nonzero_revisions() {
        let schema = test_schema();
        let progress = data_loader::NoProgress;
        let first = GraphSnapshot::build(
            VaultGraph::default(),
            SnapshotSource::new("test", "Test", "1"),
            schema.clone(),
            Vec::new(),
            &progress,
        )
        .unwrap();
        let second = GraphSnapshot::build(
            VaultGraph::default(),
            SnapshotSource::new("test", "Test", "1"),
            schema,
            Vec::new(),
            &progress,
        )
        .unwrap();
        assert_ne!(first.revision, 0);
        assert_ne!(second.revision, 0);
        assert_ne!(first.revision, second.revision);
    }

    #[test]
    fn binary_cache_uses_zero_copy_bytes_and_shares_community_l0() {
        use vault_data::{VaultEdge, VaultNode};

        let mut graph = VaultGraph::new();
        for (i, c) in [0usize, 0, 1, 1].into_iter().enumerate() {
            let mut node = VaultNode {
                id: format!("generate:test:n{i}"),
                meta: vault_data::NodeMeta::new("test", format!("Node {i}")),
                ..Default::default()
            };
            node.metrics.community = c;
            graph.add_node(node);
        }
        graph.add_edge(VaultEdge::new("generate:test:n0", "generate:test:n1"));
        graph.add_edge(VaultEdge::new("generate:test:n2", "generate:test:n3"));
        graph.community_levels = vec![vec![0, 0, 1, 1], vec![0, 1, 2, 3]];

        let docs: Vec<SearchDocument> = graph
            .nodes
            .values()
            .map(|n| {
                SearchDocument::new(&n.id)
                    .with("id", n.id.clone())
                    .with("title", n.meta.title.clone())
                    .with("tags", serde_json::json!([]))
            })
            .collect();
        let snap = GraphSnapshot::build(
            graph,
            SnapshotSource::new("test", "Test", "1"),
            test_schema(),
            docs,
            &data_loader::NoProgress,
        )
        .unwrap();

        let comm = snap.binary_cache.get("community").expect("community");
        let l0 = snap.binary_cache.get("community_l0").expect("community_l0");
        assert_eq!(comm.as_ptr(), l0.as_ptr(), "community_l0 must share Bytes with community");
        assert_eq!(comm.clone().as_ptr(), comm.as_ptr(), "Bytes::clone is zero-copy");

        assert_eq!(
            snap.ids_json().as_ptr(),
            snap.ids_json().as_ptr(),
            "ids_json must be cached per snapshot"
        );
        assert_eq!(
            snap.csr_bin().as_ptr(),
            snap.csr_bin().as_ptr(),
            "csr_bin must be cached per snapshot"
        );
    }

    #[test]
    fn body_text_is_stripped_from_frontmatter_and_recoverable_from_search_index() {
        use data_loader::{DiscoveryField, DiscoveryFieldType, EdgeTypeSchema, TagHierarchySchema};
        use vault_data::VaultNode;

        let schema = ImporterSchema::new(
            "httpjson",
            vec![
                DiscoveryField::new("id", DiscoveryFieldType::Keyword, true).searchable(2),
                DiscoveryField::new("title", DiscoveryFieldType::Text, true).searchable(3),
                DiscoveryField::new("tags", DiscoveryFieldType::KeywordList, true)
                    .searchable(2)
                    .facetable(),
                DiscoveryField::new("body", DiscoveryFieldType::Text, false)
                    .searchable(4)
                    .snippet(),
            ],
            vec![EdgeTypeSchema::directed("relationship", "test")],
            TagHierarchySchema::slash(),
        );

        let body_text = "Detailed memory body about distributed consensus and Raft elections.";
        let node_id = "httpjson:test:mem-1";
        let mut graph = VaultGraph::new();
        let mut meta = vault_data::NodeMeta::new("test", "Raft note");
        meta.frontmatter
            .insert("body".into(), serde_json::json!(body_text));
        meta.frontmatter
            .insert("state".into(), serde_json::json!("valid"));
        graph.add_node(VaultNode {
            id: node_id.into(),
            meta,
            ..Default::default()
        });

        let docs = vec![SearchDocument::new(node_id)
            .with("id", node_id)
            .with("title", "Raft note")
            .with("tags", serde_json::json!([]))
            .with("body", body_text)];

        let snap = GraphSnapshot::build(
            graph,
            SnapshotSource::new("test", "Test", "1"),
            schema,
            docs,
            &data_loader::NoProgress,
        )
        .unwrap();

        let node = snap.graph.nodes.get(node_id).expect("node present");
        assert!(
            !node.meta.frontmatter.contains_key("body"),
            "body text must be stripped from in-memory frontmatter"
        );
        assert_eq!(
            node.meta.frontmatter.get("state"),
            Some(&serde_json::json!("valid")),
            "non-text frontmatter fields must be preserved"
        );

        let restored = snap.search_index.stored_offloaded_fields(node_id);
        assert_eq!(restored.get("body").map(String::as_str), Some(body_text));

        let hits = snap.search_index.search("consensus", 5, true).unwrap();
        assert_eq!(hits.total, 1);
        assert_eq!(hits.hits[0].id, node_id);
        assert!(hits.hits[0].snippet.contains("<b>consensus</b>"));
    }

    fn test_schema() -> ImporterSchema {
        use data_loader::{DiscoveryField, DiscoveryFieldType, EdgeTypeSchema, TagHierarchySchema};

        ImporterSchema::new(
            "generate",
            vec![
                DiscoveryField::new("id", DiscoveryFieldType::Keyword, true).searchable(2),
                DiscoveryField::new("title", DiscoveryFieldType::Text, true).searchable(3),
                DiscoveryField::new("tags", DiscoveryFieldType::KeywordList, true)
                    .searchable(2)
                    .facetable(),
            ],
            vec![EdgeTypeSchema::directed("relationship", "test")],
            TagHierarchySchema::slash(),
        )
    }
}
