//! tonic gRPC service implementation.
//!
//! `Compute::Subscribe` returns a server-streaming `PositionDelta` channel
//! backed by `tokio::sync::broadcast`. The simulation tick task is the sole
//! producer; clients subscribing late simply pick up at the next frame.
//!
//! `Compute::TopoFisheye` is a bidirectional stream: each client message
//! requests a fresh topological-fisheye view focused at a given node, and
//! the server replies with one `HybridFrame` per message. The expensive
//! multilevel hierarchy is built once per `graph_id` and cached on the
//! service struct, so subsequent focus changes only pay for the hybrid
//! graph construction + distortion (paper §5–6), which is `O(m log m)`
//! in the hybrid-graph size.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use futures_core::Stream;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tonic::{Request, Response, Status};

use crate::engines::GraphAttributes as HostGraphAttributes;
use crate::partition::HaloDelta as HostHaloDelta;
use crate::proto::compute_server::Compute;
use crate::proto::{
    CoarsenSettings, EngineDescriptor, FocusRequest, GraphAttributes as ProtoGraphAttributes,
    HaloDelta, HealthRequest, HealthResponse, HybridFrame, ListEnginesRequest, ListEnginesResponse,
    LoadGraphRequest, LoadGraphResponse, PositionDelta, SubscribeRequest,
};
use crate::sim::{CsrGraph, SimState};
use crate::topo_fisheye::{
    build_hierarchy, build_hybrid, distort_radial, CoarsenParams, DistortParams, HybridParams,
    MatchWeights, TopoHierarchy,
};

/// Source of this worker's outgoing boundary halo for the distributed BSP
/// exchange (docs/compute-architecture.md §4, step c). The `ExchangeHalo` RPC
/// asks the provider, per inbound frame, "what boundary positions do I owe the
/// peer for this frame?" and streams the answer back.
///
/// This is the seam that keeps the gRPC handler honest without baking a full
/// distributed runtime into the service: a real worker installs a provider
/// backed by its [`Partition`](crate::partition::Partition) + live owned
/// positions; the single-process default installs none (the RPC then reports
/// `unimplemented`). `inbound` is the peer's delta for that frame, so a
/// provider may also use it to drive its own `apply_halo` before replying.
pub trait HaloProvider: Send + Sync {
    /// Boundary deltas this worker owns and the peer needs for `frame`. The
    /// peer's inbound delta for the same frame is supplied for context (e.g.
    /// to fold into the local engine before answering). Returning an empty Vec
    /// is legal (this worker owes the peer nothing this frame).
    fn outgoing_for(&self, frame: u64, inbound: &HostHaloDelta) -> Vec<HostHaloDelta>;
}

pub struct ComputeService {
    pub state: Arc<SimState>,
    /// Cache of multilevel hierarchies keyed by graph_id. Built lazily on
    /// the first `TopoFisheye` request for a graph and reused across
    /// subsequent focus changes (and across reconnecting clients) since
    /// the hierarchy depends only on the input topology + initial layout.
    hierarchies: Arc<Mutex<HashMap<String, Arc<TopoHierarchy>>>>,
    /// Distributed BSP halo source for `ExchangeHalo` (doc §4). `None` for the
    /// single-process default — the RPC then returns `unimplemented`.
    halo: Option<Arc<dyn HaloProvider>>,
}

impl ComputeService {
    pub fn new(state: Arc<SimState>) -> Self {
        Self {
            state,
            hierarchies: Arc::new(Mutex::new(HashMap::new())),
            halo: None,
        }
    }

    /// Install a [`HaloProvider`] so this service answers the distributed
    /// `ExchangeHalo` RPC (doc §4). Without one, `ExchangeHalo` is
    /// `unimplemented`.
    pub fn with_halo_provider(mut self, provider: Arc<dyn HaloProvider>) -> Self {
        self.halo = Some(provider);
        self
    }
}

type SubscribeStream = Pin<Box<dyn Stream<Item = Result<PositionDelta, Status>> + Send + 'static>>;

fn validate_graph_revision(expected: u64, actual: u64) -> Result<(), Status> {
    if expected == 0 || expected == actual {
        Ok(())
    } else {
        Err(Status::failed_precondition(format!(
            "graph revision mismatch: subscriber expects {expected}, worker has {actual}"
        )))
    }
}
type TopoFisheyeStream = Pin<Box<dyn Stream<Item = Result<HybridFrame, Status>> + Send + 'static>>;
type ExchangeHaloStream = Pin<Box<dyn Stream<Item = Result<HaloDelta, Status>> + Send + 'static>>;

