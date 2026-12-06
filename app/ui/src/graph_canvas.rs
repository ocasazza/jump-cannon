//! Graph view: data bootstrap + the wgpu canvas component.
//!
//! Second-generation renderer for the Dioxus shell — the Canvas2D
//! placeholder is gone. The actual pixels come from `crate::render`
//! (the wgpu pipeline port from `crates/graph-renderer`): same WGSL
//! shaders, same 6DoF camera, same in-process GPU force layout. This
//! module owns (a) the one-shot fetch that turns graph-api responses
//! into the renderer's buffer seed, and (b) the `<canvas>` element with
//! its interaction handlers (drag-rotate / wheel-zoom / click-pick).

use std::collections::HashMap;

use dioxus::events::{MouseEvent, WheelEvent};
use dioxus::html::geometry::WheelDelta;
use dioxus::prelude::*;

use crate::api;
use crate::render;

/// Everything the app needs, fetched once from graph-api.
#[derive(Clone, PartialEq)]
pub struct GraphData {
    /// Server topology identity. `None` is reserved for browser-owned graphs
    /// which graph-api and graph-compute cannot safely address.
    pub graph_revision: Option<u64>,
    pub n_nodes: u32,
    pub n_edges: u32,
    pub num_communities: u32,
    pub num_wcc: u32,
    /// Node ids, same order as the renderer's buffers.
    pub ids: Vec<String>,
    pub id_to_idx: HashMap<String, u32>,
    /// Seed buffers for `render::mount_canvas` (positions / edges /
    /// colors / sizes in renderer wire format).
    pub scene: render::Scene,
}

/// Fetch the full graph bundle and derive the GPU buffer seed. Any piece
/// failing fails the load (the caller retries — the server may still be
/// indexing the vault).
///
/// Mirrors the egui app's bootstrap (`app.rs::spawn_fetch_task` +
/// `try_promote_bootstrap_to_gpu`):
///   - the server's 2D positions are ignored — nodes seed on a hollow
///     sphere shell (radius 800 wu); the renderer's GPU force sim refines
///     that seed with its own size-aware seed mode (device-side multilevel
///     coarsening above 10k nodes), so there is no CPU-side warm-up to
///     block the main thread at scale;
///   - colors come from the community metric through the Tableau20
///     palette (egui default `ColorBy::Community`);
///   - sizes come from pagerank with the default 0.5 multiplier
///     (egui default `SizeBy::PageRank`, `size_mul = 0.5`).
pub async fn load() -> Result<GraphData, api::LoadError> {
    let init = api::init_load().await?;
    let (ids_res, edges_res, community_res, pagerank_res) = futures::join!(
        api::revisioned_ids_load(),
        api::revisioned_edges_load(),
        api::revisioned_metric("community"),
        api::revisioned_metric("pagerank"),
    );
    let ids_response = ids_res?;
    let edges_response = edges_res?;
    let ids = ids_response.value;
    let edges = edges_response.value;
    let revision = init.graph_revision;

    // Count checks cannot detect a same-cardinality graph swap. When the
    // server supports revisions, require every independently fetched buffer
    // to belong to the same topology before mounting it.
    for (name, got) in [
        ("ids", ids_response.revision),
        ("edges", edges_response.revision),
    ] {
        if revision != 0 && got != 0 && got != revision {
            return Err(format!(
                "inconsistent snapshot ({name} revision {got}, init revision {revision}) — \
                 server graph changed mid-load"
            )
            .into());
        }
    }

    let n = init.n_nodes as usize;
    // The fetches above aren't atomic: a server-side graph swap
    // (vault reload, /generate) between them hands us an edge list that
    // doesn't match `n`. Fail the attempt — the caller's retry loop picks
    // up the new snapshot consistently a moment later.
    if ids.len() != n || edges.iter().any(|&e| e as usize >= n) {
        return Err(format!(
            "inconsistent snapshot (n={n}, ids={}, max edge idx={:?}) — server graph changed mid-load",
            ids.len(),
            edges.iter().max()
        )
        .into());
    }
    let mut metrics: HashMap<String, Vec<f32>> = HashMap::new();
    for (name, res) in [("community", community_res), ("pagerank", pagerank_res)] {
        match res {
            Ok(r) if revision == 0 || r.revision == 0 || r.revision == revision => {
                metrics.insert(name.to_string(), r.value);
            }
            Ok(r) => {
                return Err(format!(
                    "inconsistent snapshot (metric {name} revision {}, init revision {revision}) — \
                     server graph changed mid-load",
                    r.revision
                )
                .into());
            }
            Err(e) => tracing::warn!("[graph] metric {name}: {e}"),
        }
    }

    // Seed on a hollow sphere shell (radius 800 wu). The GPU force sim's own
    // size-aware seed mode (selected by `GpuForceOptions::for_n_nodes` in the
    // renderer) refines it from there — above 10k nodes it runs a device-side
    // multilevel coarsening pass, so no CPU warm-up is needed and the main
    // thread never blocks. The sphere keeps the buffer from being degenerate
    // before the sim's first step.
    let positions = render::data::spawn_on_unit_sphere(n, 800.0);

    let colors = render::data::colors_from_metric("community", &metrics, n);
    let sizes = render::data::sizes_from_metric("pagerank", &metrics, n, 0.5);

    let id_to_idx = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.clone(), i as u32))
        .collect();

    Ok(GraphData {
        graph_revision: (revision != 0).then_some(revision),
        n_nodes: init.n_nodes,
        n_edges: init.n_edges,
        num_communities: init.num_communities,
        num_wcc: init.num_wcc,
        ids,
        id_to_idx,
        scene: render::Scene {
            positions,
            edges,
            colors,
            sizes,
            node_physics: None,
            edge_physics: None,
        },
    })
}