/// String form of a `LayoutKind` for the `EngineDescriptor.kind` wire field
/// (FROZEN CONTRACT: "Physics" | "Static"). The renderer keys its picker off
/// these exact strings.
fn layout_kind_str(kind: graph_layouts::LayoutKind) -> &'static str {
    match kind {
        graph_layouts::LayoutKind::Physics => "Physics",
        graph_layouts::LayoutKind::Static => "Static",
    }
}

/// Decode a proto `HaloDelta` (frame + owner_id + raw-LE byte blobs) into the
/// host-readable [`HostHaloDelta`]. Bulk numeric fields ride raw LE per the
/// repo wire rule; `decode_bytes` enforces alignment + the positions↔node_ids
/// length invariant.
fn proto_to_host(d: HaloDelta) -> Result<HostHaloDelta, Status> {
    HostHaloDelta::decode_bytes(d.frame, d.owner_id, &d.node_ids, &d.positions, d.attributes)
        .map_err(|e| Status::invalid_argument(format!("malformed HaloDelta: {e}")))
}

/// Encode a host [`HostHaloDelta`] into the proto wire form (raw-LE bytes).
fn host_to_proto(d: &HostHaloDelta) -> HaloDelta {
    d.encode_proto()
}

/// Decode a proto `GraphAttributes` into the host `GraphAttributes`.
fn proto_attrs_to_host(a: ProtoGraphAttributes) -> Result<HostGraphAttributes, Status> {
    let cast_u32 = |name: &str, bytes: &[u8]| -> Result<Option<Vec<u32>>, Status> {
        if bytes.is_empty() {
            return Ok(None);
        }
        if bytes.len() % 4 != 0 {
            return Err(Status::invalid_argument(format!(
                "GraphAttributes.{name} misaligned: len {} is not a multiple of 4",
                bytes.len()
            )));
        }
        Ok(Some(bytemuck::cast_slice::<u8, u32>(bytes).to_vec()))
    };
    let cast_f32 = |name: &str, bytes: &[u8]| -> Result<Option<Vec<f32>>, Status> {
        if bytes.is_empty() {
            return Ok(None);
        }
        if bytes.len() % 4 != 0 {
            return Err(Status::invalid_argument(format!(
                "GraphAttributes.{name} misaligned: len {} is not a multiple of 4",
                bytes.len()
            )));
        }
        Ok(Some(bytemuck::cast_slice::<u8, f32>(bytes).to_vec()))
    };

    Ok(HostGraphAttributes {
        node_class: cast_u32("node_class", &a.node_class)?,
        node_coordination: cast_u32("node_coordination", &a.node_coordination)?,
        node_mass: cast_f32("node_mass", &a.node_mass)?,
        edge_len: cast_f32("edge_len", &a.edge_len)?,
        // No wire field yet for the per-node director (the proto is a follow-up
        // phase); injected directors are not reachable over the wire today, so
        // this stays `None` and the engine falls back to its structural source.
        node_director: None,
    })
}

#[tonic::async_trait]
impl Compute for ComputeService {
    type SubscribeStream = SubscribeStream;
    type TopoFisheyeStream = TopoFisheyeStream;
    type ExchangeHaloStream = ExchangeHaloStream;

    async fn subscribe(
        &self,
        req: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let req = req.into_inner();
        let active_revision = self.state.graph_revision.load(Ordering::Acquire);
        validate_graph_revision(req.graph_revision, active_revision)?;

        let current_generation = self.state.selection_generation.load(Ordering::Acquire);
        if req.selection_generation == 0 && current_generation != 0 {
            return Err(Status::failed_precondition(format!(
                "selection generation required: worker has {current_generation}"
            )));
        }
        if req.selection_generation != 0 && req.selection_generation < current_generation {
            return Err(Status::failed_precondition(format!(
                "stale selection generation {}: worker has {current_generation}",
                req.selection_generation
            )));
        }

        // ADR-002: a Subscribe may select + tune the layout engine. An empty
        // `layout_id` with no `params` means "leave whatever the worker is
        // already running" (the Phase-1 startup default). Otherwise we (re)init
        // the active engine from the registry. Single-worker model: there is
        // one active engine per process, so a select swaps it for everyone.
        // A halted engine stays halted until re-inited, so a client that names
        // a layout gets a fresh run instead of the stopped one.
        let active_halted = !req.layout_id.is_empty()
            && self
                .state
                .active
                .lock()
                .await
                .as_ref()
                .is_some_and(|a| a.engine.is_halted());
        let want_select = self.state.needs_engine_init.load(Ordering::Acquire)
            || req.selection_generation > current_generation
            || active_halted
            || (req.selection_generation == 0
                && (!req.layout_id.is_empty() || req.params.is_some()));
        if want_select {
            if !req.layout_id.is_empty() && !self.state.registry.contains(&req.layout_id) {
                return Err(Status::invalid_argument(format!(
                    "unknown layout_id {:?}",
                    req.layout_id
                )));
            }
            // google.protobuf.Struct -> serde_json::Value (Null when absent ⇒
            // the engine uses its built-in defaults).
            let params = req
                .params
                .map(struct_to_json)
                .unwrap_or(serde_json::Value::Null);
            let attributes = if let Some(a) = req.attributes {
                Some(proto_attrs_to_host(a)?)
            } else {
                None
            };
            let running = self
                .state
                .init_engine_for_generation(
                    &req.layout_id,
                    params,
                    attributes,
                    req.selection_generation,
                )
                .await
                .map_err(|e| Status::internal(format!("engine init failed: {e}")))?;
            tracing::info!(
                requested = %req.layout_id,
                running,
                "Subscribe selected layout engine"
            );
        }

        // Subscribe BEFORE returning so we don't miss the next tick.
        let mut rx = self.state.tx.subscribe();
        let stream = async_stream::try_stream! {
            loop {
                match rx.recv().await {
                    Ok(frame) => yield frame,
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "subscriber lagged; dropping frames");
                        continue;
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn health(
        &self,
        _req: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        let frame = *self.state.frame.read().await;
        let engine = self.state.engine_status.read().await.clone();
        Ok(Response::new(HealthResponse {
            ok: true,
            n_nodes: self.state.graph.read().await.n_nodes,
            frame,
            requested_layout_id: engine.requested_layout_id.to_string(),
            effective_layout_id: engine.effective_layout_id.to_string(),
            fallback_reason: engine.fallback_reason.unwrap_or_default(),
            graph_revision: self.state.graph_revision.load(Ordering::Acquire),
            selection_generation: self.state.selection_generation.load(Ordering::Acquire),
        }))
    }

    /// Hot-swap the worker's active graph (the self-assembly soup path). `csr` is
    /// the canonical binary CSR; optional `positions` seed the new layout. The
    /// next Subscribe re-inits the engine on it.
    async fn load_graph(
        &self,
        req: Request<LoadGraphRequest>,
    ) -> Result<Response<LoadGraphResponse>, Status> {
        let req = req.into_inner();
        let current_revision = self.state.graph_revision.load(Ordering::Acquire);
        let err = |e: String| {
            Ok(Response::new(LoadGraphResponse {
                ok: false,
                n_nodes: 0,
                error: e,
                graph_revision: current_revision,
            }))
        };
        let graph = match CsrGraph::from_bin_bytes(&req.csr) {
            Ok(g) => g,
            Err(e) => return err(format!("decode CSR: {e}")),
        };
        let positions = if req.positions.is_empty() {
            None
        } else {
            if req.positions.len() % 4 != 0 {
                return err("positions byte length not a multiple of 4".into());
            }
            Some(
                req.positions
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect::<Vec<f32>>(),
            )
        };
        match self
            .state
            .load_graph(graph, positions, req.graph_revision)
            .await
        {
            Ok(n) => {
                tracing::info!(
                    n_nodes = n,
                    graph_revision = req.graph_revision,
                    "LoadGraph: swapped active graph"
                );
                Ok(Response::new(LoadGraphResponse {
                    ok: true,
                    n_nodes: n,
                    error: String::new(),
                    graph_revision: req.graph_revision,
                }))
            }
            Err(e) => err(e),
        }
    }

    async fn list_engines(
        &self,
        _req: Request<ListEnginesRequest>,
    ) -> Result<Response<ListEnginesResponse>, Status> {
        let engines = self
            .state
            .registry
            .descriptors()
            .iter()
            .map(|d| EngineDescriptor {
                id: d.id.to_string(),
                display_name: d.display_name.to_string(),
                description: d.description.to_string(),
                kind: layout_kind_str(d.kind).to_string(),
            })
            .collect();
        Ok(Response::new(ListEnginesResponse {
            engines,
            default_id: self.state.registry.default_id().to_string(),
        }))
    }

    async fn topo_fisheye(
        &self,
        req: Request<tonic::Streaming<FocusRequest>>,
    ) -> Result<Response<Self::TopoFisheyeStream>, Status> {
        let state = self.state.clone();
        let hierarchies = self.hierarchies.clone();
        let mut in_stream = req.into_inner();

        let out = async_stream::try_stream! {
            while let Some(focus) = in_stream.next().await {
                let focus = focus.map_err(|e| Status::internal(format!("client stream error: {e}")))?;

                // Look up or build the hierarchy for this graph_id.
                let h = ensure_hierarchy(&state, &hierarchies, &focus).await
                    .map_err(|e| Status::internal(e))?;

                let frame = build_frame(&h, &focus);
                yield frame;
            }
        };
        Ok(Response::new(Box::pin(out)))
    }

    /// Distributed BSP halo exchange (doc §4, step c). For each boundary
    /// `HaloDelta` the peer streams in (the positions IT owns for some frame),
    /// this worker replies with the boundary `HaloDelta`s IT owns and the peer
    /// needs for that same frame, sourced from the installed [`HaloProvider`].
    ///
    /// Real transport, not the in-memory double: the bytes cross the tonic
    /// codec both ways. Without a provider installed the RPC is `unimplemented`
    /// (the single-process default uses [`LocalTransport`](crate::partition::LocalTransport)).
    async fn exchange_halo(
        &self,
        req: Request<tonic::Streaming<HaloDelta>>,
    ) -> Result<Response<Self::ExchangeHaloStream>, Status> {
        let provider = self.halo.clone().ok_or_else(|| {
            Status::unimplemented(
                "ExchangeHalo requires a HaloProvider; this worker runs single-process \
                 (LocalTransport). See docs/compute-architecture.md §4.",
            )
        })?;
        let mut in_stream = req.into_inner();

        let out = async_stream::try_stream! {
            while let Some(msg) = in_stream.next().await {
                let proto = msg
                    .map_err(|e| Status::internal(format!("peer halo stream error: {e}")))?;
                let frame = proto.frame;
                let inbound = proto_to_host(proto)?;
                // Reply with what this worker owes the peer for the SAME frame.
                for owed in provider.outgoing_for(frame, &inbound) {
                    yield host_to_proto(&owed);
                }
            }
        };
        Ok(Response::new(Box::pin(out)))
    }
}

/// Lazily build (or fetch from cache) the multilevel hierarchy for the
/// graph named in `focus.graph_id`. Empty graph_id is treated as the
/// implicit "the single graph this server is hosting" key.
async fn ensure_hierarchy(
    state: &Arc<SimState>,
    cache: &Arc<Mutex<HashMap<String, Arc<TopoHierarchy>>>>,
    focus: &FocusRequest,
) -> Result<Arc<TopoHierarchy>, String> {
    let key = focus.graph_id.clone();
    {
        let guard = cache.lock().await;
        if let Some(h) = guard.get(&key) {
            return Ok(h.clone());
        }
    }
    // Snapshot the current positions + graph, then build off-runtime.
    let positions = state.positions.read().await.clone();
    let graph = state.graph.read().await.clone(); // Arc clone
    let coarsen = coarsen_params_from_proto(&focus.coarsen);
    let h = tokio::task::spawn_blocking(move || {
        let edges = csr_to_edge_pairs(&graph);
        build_hierarchy(graph.n_nodes as usize, &edges, &positions, &coarsen)
    })
    .await
    .map_err(|e| format!("hierarchy build task panicked: {e}"))?;
    let arc = Arc::new(h);
    cache.lock().await.insert(key, arc.clone());
    Ok(arc)
}

/// Run §5 + §6 and pack the result into a `HybridFrame`. Pure CPU; cheap
/// enough to run inline on the tokio runtime for typical interactive
/// graph sizes (paper notes §6 is `O(m log m)` in the hybrid-graph size).
fn build_frame(h: &TopoHierarchy, focus: &FocusRequest) -> HybridFrame {
    let mut hybrid = build_hybrid(
        h,
        &HybridParams {
            focal_node: focus.focal_node,
            capacities: focus.capacities.clone(),
        },
    );

    // Focus XY = position of the focal node at level 0 (the paper's centre).
    let l0 = &h.levels[0];
    let f = focus.focal_node as usize;
    let focus_xy = if f < l0.n_nodes {
        [l0.positions[3 * f], l0.positions[3 * f + 1]]
    } else {
        [0.0, 0.0]
    };
    distort_radial(
        &mut hybrid,
        &DistortParams {
            alpha: if focus.alpha > 0.0 { focus.alpha } else { 1.0 },
            focus_xy,
            smoothing_window: 20,
        },
    );

    let n_nodes = hybrid.nodes.len() as u32;
    let n_edges = (hybrid.edges.len() / 2) as u32;

    // Pack (level, idx) pairs as u32×2 LE.
    let mut node_refs = Vec::with_capacity(8 * hybrid.nodes.len());
    for &(lvl, idx) in &hybrid.nodes {
        node_refs.extend_from_slice(&lvl.to_le_bytes());
        node_refs.extend_from_slice(&idx.to_le_bytes());
    }

    HybridFrame {
        n_nodes,
        node_refs,
        node_levels: bytemuck::cast_slice::<u32, u8>(&hybrid.node_levels).to_vec(),
        positions: bytemuck::cast_slice::<f32, u8>(&hybrid.positions).to_vec(),
        edges: bytemuck::cast_slice::<u32, u8>(&hybrid.edges).to_vec(),
        edge_levels: bytemuck::cast_slice::<u32, u8>(&hybrid.edge_levels).to_vec(),
        n_edges,
    }
}

fn coarsen_params_from_proto(p: &Option<CoarsenSettings>) -> CoarsenParams {
    let mut out = CoarsenParams::default();
    let p = match p {
        Some(p) => p,
        None => return out,
    };
    if p.max_levels > 0 {
        out.max_levels = p.max_levels as usize;
    }
    if p.target_size > 0 {
        out.target_size = p.target_size as usize;
    }
    if p.gt_max_hops > 0 {
        out.gt_max_hops = p.gt_max_hops;
    }
    let w = &mut out.weights;
    let any = p.w_proximity != 0.0
        || p.w_size != 0.0
        || p.w_connection != 0.0
        || p.w_neighborhood != 0.0
        || p.w_degree != 0.0;
    if any {
        *w = MatchWeights {
            w_proximity: p.w_proximity,
            w_size: p.w_size,
            w_connection: p.w_connection,
            w_neighborhood: p.w_neighborhood,
            w_degree: p.w_degree,
        };
    }
    out
}

/// Convert a CSR adjacency into the flat undirected edge-pair list the
/// topo-fisheye coarsener expects. We emit each undirected edge exactly
/// once (`src < dst`) to avoid double-counting in candidate generation.
fn csr_to_edge_pairs(g: &CsrGraph) -> Vec<u32> {
    let mut out = Vec::with_capacity(g.neighbors.len());
    for src in 0..g.n_nodes {
        let lo = g.offsets[src as usize] as usize;
        let hi = g.offsets[src as usize + 1] as usize;
        for &dst in &g.neighbors[lo..hi] {
            if src < dst {
                out.push(src);
                out.push(dst);
            }
        }
    }
    out
}

/// Convert a `google.protobuf.Struct` (top-level engine params object) into a
/// `serde_json::Value` so it can be fed to `LayoutEngine::set_params`. This is
/// the receiving half of the ADR-002 `serde_json::Value ↔ prost_types::Struct`
/// mapping; the sending half (`json_to_struct`) lives alongside it for the
/// broker/renderer client path. The two are exact inverses for the JSON value
/// domain (object/array/number/string/bool/null).
pub fn struct_to_json(s: prost_types::Struct) -> serde_json::Value {
    serde_json::Value::Object(
        s.fields
            .into_iter()
            .map(|(k, v)| (k, prost_value_to_json(v)))
            .collect(),
    )
}

/// Inverse of [`struct_to_json`]. A non-object JSON value can't be a protobuf
/// `Struct` (whose top level is always a map), so anything that isn't a JSON
/// object — including `Null` — maps to an empty `Struct`. Callers that want
/// "no params" should send `None` for the field rather than an empty struct,
/// but an empty struct is treated identically (engine defaults) on receipt.
pub fn json_to_struct(v: serde_json::Value) -> prost_types::Struct {
    match v {
        serde_json::Value::Object(map) => prost_types::Struct {
            fields: map
                .into_iter()
                .map(|(k, v)| (k, json_to_prost_value(v)))
                .collect(),
        },
        _ => prost_types::Struct::default(),
    }
}

fn prost_value_to_json(v: prost_types::Value) -> serde_json::Value {
    use prost_types::value::Kind;
    match v.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        // A protobuf `Struct` carries EVERY number as an f64 (it has no integer
        // kind). If we hand that straight back as a float `serde_json::Number`,
        // serde's integer-field decoders REJECT it — e.g. decoding
        // `GeometricSettings { class_affinity_dim: u32, max_angle_pairs: u32,
        // rng_seed: u64, … }` fails with "invalid type: floating point `1.0`,
        // expected u32", which silently broke the geometric engine's Subscribe
        // init over the wire. So coerce a whole-valued, in-range double back to a
        // JSON integer here. This is safe for float fields too: serde happily
        // deserializes an integer JSON number into f32/f64.
        Some(Kind::NumberValue(n)) => number_value_to_json(n),
        Some(Kind::StringValue(s)) => serde_json::Value::String(s),
        Some(Kind::BoolValue(b)) => serde_json::Value::Bool(b),
        Some(Kind::StructValue(s)) => struct_to_json(s),
        Some(Kind::ListValue(l)) => {
            serde_json::Value::Array(l.values.into_iter().map(prost_value_to_json).collect())
        }
    }
}

/// Map a protobuf `Struct` number (always f64) back to a `serde_json` number,
/// preferring an INTEGER representation when the value is whole and in range so
/// integer-typed engine settings (`u32`/`u64`/`i64`) decode. Non-integers and
/// out-of-range / non-finite values fall back to the f64 form.
fn number_value_to_json(n: f64) -> serde_json::Value {
    if n.is_finite() && n.fract() == 0.0 {
        if n >= 0.0 && n <= u64::MAX as f64 {
            return serde_json::Value::Number((n as u64).into());
        }
        if n >= i64::MIN as f64 && n <= i64::MAX as f64 {
            return serde_json::Value::Number((n as i64).into());
        }
    }
    serde_json::Number::from_f64(n)
        .map(serde_json::Value::Number)
        .unwrap_or(serde_json::Value::Null)
}

fn json_to_prost_value(v: serde_json::Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match v {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(b) => Kind::BoolValue(b),
        // serde_json numbers (incl. integers) collapse to f64 — the only
        // numeric type protobuf's Value carries. Lossless for the f32/u32
        // engine settings we transport (well within f64's exact-int range).
        serde_json::Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => Kind::StringValue(s),
        serde_json::Value::Array(a) => Kind::ListValue(prost_types::ListValue {
            values: a.into_iter().map(json_to_prost_value).collect(),
        }),
        serde_json::Value::Object(m) => Kind::StructValue(prost_types::Struct {
            fields: m
                .into_iter()
                .map(|(k, v)| (k, json_to_prost_value(v)))
                .collect(),
        }),
    };
    prost_types::Value { kind: Some(kind) }
}

/// Drive the simulation forward by stepping the active layout engine from the
/// registry (ADR-001). The engine — wgpu FA2 (`"fa2-brute"`) or the CPU spring
/// fallback (`"cpu-spring"`) — is chosen by `SimState::init_engine`; this loop
/// is engine-agnostic. If no engine has been initialized yet (or it self-halts)
/// the loop ticks idle without producing frames.
pub async fn run_sim_loop(state: Arc<SimState>, _tick_hz: f32) {
    let dt = 1.0 / _tick_hz.max(1.0);
    let period = Duration::from_secs_f32(dt);
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;

        // Take the active engine out of the Mutex for the duration of the
        // blocking step (so the lock doesn't sit across the join) and put it
        // back afterwards. There's exactly one tick task, so taking it here is
        // contention-free. If no engine is installed yet, skip this tick.
        let taken = state.active.lock().await.take();
        let mut active = match taken {
            Some(a) => a,
            None => continue,
        };
        let active_revision = state.graph_revision.load(Ordering::Acquire);
        let selection_generation = state.selection_generation.load(Ordering::Acquire);
        if active.graph_revision != active_revision
            || active.selection_generation != selection_generation
        {
            tracing::warn!(
                engine_revision = active.graph_revision,
                active_revision,
                engine_generation = active.selection_generation,
                selection_generation,
                "dropping stale engine after control-plane change"
            );
            continue;
        }
        if active.engine.is_halted() {
            // Engine converged: reinstall and idle (still answer Subscribe with
            // the last broadcast frame).
            *state.active.lock().await = Some(active);
            continue;
        }

        // Skip stepping when no subscribers are attached — GPU work is
        // pointless if nobody consumes the frames.
        if state.tx.receiver_count() == 0 {
            *state.active.lock().await = Some(active);
            continue;
        }

        // Step back to back for most of the tick and broadcast only the last
        // result: a step costs a few ms, so one step per tick left the GPU idle.
        let budget = period.mul_f32(0.8);
        let (output, active) = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let mut out = active.engine.step(&mut active.ctx);
            while started.elapsed() < budget && !active.engine.is_halted() {
                out = active.engine.step(&mut active.ctx);
            }
            (out, active)
        })
        .await
        .expect("engine step panicked");
        let new_positions = output.positions;
        // A LoadGraph can land while this step is in flight: the output then
        // belongs to the PREVIOUS graph. Committing it would poison
        // `state.positions` (length != 3*n of the new graph) and wedge every
        // future engine init. Drop the stale frame AND the stale engine —
        // load_graph cleared `active` deliberately; the next Subscribe
        // re-inits on the new graph.
        let active_revision = state.graph_revision.load(Ordering::Acquire);
        let selection_generation = state.selection_generation.load(Ordering::Acquire);
        let n_now = state.graph.read().await.n_nodes as usize;
        if active.graph_revision != active_revision
            || active.selection_generation != selection_generation
            || new_positions.len() != 3 * n_now
        {
            tracing::warn!(
                got = new_positions.len() / 3,
                expect = n_now,
                engine_revision = active.graph_revision,
                active_revision,
                engine_generation = active.selection_generation,
                selection_generation,
                "dropping stale engine step after control-plane change"
            );
            continue;
        }
        *state.active.lock().await = Some(active);