/// Live build-progress card for a source that graph-api is still indexing.
/// Pure presentation: the boot loop and the Importers tracker own the status
/// polling and hand the latest [`api::BuildStatus`] in. Rendered in the boot
/// skeleton, the Graph panel overlay, and the Progress panel so every waiting
/// surface shows the same source name, `m:ss` elapsed, stage, detail, and bar.
#[allow(non_snake_case)] // component-style presentation fn, called directly (not via rsx element)
pub fn BuildProgress(status: api::BuildStatus) -> Element {
    let elapsed = panel_kit_core::widgets::build_progress::fmt_elapsed(status.elapsed_ms);
    rsx! {
        div { class: "build-progress",
            div { class: "build-progress-head",
                span { class: "build-progress-source", "{status.source}" }
                span { class: "build-progress-elapsed", "{elapsed}" }
            }
            if let Some(stage) = &status.stage {
                div { class: "build-progress-stage", "{stage}" }
            }
            if let Some(detail) = &status.detail {
                div { class: "build-progress-detail", "{detail}" }
            }
            {panel_kit::widgets::build_progress::progress_bar(status.fraction)}
        }
    }
}

/// Convert an embedded world's materialized snapshot into `GraphData`,
/// mirroring the Generate panel's client-graph path (`graph_revision: None`,
/// default colors/sizes, union-find `num_wcc`, no Louvain). Node iteration
/// order is the snapshot's `BTreeMap` order, so the same snapshot always
/// mounts the same buffer layout. Positions come from the stored `x`/`y`
/// when any node carries them; otherwise the same deterministic sphere-shell
/// seed as `load()` (the GPU sim refines it).
pub(crate) fn graph_data_from_snapshot(snapshot: &graph_vcs::Snapshot) -> GraphData {
    let mut id_to_idx: HashMap<String, u32> = HashMap::with_capacity(snapshot.nodes.len());
    let mut ids: Vec<String> = Vec::with_capacity(snapshot.nodes.len());
    for id in snapshot.nodes.keys() {
        id_to_idx.insert(id.0.clone(), ids.len() as u32);
        ids.push(id.0.clone());
    }
    let n = ids.len();

    let mut edges: Vec<u32> = Vec::with_capacity(snapshot.edges.len() * 2);
    for edge in &snapshot.edges {
        // Mirror the Generate panel: edges whose endpoints are gone are
        // silently dropped (`DeleteNode` does not cascade).
        let (Some(&s), Some(&t)) = (
            id_to_idx.get(&edge.source),
            id_to_idx.get(&edge.target),
        ) else {
            continue;
        };
        edges.push(s);
        edges.push(t);
    }
    let n_edges = (edges.len() / 2) as u32;

    let has_stored_positions = snapshot
        .nodes
        .values()
        .any(|node| node.x != 0.0 || node.y != 0.0);
    let positions = if has_stored_positions {
        let mut positions = Vec::with_capacity(n * 3);
        for node in snapshot.nodes.values() {
            positions.push(node.x);
            positions.push(node.y);
            positions.push(0.0);
        }
        positions
    } else {
        render::data::spawn_on_unit_sphere(n, 800.0)
    };

    let metrics: HashMap<String, Vec<f32>> = HashMap::new();
    let colors = render::data::colors_from_metric("community", &metrics, n);
    let sizes = render::data::sizes_from_metric("pagerank", &metrics, n, 0.5);
    let num_wcc = crate::panels::generate::wcc_count(n, &edges);

    GraphData {
        graph_revision: None,
        n_nodes: n as u32,
        n_edges,
        num_communities: 0,
        num_wcc,
        ids,
        id_to_idx,
        scene: render::Scene {
            positions,
            edges,
            colors,
            sizes,
            node_physics: None,
            edge_physics: None,
        },
    }
}
/// Convert a [`vault_data::VaultGraph`] into [`GraphData`], mirroring
/// [`graph_data_from_snapshot`] for the github-import panel's browser-only
/// path. Node iteration order follows the `IndexMap`'s insertion order for
/// determinism; nodes carry no stored positions (x/y are 0.0), so we always
/// seed from the sphere shell (the GPU sim refines it).
pub(crate) fn graph_data_from_vault(graph: &vault_data::VaultGraph) -> GraphData {
    let mut id_to_idx: HashMap<String, u32> = HashMap::with_capacity(graph.nodes.len());
    let mut ids: Vec<String> = Vec::with_capacity(graph.nodes.len());
    for id in graph.nodes.keys() {
        id_to_idx.insert(id.clone(), ids.len() as u32);
        ids.push(id.clone());
    }
    let n = ids.len();

    let mut edges: Vec<u32> = Vec::with_capacity(graph.edges.len() * 2);
    for edge in &graph.edges {
        // Drop edges whose endpoints are gone (shouldn't happen for a
        // freshly-extracted graph, but mirrors the snapshot path).
        let (Some(&s), Some(&t)) = (id_to_idx.get(&edge.source), id_to_idx.get(&edge.target))
        else {
            continue;
        };
        edges.push(s);
        edges.push(t);
    }
    let n_edges = (edges.len() / 2) as u32;

    // No stored positions — seed from the sphere shell; the renderer's
    // size-aware GPU seed mode refines it (no CPU warm-up).
    let positions = render::data::spawn_on_unit_sphere(n, 800.0);

    let metrics: HashMap<String, Vec<f32>> = HashMap::new();
    let colors = render::data::colors_from_metric("community", &metrics, n);
    let sizes = render::data::sizes_from_metric("pagerank", &metrics, n, 0.5);
    let num_wcc = crate::panels::generate::wcc_count(n, &edges);

    GraphData {
        graph_revision: None,
        n_nodes: n as u32,
        n_edges,
        num_communities: 0,
        num_wcc,
        ids,
        id_to_idx,
        scene: render::Scene {
            positions,
            edges,
            colors,
            sizes,
            node_physics: None,
            edge_physics: None,
        },
    }
}