        // Commit + broadcast: encode the wire bytes first, then move the
        // positions into state instead of cloning them.
        let bytes = bytemuck::cast_slice::<f32, u8>(&new_positions).to_vec();
        let n_nodes = (new_positions.len() / 3) as u32;
        *state.positions.write().await = new_positions;
        let frame = {
            let mut f = state.frame.write().await;
            *f += 1;
            *f
        };
        let delta = PositionDelta {
            frame,
            n_nodes,
            positions: bytes,
            graph_revision: active_revision,
            selection_generation,
        };
        // ignore send errors; broadcast returns Err if no receivers — that's fine.
        let _ = state.tx.send(delta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_revision_validation_is_strict_for_versioned_clients() {
        assert!(validate_graph_revision(0, 17).is_ok());
        assert!(validate_graph_revision(17, 17).is_ok());
        let err = validate_graph_revision(17, 18).expect_err("mismatch must fail");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(err.message().contains("expects 17"));
        assert!(err.message().contains("has 18"));
    }

    /// REGRESSION (the bug the user hit): geometric engine settings must survive
    /// the full wire round-trip `serde_json::Value → prost Struct → Value` and
    /// still decode. A protobuf `Struct` flattens every number to f64, so before
    /// the `number_value_to_json` integer-coercion this failed with
    /// "decode geometric settings: invalid type: floating point `1.0`,
    /// expected u32" and the geometric Subscribe init never succeeded. This test
    /// exercises the EXACT path graph-api uses (json_to_struct on send,
    /// struct_to_json on receive) for both the CPU and GPU geometric engines —
    /// the coverage the direct-struct unit tests were missing.
    #[test]
    fn geometric_settings_survive_struct_roundtrip_and_decode() {
        use crate::engines::geometric::{ClassSource, GeometricSettings, MassSource};
        use crate::engines::{GeometricEngine, GeometricGpuEngine, LayoutEngine};

        // Settings with integer-typed fields populated (u32 + u64 + nested enum
        // u32s) — exactly what tripped the f64-only Struct.
        let settings = GeometricSettings {
            max_angle_pairs: 64,
            class_affinity_dim: 2,
            class_affinity: vec![1.0, -1.0, -1.0, 1.0],
            rng_seed: 42,
            class_source: ClassSource::Community { passes: 8 },
            mass_source: MassSource::PageRank {
                damping_milli: 850,
                iters: 40,
            },
            ..GeometricSettings::default()
        };

        // Send side (graph-api): Value → Struct (numbers collapse to f64).
        let value = serde_json::to_value(&settings).expect("serialize settings");
        let wire_struct = json_to_struct(value);
        // Receive side (graph-compute service.rs): Struct → Value.
        let decoded_value = struct_to_json(wire_struct);

        // Both engines must accept the round-tripped params (this is where the
        // original "invalid type: floating point `1.0`, expected u32" fired).
        GeometricEngine::new()
            .set_params(&decoded_value)
            .expect("CPU geometric must decode round-tripped settings");
        GeometricGpuEngine::new()
            .set_params(&decoded_value)
            .expect("GPU geometric must decode round-tripped settings");

        // And the integer values must survive intact.
        let back: GeometricSettings =
            serde_json::from_value(decoded_value).expect("re-decode settings");
        assert_eq!(back.max_angle_pairs, 64);
        assert_eq!(back.class_affinity_dim, 2);
        assert_eq!(back.rng_seed, 42);
        assert_eq!(back.class_source, ClassSource::Community { passes: 8 });
        assert_eq!(
            back.mass_source,
            MassSource::PageRank {
                damping_milli: 850,
                iters: 40
            }
        );
    }

    #[test]
    fn number_value_coercion_keeps_floats_and_ints() {
        // Whole values → integer JSON numbers (so u32/u64 decode); fractional →
        // float (so f32 fields keep precision).
        assert_eq!(number_value_to_json(1.0), serde_json::json!(1));
        assert!(number_value_to_json(1.0).is_u64());
        assert_eq!(number_value_to_json(0.0), serde_json::json!(0));
        assert!(number_value_to_json(1.5).as_f64().unwrap() == 1.5);
        assert!(number_value_to_json(-3.0).as_i64() == Some(-3));
    }

    /// The is_halted default on the trait is false.
    #[test]
    fn is_halted_defaults_to_false() {
        use crate::engines::LayoutEngine;
        let engine = crate::engines::CpuSpringEngine::new();
        assert!(!engine.is_halted());
    }

    /// is_halted after reset: the converge detector in engines that override
    /// it must return false after a fresh init.
    #[test]
    fn is_halted_returns_false_after_reset() {
        let mut d = crate::engines::converge::ConvergeDetector::default_for_nodes(2);
        // Run to halt.
        let small = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let mut halted = false;
        for _ in 0..600 {
            if d.update(&small, 2) {
                halted = true;
                break;
            }
        }
        // Halts after the 500-step grace plus 10 converge steps (defaults).
        assert!(halted);
        assert!(d.is_halted());
        // Reset.
        d.reset(2);
        assert!(!d.is_halted());
        assert_eq!(d.frame_count(), 0);
        assert_eq!(d.under_count(), 0);
    }

    #[test]
    fn test_proto_attrs_to_host() {
        // Valid case
        let valid = ProtoGraphAttributes {
            node_class: vec![1, 0, 0, 0],   // one u32
            node_coordination: vec![],      // empty is fine
            node_mass: vec![0, 0, 128, 63], // 1.0f32
            edge_len: vec![0, 0, 0, 64],    // 2.0f32
        };
        let host = proto_attrs_to_host(valid).expect("should succeed");
        assert_eq!(host.node_class, Some(vec![1]));
        assert_eq!(host.node_coordination, None);
        assert_eq!(host.node_mass, Some(vec![1.0]));
        assert_eq!(host.edge_len, Some(vec![2.0]));

        // Misaligned case
        let misaligned = ProtoGraphAttributes {
            node_class: vec![1, 0, 0], // 3 bytes, not multiple of 4
            ..Default::default()
        };
        let err = proto_attrs_to_host(misaligned).unwrap_err();
        assert_eq!(err.code(), Status::invalid_argument("").code());
        assert!(err.message().contains("misaligned"));
    }
}