/// In-flight pointer drag (camera rotate). A press that never travels
/// more than the slop is a click — and clicks pick nodes.
#[derive(Clone, Copy, PartialEq)]
struct Drag {
    last_mx: f64,
    last_my: f64,
    moved: bool,
}

/// The canvas element + interaction handlers. Pixels come from the rAF
/// loop in `crate::render`; handlers only steer the camera and selection.
///
/// Input map (matching the egui app's semantics):
///   - mouse-drag rotates pitch + yaw (any button; sensitivity + curve
///     from workspace.rs)
///   - wheel zooms along the camera forward axis (distance-aware)
///   - click (no travel) picks the nearest node within tolerance and sets
///     the app `selected` signal
///   - plain mousemove updates hover (white rim / edge brighten)
///   - WASDQE pan is handled at the workspace root (see main.rs) and
///     gated on the pointer being over this canvas
#[component]
pub fn GraphCanvas(
    graph: Signal<Option<GraphData>>,
    selected: Signal<Option<String>>,
    building: Signal<Option<api::BuildStatus>>,
) -> Element {
    let mut drag = use_signal(|| Option::<Drag>::None);
    let render_status = render::RENDER_STATUS.read().clone();
    let render_state = render_status.as_attr();
    let node_count = graph.read().as_ref().map(|g| g.n_nodes).unwrap_or(0);

    // One owner for renderer initialization. This effect runs after the DOM
    // commit, reacts when the graph scene changes, and runs again when a
    // minimized Graph panel is restored. Keeping it here avoids racing a
    // graph-commit mount against the canvas onmounted hook.
    use_effect(move || {
        if let Some(g) = graph.read().as_ref() {
            render::mount_canvas(g.scene.clone());
        }
    });

    rsx! {
        div {
            class: "graph-wrap",
            "data-render-state": "{render_state}",
            canvas {
                id: render::CANVAS_ID,
                class: "graph-canvas",
                "data-node-count": "{node_count}",
                onmousedown: move |e: MouseEvent| {
                    let c = e.element_coordinates();
                    drag.set(Some(Drag { last_mx: c.x, last_my: c.y, moved: false }));
                },
                onmousemove: move |e: MouseEvent| {
                    render::set_pointer_over(true);
                    let c = e.element_coordinates();
                    // A drag is only live while a button is held — without
                    // this check a press whose release happened off-canvas
                    // leaves a stale drag that spins the camera on re-entry.
                    if drag.read().is_some() && e.held_buttons().is_empty() {
                        drag.set(None);
                    }
                    let cur = *drag.read();
                    if let Some(mut d) = cur {
                        let (dx, dy) = (c.x - d.last_mx, c.y - d.last_my);
                        if d.moved || dx.abs() + dy.abs() > 3.0 {
                            d.moved = true;
                            render::pointer_rotate(dx as f32, dy as f32);
                        }
                        d.last_mx = c.x;
                        d.last_my = c.y;
                        drag.set(Some(d));
                    } else {
                        // Hover pipeline (header hint + shader rim + focus
                        // dim) — throttle/hold policy lives there.
                        crate::anchored::hover_at(c.x as f32, c.y as f32);
                    }
                },
                onmouseup: move |e: MouseEvent| {
                    let was = *drag.read();
                    drag.set(None);
                    // A press that never travelled is a click. The anchored
                    // module owns the egui click semantics: node hit →
                    // sticky focus (and we mirror the hit into `selected`
                    // for the Inspector/Document panels, like the egui
                    // `selected_node_idx`); empty canvas → clear sticky
                    // focus, `selected` untouched.
                    if let Some(d) = was {
                        if !d.moved {
                            let c = e.element_coordinates();
                            let hit_id = crate::anchored::canvas_click(c.x as f32, c.y as f32)
                                .and_then(|i| {
                                    graph.read().as_ref().and_then(|g| g.ids.get(i as usize).cloned())
                                });
                            if hit_id.is_some() {
                                selected.set(hit_id);
                            }
                        }
                    }
                },
                onmouseenter: move |_| render::set_pointer_over(true),
                onmouseleave: move |_| {
                    drag.set(None);
                    render::set_pointer_over(false);
                    // Edge hover clears immediately; node hover holds for
                    // 250 ms (egui update_hover_focus's pointer-None arm).
                    crate::anchored::canvas_leave();
                },
                // RMB must stay available as a rotate button (egui app
                // rotates on RMB/MMB drag) — suppress the context menu.
                oncontextmenu: move |e| e.prevent_default(),
                onwheel: move |e: WheelEvent| {
                    e.prevent_default();
                    let dy = match e.delta() {
                        WheelDelta::Pixels(p) => p.y,
                        WheelDelta::Lines(l) => l.y * 40.0,
                        WheelDelta::Pages(p) => p.y * 400.0,
                    };
                    // Browser wheel-down is +y; egui zoom-in is positive.
                    render::wheel_zoom(-dy as f32);
                },
            }
            if render_status == render::RenderStatus::Initializing {
                div {
                    class: "graph-render-status initializing",
                    "data-testid": "graph-render-status",
                    "Preparing WebGPU renderer…"
                }
            }
            if let render::RenderStatus::Unavailable { title, detail } = render_status {
                div {
                    class: "graph-render-status unavailable",
                    role: "alert",
                    "data-testid": "graph-render-status",
                    h2 { "{title}" }
                    p { "{detail}" }
                }
            }
            if let Some(status) = building.read().clone() {
                div {
                    class: "graph-render-status building",
                    role: "status",
                    "data-testid": "graph-render-status",
                    {BuildProgress(status)}
                }
            }
        }
    }
}
