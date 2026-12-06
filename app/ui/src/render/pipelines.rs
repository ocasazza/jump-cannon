//! wgpu state for the graph layer, ported from
//! `crates/graph-renderer/src/graph_pipelines.rs` with the egui_wgpu
//! boundary removed.
//!
//! [`GraphPipelines`] owns (unchanged from the egui app):
//!   - node + edge render pipelines (same WGSL shaders, copied verbatim)
//!   - shared positions/colors/sizes/edges storage buffers
//!   - camera + effects uniforms
//!   - GpuForceLayout (compute) bound to the same positions buffer
//!   - the async positions GPU→CPU readback state machine
//!
//! [`RenderHost`] replaces eframe: it owns the wgpu Instance → Surface
//! (from the app's `<canvas>` via `SurfaceTarget::Canvas`) → device/queue →
//! surface configuration, and drives one frame per rAF tick:
//!   encoder → `compute_step` + `write_uniforms` (the old `prepare()`) →
//!   render pass (clear to the app background) → `draw()` (the old
//!   `paint()`) → submit → present.
//!
//! Depth: the original standalone Renderer carried a Depth32Float
//! attachment, but both pipelines always ran `depth_write_enabled = false`
//! — draw order (edges before nodes) was the only thing that mattered. The
//! egui_wgpu port therefore dropped the depth buffer entirely
//! (`depth_stencil: None`), and this port keeps that choice: identical
//! output, one less attachment to manage.
//!
//! `swap_physics_layout` / `run_static_solve` are ported from the egui
//! app's graph_pipelines.rs with one signature change: they take the
//! pre-built `Box<dyn DynPhysicsLayout>` / `&dyn DynStaticLayout` instead
//! of the egui-side `LayoutFactory` registry (which doesn't exist here —
//! the Layout panel owns engine construction).
#![allow(dead_code)] // preserved API surface from the egui port; not every entry point is wired into the Dioxus UI yet.

use crate::render::camera::{Camera, Projection};
use crate::render::region_map::{RegionMap, RegionMapConfig, RegionMode};
use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3, Vec4};
use graph_layouts::{
    BoxedPhysics, CsrInput, DynPhysicsLayout, DynStaticLayout, Edge as GlEdge, EdgePhysics,
    GpuForceLayout, GpuForceOptions, Graph as GlGraph, Node as GlNode, NodePhysics, Species,
};
use std::sync::{Arc, Mutex};
use std::cell::{Cell, RefCell};
use wgpu::util::DeviceExt;

/// State of the asynchronous `positions` -> `positions_staging` readback.
///
/// Mirrors the `EnergyReadback` machine in `graph-layouts/src/layout/algorithms/gpu_force.rs`.
/// Same re-entrancy contract: the `map_async` callback flips state ONLY
/// — no wgpu access from inside the callback (on WASM it can fire
/// synchronously inside an unrelated queue submit, and any wgpu re-entry
/// from there panics with "recursive use of an object").
///
/// The actual buffer read happens in `drain_positions_readback` at the
/// top of the next `compute_step`, when no other wgpu code is in flight.
#[derive(Debug, Default)]
enum PositionsReadbackState {
    /// No copy in flight; staging buffer is unmapped and idle.
    #[default]
    Idle,
    /// `copy_buffer_to_buffer` was recorded into the current frame's
    /// encoder. We have NOT yet issued `map_async` — that has to wait
    /// until the host submits this frame's encoder. On the next
    /// `compute_step` entry we issue `map_async` (the prior encoder is
    /// now submitted, so the buffer is no longer in use from wgpu's
    /// perspective).
    CopyScheduled,
    /// `map_async` issued; waiting for the driver/browser to fire our
    /// callback. On WASM the callback can fire synchronously inside the
    /// queue submit codepath — flipping state only is safe.
    Mapping,
    /// Callback fired. Ok = staging buffer is now mapped (drain must
    /// `get_mapped_range` + `unmap`); Err = map failed (no unmap needed).
    Done(Result<(), wgpu::BufferAsyncError>),
}

/// How many frames between scheduled positions readbacks. K=4 is ~66ms
/// of stale-mirror lag at 60fps — well under human click reaction time
/// (~250ms) and far cheaper than per-frame readback. The energy path uses
/// per-frame because energy is one f32 per node; positions is a vec4 per
/// node and crosses the GPU→CPU bus, so we throttle.
const POSITIONS_READBACK_PERIOD: u64 = 4;

#[derive(Clone, PartialEq)]
pub struct GraphData {
    pub positions: Vec<f32>, // [x0,y0,z0, ...] length = 3*n
    pub edges: Vec<u32>,     // [src,tgt, ...] length = 2*m
    pub colors: Vec<f32>,    // [r,g,b,a, ...] length = 4*n
    pub sizes: Vec<f32>,     // length = n
    /// Per-node physics, one entry per node; `None` or a mismatched length
    /// uses the engine default `1 + log2(degree)` for inertia and charge.
    pub node_physics: Option<Vec<NodePhysics>>,
    /// Per-edge physics, one entry per edge in `edges` order; `None` or a
    /// mismatched length uses weight 1 and rest length 1.
    pub edge_physics: Option<Vec<EdgePhysics>>,
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct CameraUniform {
    view_proj: [[f32; 4]; 4],
    view: [[f32; 4]; 4],
    cam_pos: [f32; 3],
    /// Vertical NDC-per-world-unit scale of the active projection
    /// (`Camera::proj_scale`): perspective `1/tan(fov/2)`, ortho
    /// `1/half_height`. Shaders convert world lengths → pixels with it.
    proj_scale: f32,
    screen: [f32; 2],
    _pad1: [f32; 2],
}

// Mirrors `EffectsUniform` in shaders/{node,edge}.wgsl byte-for-byte.
// Layout: 64 B base (offsets unchanged from v1) + 32 B camera-effects
// block + 16 B flags/hover tail = 112 bytes total. `edge_color` (vec4)
// sits at offset 32 → 16-byte aligned; every later block is 16-byte
// aligned too.
#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct EffectsUniform {
    /// Focal plane as VIEW-SPACE radial distance from the camera (v2 —
    /// v1 carried an absolute world Z here, which only coincided with
    /// view depth for origin-centered graphs viewed down −Z).
    focus_depth: f32,
    /// Full width of the sharp band in view-space units. Gated by
    /// FLAG_DOF (v1 used a 1e9 sentinel here — gone).
    focus_thickness: f32,
    cursor_radius_visual: f32,
    /// CoC scale: pixels of blur per unit of relative depth error
    /// (v1: `blur_strength`, a world-linear mapping that ignored
    /// perspective).
    aperture: f32,
    max_coc: f32,
    edge_alpha_mul: f32,
    edge_dist_min: f32,
    edge_dist_max: f32,
    edge_color: [f32; 4],
    edge_min_transparency: f32,
    /// Fat-line pixel width for the edge quad expansion (vertex shader).
    /// 1.0 ≈ "old LineList" thickness; default 1.5 reads better on dense
    /// graphs without overpowering the stacked-alpha effect.
    edge_width: f32,
    /// Asymptotic alpha floor at very long edges. The fade curve smooths
    /// from `edge_min_transparency` toward this value past `edge_dist_max`,
    /// then 1/(1+x)-tails toward (but never reaches) it.
    edge_fade_floor: f32,
    /// Post-process visual-intensity multiplier (applied to fragment
    /// alpha in node + edge shaders). 1.0 = neutral; 0 = invisible;
    /// >1 = brighter (alpha clamps to 1 in the blend stage).
    shader_intensity: f32,
    // --- camera effects block (offset 64) -------------------------------
    /// Depth cueing: contrast attenuates from fog_start → fog_end
    /// (view-space distances), scaled by fog_strength. Gated by FLAG_FOG.
    fog_start: f32,
    fog_end: f32,
    fog_strength: f32,
    /// Clipping slab near plane (view-space). Gated by FLAG_CLIP.
    clip_near: f32,
    /// Clipping slab far plane (view-space).
    clip_far: f32,
    /// Attribute-focus center in [0,1] — the focal band reads the
    /// per-node attribute buffer instead of view depth when FLAG_ATTR is
    /// set. Distance is scaled by `focus_depth` so band semantics match
    /// the depth-driven path.
    focus_attr_center: f32,
    /// Smooth overview/running LOD alpha multiplier in [0, 1].
    edge_lod_alpha: f32,
    /// Deterministic keep probability for overview LOD in [0, 1].
    edge_lod_keep: f32,
    // --- flags + hover tail (offset 96) ---------------------------------
    /// bit0 DoF · bit1 fog · bit2 clip slab · bit3 attribute focus ·
    /// bit4 orthographic · bit5 focus set active.
    flags: u32,
    /// Instance index of the node currently under the cursor, or
    /// `u32::MAX` if nothing is hovered.
    hovered_node: u32,
    /// Edge index of the edge under the cursor, or `u32::MAX`.
    hovered_edge: u32,
    /// Max target edges per hub at current zoom (0 = disabled).
    edge_hub_budget: f32,
}

/// `EffectsUniform.flags` bits. Keep in sync with the `FLAG_*` consts in
/// shaders/{node,edge}.wgsl.
pub(crate) const FLAG_DOF: u32 = 1;
pub(crate) const FLAG_FOG: u32 = 1 << 1;
pub(crate) const FLAG_CLIP: u32 = 1 << 2;
pub(crate) const FLAG_ATTR: u32 = 1 << 3;
pub(crate) const FLAG_ORTHO: u32 = 1 << 4;
pub(crate) const FLAG_FOCUS_ACTIVE: u32 = 1 << 5;

const EDGE_LOD_MIN_EDGES: u32 = 50_000;
const EDGE_LOD_ZOOM_NEAR: f32 = 0.25;
const EDGE_LOD_ZOOM_OVERVIEW: f32 = 0.70;
const ACTIVE_OVERVIEW_EDGE_BUDGET: f32 = 25_000.0;
const PAUSED_OVERVIEW_EDGE_BUDGET: f32 = 150_000.0;
const HUB_DEGREE_THRESHOLD: f32 = 64.0;
const HUB_MIN_KEEP_RATIO: f32 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EdgeLodParams {
    pub alpha: f32,
    pub keep: f32,
    pub hub_budget: f32,
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Compute smooth per-frame edge LOD and hub-fan budget from graph size,
/// camera zoom ratio (`1.0` = fit-to-bounds overview), and layout state.
pub(crate) fn compute_edge_lod(
    n_edges: u32,
    zoom_ratio: f32,
    layout_active: bool,
) -> EdgeLodParams {
    if n_edges < EDGE_LOD_MIN_EDGES {
        return EdgeLodParams {
            alpha: 1.0,
            keep: 1.0,
            hub_budget: 0.0,
        };
    }
    let t = smoothstep(EDGE_LOD_ZOOM_NEAR, EDGE_LOD_ZOOM_OVERVIEW, zoom_ratio);
    let edges_f = n_edges as f32;
    if layout_active {
        let keep_overview = (ACTIVE_OVERVIEW_EDGE_BUDGET / edges_f).clamp(0.05, 1.0);
        EdgeLodParams {
            alpha: 1.0 + (0.45 - 1.0) * t,
            keep: 1.0 + (keep_overview - 1.0) * t,
            hub_budget: if t > 0.01 { 256.0 + (24.0 - 256.0) * t } else { 0.0 },
        }
    } else {
        let keep_overview = (PAUSED_OVERVIEW_EDGE_BUDGET / edges_f).clamp(0.25, 1.0);
        EdgeLodParams {
            alpha: 1.0,
            keep: 1.0 + (keep_overview - 1.0) * t,
            hub_budget: if t > 0.01 { 512.0 + (64.0 - 512.0) * t } else { 0.0 },
        }
    }
}

/// Per-node undirected degree counts for hub-fan thinning/fading.
pub(crate) fn compute_node_degrees(n_nodes: usize, edges: &[u32]) -> Vec<u32> {
    let mut degrees = vec![0u32; n_nodes.max(1)];
    for chunk in edges.chunks_exact(2) {
        if let Some(d) = degrees.get_mut(chunk[0] as usize) {
            *d = d.saturating_add(1);
        }
        if let Some(d) = degrees.get_mut(chunk[1] as usize) {
            *d = d.saturating_add(1);
        }
    }
    degrees
}

/// Mirror of `edge.wgsl` hub-fan keep probability and alpha fade for tests.
#[cfg(test)]
pub(crate) fn hub_fan_factors(max_deg: u32, hub_budget: f32) -> (f32, f32) {
    let deg = max_deg as f32;
    if deg <= HUB_DEGREE_THRESHOLD {
        return (1.0, 1.0);
    }
    let fade = 1.0 / (deg / HUB_DEGREE_THRESHOLD).sqrt();
    let keep = if hub_budget > 0.0 {
        (hub_budget / deg).clamp(HUB_MIN_KEEP_RATIO, 1.0)
    } else {
        1.0
    };
    (fade, keep)
}

fn compute_bounds(positions_cpu: &[f32]) -> Option<(Vec3, Vec3)> {
    if positions_cpu.is_empty() {
        return None;
    }
    let mut mn = Vec3::splat(f32::INFINITY);
    let mut mx = Vec3::splat(f32::NEG_INFINITY);
    for chunk in positions_cpu.chunks_exact(3) {
        let p = Vec3::new(chunk[0], chunk[1], chunk[2]);
        mn = mn.min(p);
        mx = mx.max(p);
    }
    if mn.is_finite() && mx.is_finite() {
        Some((mn, mx))
    } else {
        None
    }
}

const EDGE_CULL_WORKGROUP_SIZE: u32 = 64;
const EDGE_CULL_MAX_WG_X: u32 = 65_535;
const EDGE_MIN_PX: f32 = 0.5;

/// WebGPU `draw_indirect` argument buffer layout (16 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(crate) struct DrawIndirectArgs {
    pub vertex_count: u32,
    pub instance_count: u32,
    pub first_vertex: u32,
    pub first_instance: u32,
}

impl DrawIndirectArgs {
    pub(crate) const fn empty_quads() -> Self {
        Self {
            vertex_count: 4,
            instance_count: 0,
            first_vertex: 0,
            first_instance: 0,
        }
    }
}

/// Uniform parameters for `edge_cull.wgsl` (16 bytes, 16-byte aligned).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub(crate) struct EdgeCullParams {
    pub n_edges: u32,
    pub min_px: f32,
    pub _pad: [u32; 2],
}

/// Total 64-thread workgroups required to cover `n_edges`.
pub(crate) fn edge_cull_workgroups(n_edges: u32) -> u32 {
    n_edges.div_ceil(EDGE_CULL_WORKGROUP_SIZE)
}

/// 2D dispatch dimensions clamped to WebGPU's 65535 workgroups-per-dimension limit.
pub(crate) fn edge_cull_dispatch_dims(n_edges: u32) -> (u32, u32) {
    let total = edge_cull_workgroups(n_edges);
    if total <= EDGE_CULL_MAX_WG_X {
        (total, 1)
    } else {
        (EDGE_CULL_MAX_WG_X, total.div_ceil(EDGE_CULL_MAX_WG_X))
    }
}

impl Default for EffectsUniform {
    fn default() -> Self {
        Self {
            focus_depth: 800.0,
            focus_thickness: 50.0,
            cursor_radius_visual: 0.0,
            aperture: 0.05,
            max_coc: 60.0,
            // Cosmograph-style edge defaults: thin alpha lines that stack
            // on a near-black background. linkColor #3a4880 → linear-ish
            // (0.227, 0.282, 0.502, 1.0); alpha-mul 0.6 mimics the demo's
            // density. distance range 10..400 with min-transparency 0.6
            // means long edges hold ~40% visibility, never disappearing.
            edge_alpha_mul: 0.6,
            // 50..1600 tracks the 800-unit spawn shell — see the egui
            // app's ui::state::default_edge_dist_{min,max}.
            edge_dist_min: 50.0,
            edge_dist_max: 1600.0,
            edge_color: [0.227, 0.282, 0.502, 1.0],
            edge_min_transparency: 0.6,
            edge_width: 1.5,
            edge_fade_floor: 0.02,
            shader_intensity: 1.0,
            fog_start: 1500.0,
            fog_end: 6000.0,
            fog_strength: 0.7,
            clip_near: 1.0,
            clip_far: 50_000.0,
            focus_attr_center: 0.5,
            edge_lod_alpha: 1.0,
            edge_lod_keep: 1.0,
            flags: 0,
            hovered_node: u32::MAX,
            hovered_edge: u32::MAX,
            edge_hub_budget: 0.0,
        }
    }
}

/// All wgpu state for the graph layer minus the surface ([`RenderHost`]
/// owns that, where eframe used to).
pub struct GraphPipelines {
    pub camera: Camera,

    color_format: wgpu::TextureFormat,
    node_pipeline: wgpu::RenderPipeline,
    edge_pipeline: wgpu::RenderPipeline,
    edge_cull_pipeline: wgpu::ComputePipeline,
    node_bgl: wgpu::BindGroupLayout,
    edge_bgl: wgpu::BindGroupLayout,
    edge_cull_bgl: wgpu::BindGroupLayout,

    /// Lazily populated once the fetch task hands us bootstrap data.
    buffers: Option<Buffers>,

    /// Per-frame screen size (logical px), written into the camera uniform
    /// on each frame's prepare step. Logical (CSS) pixels, matching the
    /// egui app where this carried the paint rect in points — node radii
    /// and edge widths stay device-pixel-ratio independent.
    screen_px: [f32; 2],

    /// CPU mirror of the effects so partial setters don't clobber.
    effects: EffectsUniform,

    /// Play/pause gate for the physics layout. `compute_step` keeps the
    /// readback machinery alive while paused so picking stays accurate;
    /// only the `step_with_encoder` dispatch is skipped. (Addition over
    /// the egui port, which paused via dt/settings instead.)
    sim_running: bool,

    /// GMap-style cluster region underlay. Built in `new`; its compute
    /// bind group is wired to the shared buffers in `load`.
    region: Option<RegionMap>,
}

struct Buffers {
    positions: wgpu::Buffer,
    colors: wgpu::Buffer,
    sizes: wgpu::Buffer,
    #[allow(dead_code)]
    edges: wgpu::Buffer,
    #[allow(dead_code)]
    node_degrees: wgpu::Buffer,
    /// Per-edge RGBA buffer (length n_edges*4 floats). Sampled in
    /// `edge.wgsl` and multiplied into the final fragment color.
    /// All-1.0 when no per-edge tinting so the uniform `edge_color`
    /// rules unchanged.
    edge_colors: wgpu::Buffer,
    /// Per-node shape primitive id (u32 each). 0 = circle (default),
    /// 1 = square, 2 = triangle, 3 = diamond, 4 = hexagon. Indexes
    /// the switch in `node.wgsl::fs_main`.
    shape_ids: wgpu::Buffer,
    /// Per-node cluster id (u32 each) for the region-map underlay.
    /// All-zero by default so a freshly-loaded graph reads as one region.
    cluster_ids: wgpu::Buffer,
    n_nodes: u32,
    n_edges: u32,
    camera_uniform: wgpu::Buffer,
    effects_uniform: wgpu::Buffer,
    /// Per-node alpha multiplier driven by Focus mode. 1.0 = full / not
    /// focused. <1.0 = dim. Coexists with `colors_base`/`set_selected`
    /// (the query path); they multiply on the GPU since this lives in a
    /// separate storage buffer.
    #[allow(dead_code)]
    dim_alpha: wgpu::Buffer,
    /// Per-node attribute-focus values in [0,1] (binding 7, node shader).
    #[allow(dead_code)]
    focus_attr: wgpu::Buffer,
    #[allow(dead_code)]
    visible_edges: wgpu::Buffer,
    edge_indirect_buf: wgpu::Buffer,
    #[allow(dead_code)]
    edge_cull_params: wgpu::Buffer,
    node_bind_group: wgpu::BindGroup,
    edge_bind_group: wgpu::BindGroup,
    edge_cull_bind_group: wgpu::BindGroup,
    selected_emphasis_idx: Option<u32>,
    layout: Option<Box<dyn DynPhysicsLayout>>,
    /// CPU mirrors. positions/sizes used for raycast + fit; colors_base
    /// is the per-node base RGBA so set_selected can multiply alpha
    /// without losing the underlying tint.
    positions_cpu: Vec<f32>,
    sizes_cpu: Vec<f32>,
    colors_base: Vec<f32>,
    sizes_base: Vec<f32>,
    edges_cpu: Vec<u32>,
    /// Per-node particle species for the amphiphile engine (empty = all
    /// solvent). Fed into `CsrInput.species` on every layout (re)init, and
    /// live-updated on a running amphiphile layout by `set_species`. Carried
    /// across host rebuilds via `render::Ctl` like positions/selection.
    species_cpu: Vec<Species>,
    /// Physics carried through the `set_positions` / `swap_physics_layout`
    /// re-inits so a re-seeded sim keeps the values it was running with.
    node_physics_cpu: Option<Vec<NodePhysics>>,
    edge_physics_cpu: Option<Vec<EdgePhysics>>,

    /// MAP_READ | COPY_DST staging buffer for the async GPU→CPU
    /// positions readback. Sized `n_nodes * 16` bytes (vec4 stride to
    /// match the layout-side `array<vec3<f32>>` storage buffer).
    positions_staging: wgpu::Buffer,
    /// Async readback state machine. Shared with the `map_async`
    /// callback via `Arc<Mutex<>>`; the callback only flips state.
    positions_readback: Arc<Mutex<PositionsReadbackState>>,
    /// Monotonic frame counter for cadence throttling (K-frame period).
    /// Bumped at the top of every `compute_step`.
    positions_frame_idx: u64,
    /// Frame index of the last scheduled positions copy. We only record
    /// a fresh `copy_buffer_to_buffer` when
    /// `positions_frame_idx - last_positions_copy_frame >= POSITIONS_READBACK_PERIOD`.
    last_positions_copy_frame: u64,
    /// GPU positions may have changed since the last staging copy.
    positions_dirty: bool,
    cached_bounds: Option<(Vec3, Vec3)>,
    /// One-shot: the load-time fit framed the CPU-side seed, but a physics
    /// layout (re)seeds the shared positions buffer at its own world scale
    /// during init. Refit once the first post-load readback lands so the
    /// boot framing reflects the extent actually on the GPU.
    pending_refit: bool,
    /// Monotonic version bumped on every positions write. Readers that walk
    /// `positions_cpu` (bounds, centroid) cache and skip when unchanged.
    positions_version: Cell<u64>,
    /// Cached centroid from the last `positions_version`.
    cached_centroid: RefCell<Option<Vec3>>,
}

impl Buffers {
    fn bump_positions_version(&self) {
        self.positions_version
            .set(self.positions_version.get().wrapping_add(1));
        *self.cached_centroid.borrow_mut() = None;
    }
}

impl GraphPipelines {
    /// Build pipelines against the host-supplied device + surface format.
    /// Buffers are deferred until `load()`.
    pub fn new(device: &wgpu::Device, color_format: wgpu::TextureFormat) -> Self {
        let node_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("node bgl"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
                uniform_entry(1, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
                ro_storage_entry(2, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(3, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(4, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(5, wgpu::ShaderStages::VERTEX),
                // Per-node shape primitive id (u32). Vertex stage reads
                // it and forwards as `@interpolate(flat) shape_id` to the
                // fragment SDF switch.
                ro_storage_entry(6, wgpu::ShaderStages::VERTEX),
                // Per-node attribute-focus value [0,1] — read by the node
                // vertex stage when FLAG_ATTR is set (defocus-as-data).
                ro_storage_entry(7, wgpu::ShaderStages::VERTEX),
            ],
        });
        let edge_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("edge bgl"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
                uniform_entry(1, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
                ro_storage_entry(2, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(3, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(4, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(5, wgpu::ShaderStages::VERTEX),
                ro_storage_entry(6, wgpu::ShaderStages::VERTEX),
                // Compacted visible-edge index list written by edge_cull.wgsl.
                ro_storage_entry(7, wgpu::ShaderStages::VERTEX),
            ],
        });
        let edge_cull_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("edge cull bgl"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::COMPUTE),
                uniform_entry(1, wgpu::ShaderStages::COMPUTE),
                uniform_entry(2, wgpu::ShaderStages::COMPUTE),
                ro_storage_entry(3, wgpu::ShaderStages::COMPUTE),
                ro_storage_entry(4, wgpu::ShaderStages::COMPUTE),
                ro_storage_entry(5, wgpu::ShaderStages::COMPUTE),
                ro_storage_entry(6, wgpu::ShaderStages::COMPUTE),
                ro_storage_entry(7, wgpu::ShaderStages::COMPUTE),
                rw_storage_entry(8, wgpu::ShaderStages::COMPUTE),
                rw_storage_entry(9, wgpu::ShaderStages::COMPUTE),
            ],
        });

        let node_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("node.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/node.wgsl").into()),
        });
        let edge_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("edge.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/edge.wgsl").into()),
        });
        let edge_cull_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("edge_cull.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/edge_cull.wgsl").into()),
        });

        let node_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("node pipeline layout"),
            bind_group_layouts: &[&node_bgl],
            push_constant_ranges: &[],
        });
        let edge_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("edge pipeline layout"),
            bind_group_layouts: &[&edge_bgl],
            push_constant_ranges: &[],
        });
        let edge_cull_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("edge cull pipeline layout"),
            bind_group_layouts: &[&edge_cull_bgl],
            push_constant_ranges: &[],
        });
        let edge_cull_pipeline =
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("edge cull pipeline"),
                layout: Some(&edge_cull_pl),
                module: &edge_cull_shader,
                entry_point: Some("cs_main"),
                compilation_options: Default::default(),
                cache: None,
            });

        // No depth attachment (see module docs) — drop the depth state.
        let node_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("node pipeline"),
            layout: Some(&node_pl),
            vertex: wgpu::VertexState {
                module: &node_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &node_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: color_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let edge_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("edge pipeline"),
            layout: Some(&edge_pl),
            vertex: wgpu::VertexState {
                module: &edge_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &edge_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: color_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        Self {
            camera: Camera::new(1.0),
            color_format,
            node_pipeline,
            edge_pipeline,
            edge_cull_pipeline,
            node_bgl,
            edge_bgl,
            edge_cull_bgl,
            buffers: None,
            screen_px: [1.0, 1.0],
            effects: EffectsUniform::default(),
            sim_running: true,
            region: Some(RegionMap::new(device, color_format)),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.buffers.is_some()
    }

    pub fn n_nodes(&self) -> u32 {
        self.buffers.as_ref().map(|b| b.n_nodes).unwrap_or(0)
    }
    pub fn n_edges(&self) -> u32 {
        self.buffers.as_ref().map(|b| b.n_edges).unwrap_or(0)
    }

    /// Upload buffers + initialise the compute layout. Call once the
    /// fetch task delivers the bootstrap graph.
    pub fn load(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        graph: GraphData,
    ) -> Result<(), String> {
        let _ = self.color_format; // (kept for future re-creation paths)

        let n_nodes = (graph.positions.len() / 3) as u32;
        let n_edges = (graph.edges.len() / 2) as u32;

        // positions: vec4-padded so WGSL `array<vec3<f32>>` (16-byte stride)
        // sees what we expect.
        let mut positions_padded: Vec<f32> = Vec::with_capacity(n_nodes as usize * 4);
        for i in 0..n_nodes as usize {
            positions_padded.extend_from_slice(&[
                graph.positions[i * 3],
                graph.positions[i * 3 + 1],
                graph.positions[i * 3 + 2],
                0.0,
            ]);
        }
        if positions_padded.is_empty() {
            positions_padded.extend_from_slice(&[0.0; 4]);
        }
        let positions = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("positions_storage"),
            contents: bytemuck::cast_slice(&positions_padded),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });

        let mut colors = graph.colors.clone();
        if colors.is_empty() {
            colors.extend_from_slice(&[0.0; 4]);
        }
        let colors_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("colors_storage"),
            contents: bytemuck::cast_slice(&colors),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let mut sizes = graph.sizes.clone();
        if sizes.is_empty() {
            sizes.push(0.0);
        }
        let sizes_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("sizes_storage"),
            contents: bytemuck::cast_slice(&sizes),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let mut edges_packed: Vec<u32> = graph.edges.clone();
        if edges_packed.is_empty() {
            edges_packed.extend_from_slice(&[0, 0]);
        }
        let edges_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("edges_storage"),
            contents: bytemuck::cast_slice(&edges_packed),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let node_degrees_cpu = compute_node_degrees(n_nodes as usize, &graph.edges);
        let node_degrees_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("node_degrees_storage"),
            contents: bytemuck::cast_slice(&node_degrees_cpu),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        // Per-edge color buffer. Default = the uniform `edge_color` so
        // every edge renders correctly until a style update pushes
        // community-tinted values.
        let init_rgba = self.effects.edge_color;
        let mut edge_colors_init: Vec<f32> = Vec::with_capacity((n_edges.max(1) as usize) * 4);
        for _ in 0..n_edges.max(1) {
            edge_colors_init.extend_from_slice(&init_rgba);
        }
        let edge_colors_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("edge_colors_storage"),
            contents: bytemuck::cast_slice(&edge_colors_init),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let cam_uniform_init = CameraUniform {
            view_proj: self.camera.view_proj(),
            view: self.camera.view(),
            cam_pos: self.camera.position.to_array(),
            proj_scale: self.camera.proj_scale(),
            screen: self.screen_px,
            _pad1: [0.0, 0.0],
        };
        let camera_uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("camera uniform"),
            contents: bytemuck::bytes_of(&cam_uniform_init),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let effects_uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("effects uniform"),
            contents: bytemuck::bytes_of(&self.effects),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        // Per-node focus dim factor — initialised to all-1.0 so the
        // default state is "no focus, full alpha everywhere".
        let dim_init: Vec<f32> = vec![1.0_f32; n_nodes.max(1) as usize];
        let dim_alpha_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("dim_alpha_storage"),
            contents: bytemuck::cast_slice(&dim_init),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        // Per-node shape primitive id. Default: all-zero (circle), so
        // the initial render matches the historical disc-only look.
        let shape_ids_init: Vec<u32> = vec![0_u32; n_nodes.max(1) as usize];
        let shape_ids_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shape_ids_storage"),
            contents: bytemuck::cast_slice(&shape_ids_init),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
        // Per-node attribute-focus value in [0,1] — binding 7, node
        // shader only. All-zero = "at the band edge" when FLAG_ATTR is
        // off the buffer is never read.
        let attr_init: Vec<f32> = vec![0.0_f32; n_nodes.max(1) as usize];
        let focus_attr_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("focus_attr_storage"),
            contents: bytemuck::cast_slice(&attr_init),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });


        // Per-node cluster id. Default: a single level of all-zero ids (one
        // region) so the region-map underlay reads as a single region until
        // a clustering pass pushes real ids through `update_cluster_levels`.
        let cluster_ids_init: Vec<u32> = vec![0_u32; n_nodes.max(1) as usize];
        let cluster_ids_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cluster_ids_storage"),
            contents: bytemuck::cast_slice(&cluster_ids_init),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let visible_edges_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("visible_edges_storage"),
            size: (n_edges.max(1) as u64) * std::mem::size_of::<u32>() as u64,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let edge_indirect_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("edge_draw_indirect"),
            contents: bytemuck::bytes_of(&DrawIndirectArgs::empty_quads()),
            usage: wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST,
        });
        let edge_cull_params_init = EdgeCullParams {
            n_edges,
            min_px: EDGE_MIN_PX,
            _pad: [0; 2],
        };
        let edge_cull_params_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("edge_cull_params"),
            contents: bytemuck::bytes_of(&edge_cull_params_init),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let node_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("node bg"),
            layout: &self.node_bgl,
            entries: &[
                bg_entry(0, &camera_uniform),
                bg_entry(1, &effects_uniform),
                bg_entry(2, &positions),
                bg_entry(3, &colors_buf),
                bg_entry(4, &sizes_buf),
                bg_entry(5, &dim_alpha_buf),
                bg_entry(6, &shape_ids_buf),
                bg_entry(7, &focus_attr_buf),
            ],
        });
        let edge_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("edge bg"),
            layout: &self.edge_bgl,
            entries: &[
                bg_entry(0, &camera_uniform),
                bg_entry(1, &effects_uniform),
                bg_entry(2, &positions),
                bg_entry(3, &edges_buf),
                bg_entry(4, &dim_alpha_buf),
                bg_entry(5, &edge_colors_buf),
                bg_entry(6, &node_degrees_buf),
                bg_entry(7, &visible_edges_buf),
            ],
        });
        let edge_cull_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("edge cull bg"),
            layout: &self.edge_cull_bgl,
            entries: &[
                bg_entry(0, &camera_uniform),
                bg_entry(1, &effects_uniform),
                bg_entry(2, &edge_cull_params_buf),
                bg_entry(3, &positions),
                bg_entry(4, &edges_buf),
                bg_entry(5, &dim_alpha_buf),
                bg_entry(6, &edge_colors_buf),
                bg_entry(7, &node_degrees_buf),
                bg_entry(8, &visible_edges_buf),
                bg_entry(9, &edge_indirect_buf),
            ],
        });

        // Initialise the GPU force layout against the same positions buffer,
        // via the index-based CSR ingest path so no `graph_layouts::Graph` is
        // materialised. `for_n_nodes` selects the engine's size-aware seed
        // mode (device-side multilevel coarsening above 10k nodes); the sphere
        // seed carried in `graph.positions` reaches the layout through
        // `CsrInput.positions`.
        let node_physics = graph.node_physics.filter(|p| p.len() == n_nodes as usize);
        let edge_physics = graph.edge_physics.filter(|p| p.len() == graph.edges.len() / 2);
        let layout: Option<Box<dyn DynPhysicsLayout>> = {
            let mut boxed: Box<dyn DynPhysicsLayout> = Box::new(BoxedPhysics::new(
                GpuForceLayout::new(GpuForceOptions::for_n_nodes(n_nodes as usize)),
            ));
            match init_physics_layout(
                device,
                queue,
                &mut *boxed,
                &positions,
                &graph.positions,
                &graph.edges,
                &[],
                node_physics.as_deref(),
                edge_physics.as_deref(),
            ) {
                Ok(()) => Some(boxed),
                Err(e) => {
                    tracing::warn!("[render] init_layout failed: {e}");
                    None
                }
            }
        };

        // Async positions readback staging buffer. Size matches the
        // vec4-padded `positions` storage buffer (16B per node). At least
        // 16B even for the empty-graph degenerate case so wgpu doesn't
        // reject a zero-sized buffer.
        let positions_staging_size = (n_nodes.max(1) as u64) * 16;
        let positions_staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("positions_staging"),
            size: positions_staging_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let colors_base = graph.colors.clone();
        let sizes_base = graph.sizes.clone();
        let cached_bounds = compute_bounds(&graph.positions);
        self.buffers = Some(Buffers {
            positions,
            colors: colors_buf,
            sizes: sizes_buf,
            edges: edges_buf,
            node_degrees: node_degrees_buf,
            edge_colors: edge_colors_buf,
            shape_ids: shape_ids_buf,
            cluster_ids: cluster_ids_buf,
            n_nodes,
            n_edges,
            camera_uniform,
            effects_uniform,
            dim_alpha: dim_alpha_buf,
            focus_attr: focus_attr_buf,
            visible_edges: visible_edges_buf,
            edge_indirect_buf,
            edge_cull_params: edge_cull_params_buf,
            node_bind_group,
            edge_bind_group,
            edge_cull_bind_group,
            selected_emphasis_idx: None,
            layout,
            positions_cpu: graph.positions,
            sizes_cpu: graph.sizes,
            colors_base,
            sizes_base,
            edges_cpu: graph.edges,
            species_cpu: Vec::new(),
            node_physics_cpu: node_physics,
            edge_physics_cpu: edge_physics,
            positions_staging,
            positions_readback: Arc::new(Mutex::new(PositionsReadbackState::Idle)),
            positions_frame_idx: 0,
            last_positions_copy_frame: 0,
            positions_dirty: true,
            cached_bounds,
            pending_refit: true,
            positions_version: Cell::new(1),
            cached_centroid: RefCell::new(None),
        });

        // Wire the region-map compute bind group to the freshly-created
        // shared buffers now that they live in `self.buffers`.
        if let Some(region) = self.region.as_mut() {
            if let Some(b) = self.buffers.as_ref() {
                region.bind(
                    device,
                    queue,
                    &b.positions,
                    &b.camera_uniform,
                    &b.cluster_ids,
                    n_nodes,
                );
            }
        }

        // Auto-fit the camera to the loaded graph so the bootstrap frame
        // shows something visible.
        self.fit_to_loaded_bounds();

        Ok(())
    }

    fn fit_to_loaded_bounds(&mut self) {
        let Some(b) = &self.buffers else { return };
        if b.positions_cpu.is_empty() {
            return;
        }
        let mut mn = Vec3::splat(f32::INFINITY);
        let mut mx = Vec3::splat(f32::NEG_INFINITY);
        for chunk in b.positions_cpu.chunks_exact(3) {
            let p = Vec3::new(chunk[0], chunk[1], chunk[2]);
            mn = mn.min(p);
            mx = mx.max(p);
        }
        if mn.is_finite() && mx.is_finite() {
            self.camera.fit_to_bounds(mn, mx);
        }
    }

    /// Pause/resume the physics layout. Resume also wakes a halted sim
    /// so the cooling schedule restarts.
    pub fn set_sim_running(&mut self, running: bool) {
        if running && !self.sim_running {
            self.wake_physics_layout();
        }
        self.sim_running = running;
    }

    pub fn sim_running(&self) -> bool {
        self.sim_running
    }

    /// The old `egui_wgpu::CallbackTrait::prepare` body, now called from
    /// `RenderHost::frame`.
    /// Records compute dispatch into the supplied encoder. Also drives
    /// the async GPU→CPU positions readback so `positions_cpu` (used by
    /// raycast picking and `bounds()`) tracks the live sim state instead
    /// of stale boot-time positions.
    pub fn compute_step(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let sim_running = self.sim_running;
        let Some(b) = &mut self.buffers else { return };

        // Drive any pending native callbacks. On WASM the browser drives
        // `map_async` via the event loop; on native we have to poll.
        #[cfg(not(target_arch = "wasm32"))]
        {
            device.poll(wgpu::Maintain::Poll);
        }

        // Order matters here, mirroring the energy-readback path in
        // gpu_force.rs::step_with_encoder:
        //   1. drain any completed map (Done -> Idle, copy bytes into
        //      positions_cpu)
        //   2. if previous frame parked us at CopyScheduled, the host has
        //      since submitted that encoder, so it's safe to issue
        //      map_async now
        //   3. run the compute layout
        //   4. if state is Idle and the throttle period elapsed, record
        //      a fresh copy + park at CopyScheduled
        let readback_arrived = Self::drain_positions_readback_inner(b);

        // One-shot boot refit: a physics layout (re)seeds the positions
        // buffer at its own world scale during init, so the load-time fit
        // framed the pre-seed CPU extent (the ±800 sphere while the 1.24M
        // lattice actually spans ~±50k). The first completed readback
        // carries the real extent — frame it before the user sees a
        // mis-scaled, all-offscreen view.
        if readback_arrived && b.pending_refit {
            b.pending_refit = false;
            let (mut mn, mut mx) = (
                Vec3::splat(f32::INFINITY),
                Vec3::splat(f32::NEG_INFINITY),
            );
            for chunk in b.positions_cpu.chunks_exact(3) {
                let p = Vec3::new(chunk[0], chunk[1], chunk[2]);
                mn = mn.min(p);
                mx = mx.max(p);
            }
            if mn.is_finite() && mx.is_finite() {
                self.camera.fit_to_bounds(mn, mx);
            }
        }

        let was_copy_scheduled = matches!(
            b.positions_readback.lock().ok().as_deref(),
            Some(PositionsReadbackState::CopyScheduled)
        );
        if was_copy_scheduled {
            Self::issue_positions_map_inner(b);
        }

        if sim_running {
            if let Some(l) = b.layout.as_mut() {
                b.positions_dirty |= !l.is_halted();
                l.step_with_encoder(device, queue, encoder, &b.positions);
            }
        }

        // Throttle: only schedule a fresh readback once every
        // POSITIONS_READBACK_PERIOD frames. Skip when a readback is
        // already in flight (Mapping / CopyScheduled / Done) — re-mapping
        // an already-mapped buffer panics in wgpu.
        b.positions_frame_idx = b.positions_frame_idx.wrapping_add(1);
        let elapsed = b
            .positions_frame_idx
            .wrapping_sub(b.last_positions_copy_frame);
        if b.positions_dirty && elapsed >= POSITIONS_READBACK_PERIOD {
            let readback_idle = b
                .positions_readback
                .lock()
                .map(|g| matches!(*g, PositionsReadbackState::Idle))
                .unwrap_or(false);
            if readback_idle {
                Self::schedule_positions_copy_inner(b, encoder);
                b.positions_dirty = false;
                b.last_positions_copy_frame = b.positions_frame_idx;
            }
        }
        let region_framing = self.bounds().map(|(mn, mx)| {
            let center = (mn + mx) * 0.5;
            let radius = ((mx - mn) * 0.5).length();
            let d = (self.camera.position - center).length();
            (d, self.camera.fit_distance(radius))
        });
        // Record the region-map compute passes (clear -> seed -> jump-
        // flood -> prune) into the same encoder. The seed pass reads the
        // positions the sim just wrote. No-op when the region mode is Off
        // or before the graph is loaded. The level is resolved and stored
        // once here so `region_current_level` reflects this frame.
        if let Some(region) = self.region.as_mut() {
            region.update_level(queue, region_framing);
            region.encode(encoder);
        }
    }

    /// Record a `positions -> positions_staging` copy and park the state
    /// machine at `CopyScheduled`. The actual `map_async` request is
    /// deferred to the *next* `compute_step` entry — by then the host will
    /// have submitted this frame's encoder, so the buffer is no longer
    /// "in use by a pending submit". Mirrors `schedule_energy_copy`.
    fn schedule_positions_copy_inner(b: &mut Buffers, encoder: &mut wgpu::CommandEncoder) {
        let n_bytes = (b.n_nodes as u64) * 16;
        if n_bytes == 0 {
            return;
        }
        // Belt + braces: don't copy more than the staging can hold.
        let copy_bytes = n_bytes.min(b.positions_staging.size());
        encoder.copy_buffer_to_buffer(&b.positions, 0, &b.positions_staging, 0, copy_bytes);
        if let Ok(mut g) = b.positions_readback.lock() {
            *g = PositionsReadbackState::CopyScheduled;
        }
    }

    /// Issue the `map_async` request on `positions_staging`. The
    /// callback ONLY flips state — no wgpu access from inside the
    /// callback (re-entrancy contract; see `PositionsReadbackState`).
    fn issue_positions_map_inner(b: &Buffers) {
        // Flip to Mapping *before* we issue map_async. On WASM the
        // callback can fire synchronously inside this call (or inside an
        // unrelated queue submit), so the state must already be Mapping
        // when the callback's `Done` write lands — otherwise the order
        // `Done -> Mapping` would clobber the result.
        if let Ok(mut g) = b.positions_readback.lock() {
            *g = PositionsReadbackState::Mapping;
        }
        let shared = b.positions_readback.clone();
        let slice = b.positions_staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |res| {
            // Only mutate state. Do NOT touch any wgpu API here.
            if let Ok(mut g) = shared.lock() {
                *g = PositionsReadbackState::Done(res);
            }
        });
    }

    /// If a previous frame's `positions_staging` map_async has completed,
    /// copy the bytes into `positions_cpu` (stripping the per-node vec4
    /// padding back to vec3), unmap the staging buffer, and reset the
    /// readback state to `Idle`. No-op if no completed map is waiting.
    /// Mirrors `drain_energy_readback`.
    fn drain_positions_readback_inner(b: &mut Buffers) -> bool {
        // Briefly hold the lock to inspect state. We must NOT read the
        // mapped range while holding the mutex, since the buffer view
        // implicitly retains state inside wgpu and we want the lock
        // dropped before re-entering wgpu APIs.
        let map_succeeded = {
            let Ok(mut guard) = b.positions_readback.lock() else {
                return false;
            };
            match &*guard {
                PositionsReadbackState::Done(Ok(())) => true,
                PositionsReadbackState::Done(Err(_)) => {
                    // Map failures are rare and self-recovering — silently
                    // reset to Idle. No unmap needed (never mapped).
                    *guard = PositionsReadbackState::Idle;
                    b.positions_dirty = true;
                    return false;
                }
                _ => return false, // Idle / CopyScheduled / Mapping: nothing to drain.
            }
        };
        if !map_succeeded {
            return false;
        }

        // Lock dropped — safe to enter wgpu again. The staging buffer is
        // mapped: read, strip vec4 padding into the vec3 CPU mirror,
        // then unmap.
        let n = b.n_nodes as usize;
        {
            let slice = b.positions_staging.slice(..);
            let view = slice.get_mapped_range();
            let floats: &[f32] = bytemuck::cast_slice(&view);
            // The GPU buffer is vec4-padded (stride 4 floats). The CPU
            // mirror is a flat vec3 array. Strip the .w.
            let want_floats = n.saturating_mul(3);
            if b.positions_cpu.len() < want_floats {
                b.positions_cpu.resize(want_floats, 0.0);
            }
            let avail_quads = floats.len() / 4;
            let copy_n = n.min(avail_quads);
            for i in 0..copy_n {
                let src = i * 4;
                let dst = i * 3;
                b.positions_cpu[dst] = floats[src];
                b.positions_cpu[dst + 1] = floats[src + 1];
                b.positions_cpu[dst + 2] = floats[src + 2];
            }
            // Drop the view BEFORE unmap — wgpu requires no outstanding
            // mapped ranges when unmap is called.
            drop(view);
        }
        b.positions_staging.unmap();
        b.cached_bounds = compute_bounds(&b.positions_cpu);
        b.bump_positions_version();
        if let Ok(mut g) = b.positions_readback.lock() {
            *g = PositionsReadbackState::Idle;
        }
        true
    }

    /// Camera + effects uniform writes. Called per frame after `compute_step`.
    pub fn write_uniforms(&self, queue: &wgpu::Queue, screen_px: [f32; 2]) {
        let Some(b) = &self.buffers else { return };
        let cam = CameraUniform {
            view_proj: self.camera.view_proj(),
            view: self.camera.view(),
            cam_pos: self.camera.position.to_array(),
            proj_scale: self.camera.proj_scale(),
            screen: screen_px,
            _pad1: [0.0, 0.0],
        };
        queue.write_buffer(&b.camera_uniform, 0, bytemuck::bytes_of(&cam));
        // The ortho flag derives from the camera, not the panel — fold it
        // into the per-frame copy so panel setters never touch bit4.
        let mut effects = self.effects;
        if self.camera.is_ortho() {
            effects.flags |= FLAG_ORTHO;
        } else {
            effects.flags &= !FLAG_ORTHO;
        }
        let zoom_ratio = b
            .cached_bounds
            .map(|(mn, mx)| {
                let center = (mn + mx) * 0.5;
                let radius = ((mx - mn) * 0.5).length().max(1.0);
                match self.camera.projection {
                    Projection::Perspective { .. } => {
                        let fit_dist = self.camera.fit_distance(radius).max(1.0);
                        (self.camera.position - center).length() / fit_dist
                    }
                    Projection::Orthographic { half_height } => {
                        half_height / (radius * 1.7).max(1.0)
                    }
                }
            })
            .unwrap_or(1.0);
        let layout_active =
            self.sim_running && b.layout.as_ref().is_some_and(|l| !l.is_halted());
        let lod = compute_edge_lod(b.n_edges, zoom_ratio, layout_active);
        effects.edge_lod_alpha = lod.alpha;
        effects.edge_lod_keep = lod.keep;
        effects.edge_hub_budget = lod.hub_budget;
        queue.write_buffer(&b.effects_uniform, 0, bytemuck::bytes_of(&effects));
    }

    /// 1-pass compute cull for edges. Resets indirect args and compacts
    /// surviving edge indices into `visible_edges` using the per-frame
    /// `effects_uniform` LOD/hub-fan parameters.
    pub fn cull_edges(&self, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder) {
        let Some(b) = &self.buffers else { return };
        if b.n_edges == 0 {
            return;
        }
        queue.write_buffer(
            &b.edge_indirect_buf,
            0,
            bytemuck::bytes_of(&DrawIndirectArgs::empty_quads()),
        );

        let (wg_x, wg_y) = edge_cull_dispatch_dims(b.n_edges);
        let mut cpass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("edge cull pass"),
            timestamp_writes: None,
        });
        cpass.set_pipeline(&self.edge_cull_pipeline);
        cpass.set_bind_group(0, &b.edge_cull_bind_group, &[]);
        cpass.dispatch_workgroups(wg_x, wg_y, 1);
    }

    /// Apply the supplied screen size + aspect to the camera. Called every
    /// frame since the panel rect can change.
    pub fn set_screen(&mut self, screen_px: [f32; 2]) {
        self.screen_px = screen_px;
        self.camera.aspect = (screen_px[0] / screen_px[1]).max(0.0001);
    }

    /// The old `egui_wgpu::CallbackTrait::paint` body.
    /// Records the edge + node draws into the host's render pass.
    pub fn draw(&self, rpass: &mut wgpu::RenderPass<'_>) {
        let Some(b) = &self.buffers else { return };

        // Region underlay (GMap-style cluster map). Drawn BEFORE edges and
        // nodes in Underlay mode; in Only mode it replaces them; in Off
        // mode it draws nothing (and `region.draw` is itself a no-op).
        let region_mode = self
            .region
            .as_ref()
            .map(|r| r.config().mode)
            .unwrap_or(RegionMode::Off);
        if let Some(region) = self.region.as_ref() {
            region.draw(rpass);
        }
        if region_mode == RegionMode::Only {
            return;
        }

        let edges_visible = (self.effects.edge_alpha_mul >= 1.0e-4
            && self.effects.shader_intensity >= 1.0e-4)
            || self.effects.hovered_edge != u32::MAX;
        if b.n_edges > 0 && edges_visible {
            rpass.set_pipeline(&self.edge_pipeline);
            rpass.set_bind_group(0, &b.edge_bind_group, &[]);
            rpass.draw_indirect(&b.edge_indirect_buf, 0);
        }
        if b.n_nodes > 0 {
            rpass.set_pipeline(&self.node_pipeline);
            rpass.set_bind_group(0, &b.node_bind_group, &[]);
            rpass.draw(0..4, 0..b.n_nodes);
        }
    }

    /// Screen-space picking. Coordinate spaces, spelled out:
    ///
    /// - `ndc_x`, `ndc_y`: normalized device coordinates of the cursor in
    ///   [-1, 1], y-up. Caller computes these from the *same canvas rect
    ///   the renderer painted into*:
    ///       ndc_x =  (px / rect.width)  * 2 - 1
    ///       ndc_y = -((py / rect.height) * 2 - 1)
    ///   That rect's width/height also feeds `screen_px` here, and
    ///   `set_screen` derives `camera.aspect` from the same numbers, so the
    ///   projection matrix below matches the rect the user clicked in.
    /// - `clip = view_proj * vec4(world, 1)`: 4D clip-space coordinate.
    ///   `clip.w` is positive view-space depth (RH look_to_rh + perspective_rh).
    /// - `node_ndc = clip.xy / clip.w`: NDC of the node center, in [-1,1].
    /// - `dist_px`: Euclidean pixel distance between cursor and node center
    ///   in the canvas's logical-pixel space (same units as `screen_px`).
    ///
    /// Picking algorithm:
    ///   1. Project every node to NDC; skip if behind camera (`clip.w <= 0`).
    ///   2. Compute `dist_px` from cursor to node center.
    ///   3. Keep candidates with `dist_px <= max(R_PICK_PX, node_radius_px)`.
    ///   4. Among candidates, pick the one with the smallest `clip.w`
    ///      (frontmost). Falls back to smallest `dist_px` if depths tie.
    ///
    /// Why screen-space, not world-space ray/sphere: with the N-aware physics
    /// defaults pushing spring lengths past 400, a far node "near" the ray
    /// in world units can win over the obviously-clicked near node, because
    /// its scaled-by-distance world radius balloons. Screen-space distance
    /// is the metric the user actually sees, so it's the metric we pick on.
    ///
    /// Caller passes `screen_px` from the *click-frame's* canvas rect. We do
    /// **not** trust `self.screen_px` / `self.camera.aspect` here — if the
    /// panel layout reflowed since the last frame, the cached values would
    /// still describe the previous rect, and the projection used here would
    /// be off-by-aspect.
    pub fn raycast(&self, ndc_x: f32, ndc_y: f32, screen_px: [f32; 2]) -> Option<u32> {
        let b = self.buffers.as_ref()?;

        // 24 logical-pixel pick tolerance. Default node draw radius is ~4 px;
        // 24 px is roughly the size of a comfortable click target (Material
        // and HIG both put minimum touch targets at 44, but desktop mouse
        // input is much more precise — 24 gives forgiveness on a single-pixel
        // node without letting clicks across blank space steal a hit).
        // Per-node radius (sizes_cpu) overrides this floor for nodes
        // drawn larger than 24 px so the "visible disc" is always hittable.
        const R_PICK_PX: f32 = 24.0;

        // Build a projection from the *click-frame* rect, independent of
        // whatever aspect the cached camera currently holds.
        let width_px = screen_px[0].max(1.0);
        let height_px = screen_px[1].max(1.0);
        let aspect = (width_px / height_px).max(0.0001);
        let view = Mat4::look_to_rh(self.camera.position, self.camera.forward(), Vec3::Y);
        let proj = self.camera.proj_matrix(aspect);
        let view_proj = proj * view;
        // Half-extents convert NDC delta -> pixel delta (NDC spans 2 units).
        let half_w = 0.5 * width_px;
        let half_h = 0.5 * height_px;

        // (dist_px, depth_w, idx) — we minimise on (depth_w, dist_px) so the
        // frontmost node wins, with screen-space distance as the tiebreaker.
        let mut best: Option<(f32, f32, u32)> = None;

        for i in 0..b.n_nodes as usize {
            if i * 3 + 2 >= b.positions_cpu.len() {
                break;
            }
            let center = Vec3::new(
                b.positions_cpu[i * 3],
                b.positions_cpu[i * 3 + 1],
                b.positions_cpu[i * 3 + 2],
            );
            // clip: 4D clip-space (pre-perspective-divide).
            let clip: Vec4 = view_proj * Vec4::new(center.x, center.y, center.z, 1.0);
            // Behind camera (or on the camera plane): not pickable.
            if clip.w <= 1e-4 {
                continue;
            }
            let inv_w = 1.0 / clip.w;
            // node_ndc_*: NDC of the node center, in [-1, 1].
            let node_ndc_x = clip.x * inv_w;
            let node_ndc_y = clip.y * inv_w;

            // Pixel-space delta between cursor and node center.
            let dx_px = (node_ndc_x - ndc_x) * half_w;
            let dy_px = (node_ndc_y - ndc_y) * half_h;
            let dist_px = (dx_px * dx_px + dy_px * dy_px).sqrt();

            // Tolerance: max of the global pick floor and the node's own
            // drawn radius (so a 40-px node is hittable across its whole disc).
            let node_r_px = b.sizes_cpu.get(i).copied().unwrap_or(4.0);
            let tol_px = R_PICK_PX.max(node_r_px);
            if dist_px > tol_px {
                continue;
            }

            // Note: we deliberately don't hard-cull on `node_ndc.abs() > 1`,
            // because a node whose center sits just outside the viewport
            // can still have its drawn disc overlap the cursor — the
            // `dist_px <= tol_px` test above already handles that case.

            let candidate = (dist_px, clip.w, i as u32);
            best = Some(match best {
                None => candidate,
                Some(prev) => {
                    // Prefer smaller depth (frontmost). Tiebreak on dist_px.
                    if clip.w < prev.1 - 1e-3 {
                        candidate
                    } else if (clip.w - prev.1).abs() <= 1e-3 && dist_px < prev.0 {
                        candidate
                    } else {
                        prev
                    }
                }
            });
        }
        best.map(|(_, _, i)| i)
    }

    /// Screen-space edge picking. For each edge, project its endpoints
    /// to screen pixel space, compute the perpendicular distance from
    /// the cursor (in pixel space) to the segment, and pick the edge
    /// with the smallest distance within
    /// `edge_width_px * 0.5 + 2.0` slack. Ties on distance fall back to
    /// the edge whose midpoint is closer to the camera (smaller NDC z).
    ///
    /// Returns `edge_idx` such that `edges_cpu()[edge_idx*2 .. edge_idx*2+2]`
    /// is the (src, tgt) pair indexed by the edge shader instance.
    pub fn raycast_edge(
        &self,
        ndc: [f32; 2],
        screen_px: [f32; 2],
        edge_width_px: f32,
    ) -> Option<u32> {
        let b = self.buffers.as_ref()?;
        if b.edges_cpu.is_empty() {
            return None;
        }

        let width_px = screen_px[0].max(1.0);
        let height_px = screen_px[1].max(1.0);
        let aspect = (width_px / height_px).max(0.0001);
        let view = Mat4::look_to_rh(self.camera.position, self.camera.forward(), Vec3::Y);
        let proj = self.camera.proj_matrix(aspect);
        let view_proj = proj * view;

        // Cursor in pixel space (origin top-left).
        let cursor_x = (ndc[0] * 0.5 + 0.5) * width_px;
        let cursor_y = (1.0 - (ndc[1] * 0.5 + 0.5)) * height_px;

        let tol_px = (edge_width_px.max(0.0) * 0.5) + 2.0;

        // (dist_px, ndc_z_mid, edge_idx)
        let mut best: Option<(f32, f32, u32)> = None;

        let n_edges = b.edges_cpu.len() / 2;
        for e in 0..n_edges {
            let src = b.edges_cpu[e * 2] as usize;
            let tgt = b.edges_cpu[e * 2 + 1] as usize;
            if src * 3 + 2 >= b.positions_cpu.len() || tgt * 3 + 2 >= b.positions_cpu.len() {
                continue;
            }
            let p_src = Vec3::new(
                b.positions_cpu[src * 3],
                b.positions_cpu[src * 3 + 1],
                b.positions_cpu[src * 3 + 2],
            );
            let p_tgt = Vec3::new(
                b.positions_cpu[tgt * 3],
                b.positions_cpu[tgt * 3 + 1],
                b.positions_cpu[tgt * 3 + 2],
            );
            let c_src: Vec4 = view_proj * Vec4::new(p_src.x, p_src.y, p_src.z, 1.0);
            let c_tgt: Vec4 = view_proj * Vec4::new(p_tgt.x, p_tgt.y, p_tgt.z, 1.0);
            if c_src.w <= 1e-4 || c_tgt.w <= 1e-4 {
                continue;
            }
            let inv_ws = 1.0 / c_src.w;
            let inv_wt = 1.0 / c_tgt.w;
            // Screen pixel coords (origin top-left).
            let sx = (c_src.x * inv_ws * 0.5 + 0.5) * width_px;
            let sy = (1.0 - (c_src.y * inv_ws * 0.5 + 0.5)) * height_px;
            let tx = (c_tgt.x * inv_wt * 0.5 + 0.5) * width_px;
            let ty = (1.0 - (c_tgt.y * inv_wt * 0.5 + 0.5)) * height_px;

            // Point-to-segment distance in pixel space.
            let dx = tx - sx;
            let dy = ty - sy;
            let len2 = dx * dx + dy * dy;
            let t = if len2 > 1e-6 {
                (((cursor_x - sx) * dx + (cursor_y - sy) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let px = sx + dx * t;
            let py = sy + dy * t;
            let ex = cursor_x - px;
            let ey = cursor_y - py;
            let dist_px = (ex * ex + ey * ey).sqrt();
            if dist_px > tol_px {
                continue;
            }

            // Tiebreak metric: midpoint NDC z (smaller = closer to camera).
            let mid_ndc_z = 0.5 * (c_src.z * inv_ws + c_tgt.z * inv_wt);
            let candidate = (dist_px, mid_ndc_z, e as u32);
            best = Some(match best {
                None => candidate,
                Some(prev) => {
                    if dist_px < prev.0 - 1e-3 {
                        candidate
                    } else if (dist_px - prev.0).abs() <= 1e-3 && mid_ndc_z < prev.1 {
                        candidate
                    } else {
                        prev
                    }
                }
            });
        }
        best.map(|(_, _, i)| i)
    }

    pub fn edges_cpu(&self) -> &[u32] {
        self.buffers
            .as_ref()
            .map(|b| b.edges_cpu.as_slice())
            .unwrap_or(&[])
    }
    pub fn positions_cpu(&self) -> &[f32] {
        self.buffers
            .as_ref()
            .map(|b| b.positions_cpu.as_slice())
            .unwrap_or(&[])
    }

    /// Monotonic counter bumped on every positions write. Panels can compare
    /// with a stored value to skip work when nothing changed.
    pub fn positions_version(&self) -> u64 {
        self.buffers
            .as_ref()
            .map(|b| b.positions_version.get())
            .unwrap_or(0)
    }

    /// Replace per-node base RGBA. Length must equal `n_nodes * 4`.
    /// Caller can then call `set_selected` to overlay dimming.
    pub fn update_colors(&mut self, queue: &wgpu::Queue, colors: Vec<f32>) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        if colors.len() != b.n_nodes as usize * 4 {
            tracing::warn!(
                "[render] update_colors: len {} != n*4 {}",
                colors.len(),
                b.n_nodes * 4
            );
            return;
        }
        b.colors_base = colors.clone();
        queue.write_buffer(&b.colors, 0, bytemuck::cast_slice(&colors));
    }

    /// Replace the per-edge RGBA tint buffer. Length must equal
    /// `n_edges * 4`. Pass an all-1.0 buffer to disable per-edge tinting
    /// (uniform `edge_color` then rules).
    pub fn update_edge_colors(&mut self, queue: &wgpu::Queue, colors: Vec<f32>) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let want = b.n_edges as usize * 4;
        if want == 0 {
            return;
        }
        if colors.len() != want {
            tracing::warn!(
                "[render] update_edge_colors: len {} != m*4 {}",
                colors.len(),
                want
            );
            return;
        }
        queue.write_buffer(&b.edge_colors, 0, bytemuck::cast_slice(&colors));
    }

    /// Replace per-node screen-space radius (px). Length must equal `n_nodes`.
    pub fn update_sizes(&mut self, queue: &wgpu::Queue, sizes: Vec<f32>) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        if sizes.len() != b.n_nodes as usize {
            tracing::warn!(
                "[render] update_sizes: len {} != n {}",
                sizes.len(),
                b.n_nodes
            );
            return;
        }
        b.sizes_base = sizes.clone();
        b.sizes_cpu = sizes.clone();
        b.selected_emphasis_idx = None;
        queue.write_buffer(&b.sizes, 0, bytemuck::cast_slice(&sizes));
    }

    /// Per-node base radii as uploaded by `load`/`update_sizes`, before
    /// any selection emphasis. Used by the selection path to rebuild the
    /// GPU sizes buffer with one node emphasised.
    pub fn sizes_base(&self) -> &[f32] {
        self.buffers
            .as_ref()
            .map(|b| b.sizes_base.as_slice())
            .unwrap_or(&[])
    }

    /// Update only the previous and newly selected node sizes (at most 2 × 4-byte writes).
    pub fn set_selected_emphasis(
        &mut self,
        queue: &wgpu::Queue,
        selected: Option<u32>,
        emphasis: f32,
    ) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let n = b.n_nodes as usize;
        if b.sizes_base.len() != n || b.sizes_cpu.len() != n {
            return;
        }
        if let Some(prev) = b.selected_emphasis_idx.take() {
            if prev != selected.unwrap_or(u32::MAX) && (prev as usize) < n {
                let base = b.sizes_base[prev as usize];
                b.sizes_cpu[prev as usize] = base;
                queue.write_buffer(
                    &b.sizes,
                    (prev as u64) * std::mem::size_of::<f32>() as u64,
                    bytemuck::bytes_of(&base),
                );
            }
        }
        if let Some(next) = selected {
            if (next as usize) < n {
                let emph = b.sizes_base[next as usize] * emphasis.max(1.0);
                b.sizes_cpu[next as usize] = emph;
                queue.write_buffer(
                    &b.sizes,
                    (next as u64) * std::mem::size_of::<f32>() as u64,
                    bytemuck::bytes_of(&emph),
                );
                b.selected_emphasis_idx = Some(next);
            }
        }
    }

    /// Replace the per-node shape primitive id buffer. Length must
    /// equal `n_nodes`.
    pub fn update_shape_ids(&mut self, queue: &wgpu::Queue, shapes: Vec<u32>) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        if shapes.len() != b.n_nodes as usize {
            tracing::warn!(
                "[render] update_shape_ids: len {} != n {}",
                shapes.len(),
                b.n_nodes
            );
            return;
        }
        queue.write_buffer(&b.shape_ids, 0, bytemuck::cast_slice(&shapes));
    }

    /// Replace the per-node cluster ids that drive the region-map underlay
    /// with a level-major dendrogram: the id for node `i` at level `k` is
    /// `ids[k * n_nodes + i]`. `ids.len()` must equal `n_nodes * n_levels`
    /// and `n_levels >= 1`; a mismatch warns and no-ops. Grows and rebinds
    /// the cluster-id storage buffer when the level count exceeds the
    /// buffer built in `load`; otherwise writes in place. No-op before
    /// `load` (no buffers yet).
    pub fn update_cluster_levels(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        ids: Vec<u32>,
        n_levels: u32,
    ) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let n = b.n_nodes as usize;
        if n_levels == 0 || ids.len() != n * n_levels as usize {
            tracing::warn!(
                "[render] update_cluster_levels: len {} != n {} * levels {}",
                ids.len(),
                n,
                n_levels
            );
            return;
        }
        let need_bytes = (ids.len().max(1) * std::mem::size_of::<u32>()) as u64;
        if need_bytes > b.cluster_ids.size() {
            // The level-major buffer outgrew the single-level buffer from
            // `load`; recreate it and rebind the region compute bind group,
            // which references it at binding 3.
            b.cluster_ids = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cluster_ids_storage"),
                contents: bytemuck::cast_slice(&ids),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            });
            if let Some(region) = self.region.as_mut() {
                region.bind(
                    device,
                    queue,
                    &b.positions,
                    &b.camera_uniform,
                    &b.cluster_ids,
                    b.n_nodes,
                );
            }
        } else {
            queue.write_buffer(&b.cluster_ids, 0, bytemuck::cast_slice(&ids));
        }
        if let Some(region) = self.region.as_mut() {
            region.set_levels(queue, n_levels);
        }
    }

    /// The region level chosen for the last encoded frame (0 before any
    /// frame or when no region map exists).
    pub fn region_current_level(&self) -> u32 {
        self.region
            .as_ref()
            .map(RegionMap::region_current_level)
            .unwrap_or(0)
    }

    /// Apply a new region-map configuration (mode, palette, radius,
    /// alpha, outline). Re-uploads the palette and params on the GPU.
    pub fn set_region_map(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cfg: RegionMapConfig,
    ) {
        if let Some(region) = self.region.as_mut() {
            region.set_config(device, queue, cfg);
        }
    }

    /// The current region-map configuration.
    pub fn region_map_config(&self) -> &RegionMapConfig {
        self.region
            .as_ref()
            .expect("region map is built in GraphPipelines::new")
            .config()
    }

    /// Apply a per-node alpha multiplier from the query selection. When
    /// `selected` is `None` the base RGBA is restored. Otherwise nodes
    /// not in the set drop to 0.18 alpha.
    pub fn set_selected(
        &mut self,
        queue: &wgpu::Queue,
        selected: Option<&std::collections::HashSet<u32>>,
    ) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        if b.colors_base.len() != b.n_nodes as usize * 4 {
            return;
        }
        let mut out: Vec<f32> = b.colors_base.clone();
        if let Some(set) = selected {
            for i in 0..b.n_nodes as usize {
                let off = i * 4 + 3;
                if !set.contains(&(i as u32)) {
                    out[off] = b.colors_base[off] * 0.18;
                }
            }
        }
        queue.write_buffer(&b.colors, 0, bytemuck::cast_slice(&out));
    }

    /// Push the per-node focus dim mask. `members` lists the node ids
    /// that should stay bright (alpha 1.0); every other node dims to
    /// 0.25. When `focused` is `Some`, that node is force-included in
    /// the bright set. When `focused` is `None` but `members` is
    /// non-empty (the filter-as-focus path), `members` alone defines
    /// the bright set. When `members` is empty and `focused` is `None`,
    /// the buffer is reset to all-1.0 (no dimming).
    ///
    /// This path is independent from `set_selected` (the query dimming):
    /// they multiply on the GPU because the node shader does
    /// `color.a *= dim_alpha[i]` on top of the colors-buffer alpha.
    pub fn set_focus_set(
        &mut self,
        queue: &wgpu::Queue,
        focused: Option<u32>,
        members: &std::collections::HashSet<u32>,
    ) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let n = b.n_nodes as usize;
        if n == 0 {
            return;
        }
        let active = !members.is_empty() || focused.is_some();
        let dim_others: f32 = 0.25;
        let mut out: Vec<f32> = vec![1.0; n];
        if active {
            for v in out.iter_mut() {
                *v = dim_others;
            }
            for &m in members {
                if (m as usize) < n {
                    out[m as usize] = 1.0;
                }
            }
            if let Some(f) = focused {
                if (f as usize) < n {
                    out[f as usize] = 1.0;
                }
            }
        }
        queue.write_buffer(&b.dim_alpha, 0, bytemuck::cast_slice(&out));
        self.set_flag(FLAG_FOCUS_ACTIVE, active);
    }

    /// Push the filter evaluator's soft-focus mask. This deliberately keeps
    /// `None` (no applied expression) distinct from `Some(empty)` (a valid
    /// expression matching zero nodes): the former clears dimming, while the
    /// latter dims every node.
    pub fn set_filter_focus_set(
        &mut self,
        queue: &wgpu::Queue,
        matching: Option<&std::collections::HashSet<u32>>,
    ) {
        let Some(b) = self.buffers.as_ref() else {
            return;
        };
        let n = b.n_nodes as usize;
        if n == 0 {
            return;
        }
        let mut out: Vec<f32> = vec![1.0; n];
        if let Some(set) = matching {
            out.fill(0.25);
            for &m in set {
                if (m as usize) < n {
                    out[m as usize] = 1.0;
                }
            }
        }
        queue.write_buffer(&b.dim_alpha, 0, bytemuck::cast_slice(&out));
        self.set_flag(FLAG_FOCUS_ACTIVE, matching.is_some());
    }

    /// Push the per-node filter mask. Unlike [`Self::set_focus_set`], this
    /// writes a *hard* 0.0 for non-matching nodes, which the node/edge
    /// shaders interpret as "discard" — non-matching nodes (and edges
    /// touching them) disappear entirely rather than dimming.
    ///
    /// - `matching == None`: filter cleared → all 1.0.
    /// - `matching == Some(set)`: 1.0 for indices in the set, 0.0 otherwise;
    ///   an empty set therefore hides every node.
    pub fn set_filter_mask(
        &mut self,
        queue: &wgpu::Queue,
        matching: Option<&std::collections::HashSet<u32>>,
    ) {
        let Some(b) = self.buffers.as_ref() else {
            return;
        };
        let n = b.n_nodes as usize;
        if n == 0 {
            return;
        }
        let mut out: Vec<f32> = vec![1.0; n];
        if let Some(set) = matching {
            out.fill(0.0);
            for &m in set {
                if (m as usize) < n {
                    out[m as usize] = 1.0;
                }
            }
        }
        queue.write_buffer(&b.dim_alpha, 0, bytemuck::cast_slice(&out));
        self.set_flag(FLAG_FOCUS_ACTIVE, false);
    }

    /// Stash the currently-hovered node index for the shader's hover
    /// glow / inner-rim treatment. `None` → `u32::MAX` (no hover).
    /// The mutation goes through the effects uniform which is rewritten
    /// every frame, so no explicit queue write here.
    pub fn set_hovered_node(&mut self, idx: Option<u32>) {
        self.effects.hovered_node = idx.unwrap_or(u32::MAX);
    }

    /// Stash the currently-hovered edge index (vid / 6) for the edge
    /// fragment shader's hover treatment. `None` → `u32::MAX`.
    pub fn set_hovered_edge(&mut self, idx: Option<u32>) {
        self.effects.hovered_edge = idx.unwrap_or(u32::MAX);
    }

    /// Update the focal band: view-space focal depth + full band width.
    pub fn set_focus_band(&mut self, depth: f32, thickness: f32) {
        self.effects.focus_depth = depth.max(0.0);
        self.effects.focus_thickness = thickness.max(1.0);
    }

    /// Update DoF aperture + max circle-of-confusion (px).
    pub fn set_dof(&mut self, aperture: f32, max_coc: f32) {
        self.effects.aperture = aperture.max(0.0);
        self.effects.max_coc = max_coc.max(0.0);
    }

    /// Depth cueing (fog): contrast attenuates start → end, scaled by
    /// strength. `enabled` drives FLAG_FOG.
    pub fn set_fog(&mut self, start: f32, end: f32, strength: f32, enabled: bool) {
        self.effects.fog_start = start.max(0.0);
        self.effects.fog_end = end.max(self.effects.fog_start + 1.0);
        self.effects.fog_strength = strength.clamp(0.0, 1.0);
        self.set_flag(FLAG_FOG, enabled);
    }

    /// Clipping slab (view-space near/far). `enabled` drives FLAG_CLIP.
    pub fn set_clip(&mut self, near: f32, far: f32, enabled: bool) {
        self.effects.clip_near = near.max(0.0);
        self.effects.clip_far = far.max(self.effects.clip_near + 1.0);
        self.set_flag(FLAG_CLIP, enabled);
    }

    /// DoF master toggle (FLAG_DOF).
    pub fn set_dof_enabled(&mut self, enabled: bool) {
        self.set_flag(FLAG_DOF, enabled);
    }

    /// Attribute-focus center in [0,1] + toggle (FLAG_ATTR). The per-node
    /// values themselves stream through [`Self::set_focus_attr`].
    pub fn set_attr_focus(&mut self, center: f32, enabled: bool) {
        self.effects.focus_attr_center = center.clamp(0.0, 1.0);
        self.set_flag(FLAG_ATTR, enabled);
    }

    fn set_flag(&mut self, bit: u32, on: bool) {
        if on {
            self.effects.flags |= bit;
        } else {
            self.effects.flags &= !bit;
        }
    }

    /// Update cosmograph-style edge appearance. `color` is RGBA in 0..1.
    /// `dist_range = (min, max)` is the visibility distance range from
    /// the reference (`linkVisibilityDistanceRange`). `min_transparency`
    /// is the floor at long distances (`linkVisibilityMinTransparency`).
    pub fn set_edge_style(
    &mut self,
        color: [f32; 4],
        alpha_mul: f32,
        dist_range: (f32, f32),
        min_transparency: f32,
        width_px: f32,
        fade_floor: f32,
    ) {
        self.effects.edge_color = color;
        self.effects.edge_alpha_mul = alpha_mul.max(0.0);
        let lo = dist_range.0.max(0.0);
        let hi = dist_range.1.max(lo + 0.001);
        self.effects.edge_dist_min = lo;
        self.effects.edge_dist_max = hi;
        self.effects.edge_min_transparency = min_transparency.clamp(0.0, 1.0);
        self.effects.edge_width = width_px.max(0.0);
        // Floor must stay below the long-distance asymptote, otherwise
        // the smoothstep would invert. Clamp into a safe range.
        self.effects.edge_fade_floor = fade_floor.clamp(0.0, 0.5);
    }


    /// Per-node degree (endpoint counts) from the CPU edge mirror —
    /// attribute source for the defocus-as-data channel.
    pub fn degrees(&self) -> Option<Vec<f32>> {
        let b = self.buffers.as_ref()?;
        let mut d = vec![0.0f32; b.n_nodes as usize];
        for e in b.edges_cpu.chunks_exact(2) {
            d[e[0] as usize] += 1.0;
            d[e[1] as usize] += 1.0;
        }
        Some(d)
    }

    /// Current per-node sizes (px) from the CPU mirror — attribute
    /// source for the defocus-as-data channel.
    pub fn node_sizes(&self) -> Option<Vec<f32>> {
        self.buffers.as_ref().map(|b| b.sizes_cpu.clone())
    }
    /// Stream per-node attribute-focus values ([0,1], normalized by the
    /// caller) into the binding-7 storage buffer. Length must equal
    /// `n_nodes`.
    pub fn set_focus_attr(&mut self, queue: &wgpu::Queue, values: Vec<f32>) {
        let Some(b) = &self.buffers else { return };
        if values.len() != b.n_nodes as usize {
            return;
        }
        queue.write_buffer(&b.focus_attr, 0, bytemuck::cast_slice(&values));
    }


    /// Post-process visual-intensity multiplier (alpha scalar in node +
    /// edge fragment shaders). Clamps to [0, 8] to avoid runaway values.
    pub fn set_shader_intensity(&mut self, intensity: f32) {
        self.effects.shader_intensity = intensity.clamp(0.0, 8.0);
    }

    /// Push the cursor force into the GPU layout. radius=0 disables.
    pub fn set_cursor_force(&mut self, world: [f32; 3], radius: f32, strength: f32) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let Some(l) = b.layout.as_mut() else { return };
        let json = l.settings_json();
        if let Ok(mut opts) = serde_json::from_value::<GpuForceOptions>(json) {
            opts.cursor_pos = world;
            opts.cursor_radius = radius;
            opts.cursor_strength = strength;
            if let Ok(v) = serde_json::to_value(&opts) {
                let _ = l.set_settings_json(&v);
            }
        }
        // Mirror the visual radius into the effects uniform so the
        // shader can render a hint ring at the cursor.
        self.effects.cursor_radius_visual = radius;
    }

    /// Replace the entire physics layout settings block from JSON. The
    /// `update_layout_options` wrapper below preserves typed access.
    pub fn set_physics_layout_settings_json(&mut self, settings: &serde_json::Value) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let Some(l) = b.layout.as_mut() else { return };
        if let Err(e) = l.set_settings_json(settings) {
            tracing::warn!("[render] set_physics_layout_settings_json: {e}");
        }
    }

    /// Force a halted physics layout back to running. Forwards through
    /// to the layout's trait-side `wake()`, which resets the halt
    /// streak + restores `effective_damping` to the user's configured
    /// `damping` so the cooling schedule starts fresh. No-op if no
    /// physics layout is mounted.
    pub fn wake_physics_layout(&mut self) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let Some(l) = b.layout.as_mut() else { return };
        l.wake();
    }

    /// Typed wrapper over the JSON settings path.
    pub fn update_layout_options(&mut self, opts: GpuForceOptions) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        let Some(l) = b.layout.as_mut() else { return };
        if let Ok(v) = serde_json::to_value(&opts) {
            let _ = l.set_settings_json(&v);
        }
    }

    /// Write an externally-supplied set of initial positions into the live
    /// positions buffer — the "initial seed" path. `positions` is a flat
    /// `[x,y,z, ...]` slice and must have exactly `3 * n_nodes` entries.
    ///
    /// Overwrites the GPU positions, refreshes the CPU mirror, and (if a
    /// physics layout is active) re-initialises it from the new positions
    /// so the force sim *resumes* from the seed rather than freezing.
    pub fn set_positions(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        positions: &[f32],
    ) -> Result<(), String> {
        let b = self
            .buffers
            .as_mut()
            .ok_or_else(|| "set_positions: no buffers loaded".to_string())?;
        let n_nodes = b.n_nodes as usize;
        if positions.len() != n_nodes * 3 {
            return Err(format!(
                "set_positions: got {} floats, expected {} (3 * n_nodes)",
                positions.len(),
                n_nodes * 3,
            ));
        }

        // Re-pack into the vec4-padded layout the WGSL storage buffer expects.
        let mut padded: Vec<f32> = Vec::with_capacity(n_nodes * 4);
        for i in 0..n_nodes {
            padded.extend_from_slice(&[
                positions[i * 3],
                positions[i * 3 + 1],
                positions[i * 3 + 2],
                0.0,
            ]);
        }
        if padded.is_empty() {
            padded.extend_from_slice(&[0.0; 4]);
        }
        queue.write_buffer(&b.positions, 0, bytemuck::cast_slice(&padded));
        b.positions_dirty = true;

        // Refresh the CPU mirror so raycasts / bounds() see the seed.
        b.positions_cpu = positions.to_vec();
        b.cached_bounds = compute_bounds(&b.positions_cpu);
        b.bump_positions_version();

        // Re-init the active physics layout from the CSR buffers so the GPU
        // sim resumes from the seed (positions carried via CsrInput.positions).
        if let Some(mut layout) = b.layout.take() {
            if let Err(e) = init_physics_layout(
                device,
                queue,
                &mut *layout,
                &b.positions,
                &b.positions_cpu,
                &b.edges_cpu,
                &b.species_cpu,
                b.node_physics_cpu.as_deref(),
                b.edge_physics_cpu.as_deref(),
            ) {
                tracing::warn!("[render] set_positions: layout re-init failed: {e}");
            }
            b.layout = Some(layout);
        }

        Ok(())
    }

    /// Replace the active physics layout with a pre-built one (port of the
    /// egui `swap_physics_layout`, minus the factory indirection). Re-inits
    /// the fresh layout from the CSR buffers, seeding it with the live CPU
    /// positions mirror (via `CsrInput.positions`) so it resumes from
    /// whatever the previous layout — including a one-shot static solve —
    /// left behind, instead of jumping back to the bootstrap positions.
    pub fn swap_physics_layout(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut layout: Box<dyn DynPhysicsLayout>,
    ) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        b.positions_dirty = true;
        match init_physics_layout(
            device,
            queue,
            &mut *layout,
            &b.positions,
            &b.positions_cpu,
            &b.edges_cpu,
            &b.species_cpu,
            b.node_physics_cpu.as_deref(),
            b.edge_physics_cpu.as_deref(),
        ) {
            Ok(()) => {
                b.layout = Some(layout);
            }
            Err(e) => {
                tracing::warn!("[render] swap_physics_layout init failed: {e}");
            }
        }
    }

    /// Store the per-node particle species mirror and, when a live physics
    /// layout accepts species (the amphiphile engine), push them in place so a
    /// running sim re-clusters without a re-init. Engines without species (the
    /// force sims) keep the mirror for the next `swap`/`set_positions` init and
    /// ignore the live push. A length mismatch with the live node count is
    /// dropped rather than erroring — the mirror still feeds the next init,
    /// which length-guards it.
    pub fn set_species(&mut self, queue: &wgpu::Queue, species: &[Species]) {
        let Some(b) = self.buffers.as_mut() else {
            return;
        };
        b.species_cpu = species.to_vec();
        if !species.is_empty() && species.len() == b.n_nodes as usize {
            if let Some(layout) = b.layout.as_mut() {
                match layout.set_species(queue, species) {
                    Ok(()) => {}
                    // The force engines have no species buffer — expected.
                    Err(e) if e == "this layout has no particle species" => {}
                    Err(e) => tracing::warn!("[render] set_species: {e}"),
                }
            }
        }
    }

    /// One-shot static solve (port of the egui `run_static_solve`). Static
    /// solvers are CPU `Graph` algorithms, so this is the only path that
    /// still needs the string-keyed topology: it builds one on demand from
    /// the flat CPU mirrors and drops it when the solve returns. Writes the
    /// solver's positions into the GPU buffer + CPU mirror and tears down any
    /// active physics layout so `compute_step` doesn't immediately stomp the
    /// freshly-written positions.
    pub fn run_static_solve(
        &mut self,
        queue: &wgpu::Queue,
        layout: &dyn DynStaticLayout,
        settings: &serde_json::Value,
    ) -> Result<(), String> {
        let b = self
            .buffers
            .as_mut()
            .ok_or_else(|| "run_static_solve: no buffers loaded".to_string())?;
        // Materialise the topology Graph on demand for the CPU solver, then
        // let it drop when the solve returns.
        let graph = build_topology_graph(&b.positions_cpu, &b.edges_cpu);
        let positions = layout.solve_dyn(settings, &graph)?;
        let n_nodes = b.n_nodes as usize;
        if positions.len() != n_nodes * 3 {
            return Err(format!(
                "run_static_solve: solver returned {} floats, expected {}",
                positions.len(),
                n_nodes * 3,
            ));
        }

        // Re-pack into the vec4-padded layout the WGSL storage buffer
        // expects (matches the format `load()` builds at bootstrap).
        let mut padded: Vec<f32> = Vec::with_capacity(n_nodes * 4);
        for i in 0..n_nodes {
            padded.extend_from_slice(&[
                positions[i * 3],
                positions[i * 3 + 1],
                positions[i * 3 + 2],
                0.0,
            ]);
        }
        if padded.is_empty() {
            padded.extend_from_slice(&[0.0; 4]);
        }
        queue.write_buffer(&b.positions, 0, bytemuck::cast_slice(&padded));
        b.positions_dirty = true;

        // Refresh the CPU mirror so raycasts and `bounds()` see the new
        // positions instead of the pre-solve state.
        b.positions_cpu = positions;
        b.cached_bounds = compute_bounds(&b.positions_cpu);
        b.bump_positions_version();

        // Tear down any active physics layout so `compute_step` doesn't
        // immediately stomp the freshly-written positions.
        b.layout = None;

        Ok(())
    }

    /// True once the GPU force layout has settled (max-KE under the
    /// configured `energy_threshold` for `HALT_FRAMES` consecutive
    /// readbacks). False if no layout is initialised or auto-halt is
    /// disabled (`energy_threshold == 0.0`).
    pub fn is_halted(&self) -> bool {
        self.buffers
            .as_ref()
            .and_then(|b| b.layout.as_ref())
            .map(|l| l.is_halted())
            .unwrap_or(false)
    }

    /// Most recent max-KE readback from the GPU force sim, if any.
    pub fn last_max_ke(&self) -> f32 {
        self.buffers
            .as_ref()
            .and_then(|b| b.layout.as_ref())
            .map(|l| l.last_max_ke())
            .unwrap_or(0.0)
    }

    /// Current layout options snapshot, if a layout exists.
    pub fn layout_options(&self) -> Option<GpuForceOptions> {
        let l = self.buffers.as_ref().and_then(|b| b.layout.as_ref())?;
        serde_json::from_value::<GpuForceOptions>(l.settings_json()).ok()
    }

    /// Active physics layout's settings as raw JSON.
    pub fn layout_settings_json(&self) -> Option<serde_json::Value> {
        self.buffers
            .as_ref()
            .and_then(|b| b.layout.as_ref())
            .map(|l| l.settings_json())
    }

    /// Centroid of currently-loaded node positions (CPU mirror).
    /// Cached per `positions_version`; recomputed only when positions changed.
    pub fn centroid(&self) -> Option<Vec3> {
        let b = self.buffers.as_ref()?;
        if b.positions_cpu.is_empty() {
            return None;
        }
        if let Some(c) = *b.cached_centroid.borrow() {
            return Some(c);
        }
        let mut sum = Vec3::ZERO;
        let mut n = 0usize;
        for chunk in b.positions_cpu.chunks_exact(3) {
            sum += Vec3::new(chunk[0], chunk[1], chunk[2]);
            n += 1;
        }
        let result = if n == 0 {
            None
        } else {
            Some(sum / n as f32)
        };
        *b.cached_centroid.borrow_mut() = result;
        result
    }

    /// Axis-aligned bounds of the loaded node positions.
    /// Cached per `positions_version`; recomputed only when positions changed.
    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        self.buffers.as_ref().and_then(|b| b.cached_bounds)
    }

    /// Re-fit the camera to the current bounds. Bound to the F key.
    pub fn fit_camera(&mut self) {
        if let Some((mn, mx)) = self.bounds() {
            self.camera.fit_to_bounds(mn, mx);
        }
    }

    /// Drop the pending one-shot boot refit — a remount that carries the
    /// user's camera pose must keep it instead of auto-framing.
    pub fn cancel_pending_refit(&mut self) {
        if let Some(b) = self.buffers.as_mut() {
            b.pending_refit = false;
        }
    }
}

/// Build a `graph_layouts::Graph` topology mirror from the renderer's
/// flat position/edge buffers. The id padding scheme matches the egui
/// app's `build_topology_graph` so the seed-position carryover semantics
/// (precompute's per-node `position3` override) behave identically.
fn build_topology_graph(positions: &[f32], edges: &[u32]) -> GlGraph {
    let n = positions.len() / 3;
    let width = format!("{}", n.max(1) - 1).len().max(1);

    let mut g = GlGraph::new();
    for i in 0..n {
        let id = format!("{:0width$}", i, width = width);
        let mut node = GlNode::new(id.clone());
        if i * 3 + 2 < positions.len() {
            node.position3 = Some([positions[i * 3], positions[i * 3 + 1], positions[i * 3 + 2]]);
        }
        g.add_node(node);
    }
    for (e_i, chunk) in edges.chunks_exact(2).enumerate() {
        let s = chunk[0] as usize;
        let t = chunk[1] as usize;
        if s >= n || t >= n {
            continue;
        }
        let sid = format!("{:0width$}", s, width = width);
        let tid = format!("{:0width$}", t, width = width);
        g.add_edge(GlEdge::new(format!("e{}", e_i), sid, tid));
    }
    g
}

/// Initialise a physics layout from the renderer's flat CPU buffers via the
/// index-based CSR ingest path, materialising no `graph_layouts::Graph`.
/// `positions_cpu` is `[x, y, z]` per node and is carried into the layout
/// through `CsrInput.positions` so the sim resumes from the current seed /
/// prior positions. Remote bridge layouts (see panels/layout.rs) that don't
/// implement CSR return the trait-default error; for that exact message —
/// and only that one — we fall back to the string-keyed `Graph` path built
/// on demand. Any other error is a genuine init failure surfaced to the
/// caller, which logs it and drops the layout, exactly as before.
#[allow(clippy::too_many_arguments)]
fn init_physics_layout(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &mut dyn DynPhysicsLayout,
    positions_buf: &wgpu::Buffer,
    positions_cpu: &[f32],
    edges_cpu: &[u32],
    species_cpu: &[Species],
    node_physics: Option<&[NodePhysics]>,
    edge_physics: Option<&[EdgePhysics]>,
) -> Result<(), String> {
    let n_nodes = (positions_cpu.len() / 3) as u32;
    // Only hand species to the layout when they line up with the node count;
    // a stale set (wrong length, e.g. a carried set from a different graph)
    // falls back to the engine default (all solvent) rather than erroring.
    let species = (!species_cpu.is_empty() && species_cpu.len() == n_nodes as usize)
        .then_some(species_cpu);
    let input = CsrInput {
        n_nodes,
        edges: edges_cpu,
        positions: Some(positions_cpu),
        node_physics,
        edge_physics,
        species,
    };
    match layout.init_with_device_csr(device, queue, &input, positions_buf) {
        Ok(()) => Ok(()),
        Err(e) if e == "this layout has no CSR ingest path" => {
            let graph = build_topology_graph(positions_cpu, edges_cpu);
            layout.init_with_device(device, queue, &graph, positions_buf)
        }
        Err(e) => Err(e),
    }
}

fn uniform_entry(binding: u32, vis: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: vis,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn ro_storage_entry(binding: u32, vis: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: vis,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn rw_storage_entry(binding: u32, vis: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: vis,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: false },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn bg_entry(binding: u32, buf: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buf.as_entire_binding(),
    }
}

// --- RenderHost --------------------------------------------------------------

/// The app background the pass clears to. #0a0a0a, matching the old
/// Canvas2D fill and the workspace theme. Stored as sRGB components;
/// converted to linear when the surface format is *-srgb (the usual
/// case — format selection below prefers sRGB like the standalone
/// egui-era Renderer did).
const CLEAR_SRGB: [f64; 3] = [10.0 / 255.0, 10.0 / 255.0, 10.0 / 255.0];

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Owns everything eframe used to: instance, surface (from the app's
/// `<canvas>`), device/queue, surface configuration — plus the ported
/// [`GraphPipelines`]. One per mounted graph canvas; rebuilt when the
/// panel remounts (Dioxus recreates the canvas element).
pub struct RenderHost {
    canvas: web_sys::HtmlCanvasElement,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    redraw: bool,
    pub pipes: GraphPipelines,
}

impl RenderHost {
    /// Create the full wgpu stack against `canvas` and upload `graph`.
    ///
    /// WebGPU only — no WebGL fallback — matching the egui app (eframe
    /// was configured with the WebGPU backend; the renderer's compute
    /// layout requires real storage buffers anyway).
    pub async fn new(
        canvas: web_sys::HtmlCanvasElement,
        graph: GraphData,
    ) -> Result<Self, String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (canvas, graph);
            return Err("RenderHost requires a wasm32 WebGPU canvas target".to_string());
        }

        #[cfg(target_arch = "wasm32")]
        {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: wgpu::Backends::BROWSER_WEBGPU,
                ..Default::default()
            });
            let surface = instance
                .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
                .map_err(|e| format!("create_surface: {e}"))?;

            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                })
                .await
                .ok_or_else(|| "no compatible WebGPU adapter".to_string())?;

            // Start from the force engine's limits (adapter-sized storage
            // buffer / buffer size so the position and CSR buffers are not
            // capped at WebGPU's 128 MiB / 256 MiB defaults — see
            // `graph_layouts::gpu_force_device_limits`), then bump the
            // per-stage storage-buffer count for the renderer's own pipelines.
            // Chrome's WebGPU default cap is 10; request 14 minimum, capped at
            // the adapter-reported max so we never ask for more than the
            // hardware can serve.
            let adapter_limits = adapter.limits();
            let mut limits = graph_layouts::gpu_force_device_limits(&adapter_limits);
            limits.max_storage_buffers_per_shader_stage = limits
                .max_storage_buffers_per_shader_stage
                .max(14)
                .min(adapter_limits.max_storage_buffers_per_shader_stage);

            let (device, queue) = adapter
                .request_device(
                    &wgpu::DeviceDescriptor {
                        label: Some("jump-cannon-ui device"),
                        required_features: wgpu::Features::empty(),
                        required_limits: limits,
                        memory_hints: wgpu::MemoryHints::default(),
                    },
                    None,
                )
                .await
                .map_err(|e| format!("request_device: {e}"))?;

            // WebGPU validation errors don't panic — they kill rendering
            // silently (black canvas, app otherwise alive). Route them through
            // tracing so they're visible in the console at WARN level.
            device.on_uncaptured_error(Box::new(|e| {
                tracing::error!("[render] wgpu uncaptured error: {e}");
            }));

            let caps = surface.get_capabilities(&adapter);
            let format = caps
                .formats
                .iter()
                .copied()
                .find(|f| f.is_srgb())
                .unwrap_or(caps.formats[0]);
            let (width, height) = Self::physical_size(&canvas);
            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: width.max(1),
                height: height.max(1),
                present_mode: caps.present_modes[0],
                desired_maximum_frame_latency: 2,
                alpha_mode: caps.alpha_modes[0],
                view_formats: vec![],
            };
            surface.configure(&device, &config);

            let mut pipes = GraphPipelines::new(&device, format);
            pipes.load(&device, &queue, graph)?;

            Ok(Self {
                canvas,
                surface,
                device,
                queue,
                config,
                redraw: true,
                pipes,
            })
        }
    }

    /// True while the canvas this host was built against is still in the
    /// document. When Dioxus unmounts the Graph panel the element detaches
    /// and rendering must stop (the surface points at the dead element).
    pub fn canvas_attached(&self) -> bool {
        self.canvas.is_connected()
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }
    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Split borrow: mutable pipelines + the queue they write through.
    /// (wgpu 23's `Queue` isn't `Clone`, so callers that mutate GPU
    /// buffers need both halves from one `&mut self`.)
    pub fn pipes_and_queue(&mut self) -> (&mut GraphPipelines, &wgpu::Queue) {
        (&mut self.pipes, &self.queue)
    }

    /// Split borrow for callers that also need the device (e.g. the Style
    /// panel's `set_region_map`, which may recreate the palette buffer).
    pub fn pipes_queue_device(
        &mut self,
    ) -> (&mut GraphPipelines, &wgpu::Queue, &wgpu::Device) {
        (&mut self.pipes, &self.queue, &self.device)
    }

    /// Layout-panel entry points — `GraphPipelines` needs the device and/or
    /// queue alongside `&mut self.pipes`, which `with_host` callers can't
    /// split-borrow themselves (the fields are private to this module).
    pub fn swap_physics_layout(&mut self, layout: Box<dyn DynPhysicsLayout>) {
        self.pipes
            .swap_physics_layout(&self.device, &self.queue, layout);
    }

    /// Set the per-node particle species mirror (amphiphile engine input).
    pub fn set_species(&mut self, species: &[Species]) {
        self.pipes.set_species(&self.queue, species);
    }

    pub fn run_static_solve(
        &mut self,
        layout: &dyn DynStaticLayout,
        settings: &serde_json::Value,
    ) -> Result<(), String> {
        self.pipes.run_static_solve(&self.queue, layout, settings)
    }

    /// Seed/scrub path: write a full position set into the live buffer
    /// (re-initialising any active physics layout from it).
    pub fn apply_positions(&mut self, positions: &[f32]) -> Result<(), String> {
        self.pipes
            .set_positions(&self.device, &self.queue, positions)
    }

    pub(super) fn invalidate(&mut self) {
        self.redraw = true;
    }

    /// Canvas client (logical/CSS px) size.
    pub fn logical_size(&self) -> (f32, f32) {
        (
            self.canvas.client_width() as f32,
            self.canvas.client_height() as f32,
        )
    }

    fn physical_size(canvas: &web_sys::HtmlCanvasElement) -> (u32, u32) {
        let dpr = web_sys::window()
            .map(|w| w.device_pixel_ratio())
            .unwrap_or(1.0)
            .max(0.5);
        let w = (canvas.client_width() as f64 * dpr).round().max(0.0) as u32;
        let h = (canvas.client_height() as f64 * dpr).round().max(0.0) as u32;
        (w, h)
    }

    /// One full frame: resize-check → compute + uniform writes (the old
    /// `prepare()`) → render pass with edge-then-node draws (the old
    /// `paint()`) → submit + present.
    pub fn frame(&mut self) -> bool {
        if !self.canvas_attached() {
            self.redraw = true;
            return false;
        }
        let (pw, ph) = Self::physical_size(&self.canvas);
        if pw < 4 || ph < 4 {
            self.redraw = true;
            return false;
        }
        // Keep the canvas backing store at device-pixel resolution (CSS
        // scales it back down to the client rect).
        if self.canvas.width() != pw {
            self.redraw = true;
            self.canvas.set_width(pw);
        }
        if self.canvas.height() != ph {
            self.redraw = true;
            self.canvas.set_height(ph);
        }
        if self.config.width != pw || self.config.height != ph {
            self.redraw = true;
            self.config.width = pw;
            self.config.height = ph;
            self.surface.configure(&self.device, &self.config);
        }

        // `screen` is in logical px (see GraphPipelines::screen_px docs):
        // node radii / edge widths are DPI-independent, and raycast math
        // shares the same units as mouse-event coordinates.
        let (lw, lh) = self.logical_size();
        let screen = [lw.max(1.0), lh.max(1.0)];
        if !self.redraw && self.pipes.screen_px == screen {
            let busy = self.pipes.buffers.as_ref().is_some_and(|b| {
                (self.pipes.sim_running && b.layout.as_ref().is_some_and(|l| !l.is_halted()))
                    || b.positions_dirty
                    || !matches!(b.positions_readback.lock().as_deref(), Ok(PositionsReadbackState::Idle))
            });
            if !busy {
                return false;
            }
        }
        // Leave invalidated until presentation succeeds, including after surface loss.
        self.redraw = true;
        self.pipes.set_screen(screen);

        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost) | Err(wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return false;
            }
            Err(e) => {
                tracing::warn!("[render] get_current_texture: {e}");
                return false;
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("graph frame"),
            });

        // prepare(): compute dispatch + readback driving + uniforms + edge cull.
        self.pipes.compute_step(&self.device, &self.queue, &mut encoder);
        self.pipes.write_uniforms(&self.queue, screen);
        self.pipes.cull_edges(&self.queue, &mut encoder);

        // paint(): edges before nodes (no depth attachment — see module docs).
        {
            let to_clear = |c: f64| {
                if self.config.format.is_srgb() {
                    srgb_to_linear(c)
                } else {
                    c
                }
            };
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("graph pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: to_clear(CLEAR_SRGB[0]),
                            g: to_clear(CLEAR_SRGB[1]),
                            b: to_clear(CLEAR_SRGB[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            self.pipes.draw(&mut rpass);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        frame.present();
        self.redraw = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_uniform_is_112_bytes_and_16b_aligned() {
        assert_eq!(std::mem::size_of::<EffectsUniform>(), 112);
        assert_eq!(std::mem::size_of::<EffectsUniform>() % 16, 0);
    }

    #[test]
    fn node_degrees_counts_incident_edges() {
        let edges = [0, 1, 0, 2, 1, 2, 0, 3];
        assert_eq!(compute_node_degrees(4, &edges), vec![3, 2, 2, 1]);
        assert_eq!(compute_node_degrees(0, &[]), vec![0]);
    }

    #[test]
    fn edge_lod_inactive_for_small_graphs() {
        let p = compute_edge_lod(49_999, 1.5, true);
        assert_eq!(p.alpha, 1.0);
        assert_eq!(p.keep, 1.0);
        assert_eq!(p.hub_budget, 0.0);
    }

    #[test]
    fn edge_lod_zoomed_in_keeps_all_edges() {
        let p = compute_edge_lod(250_000, 0.2, true);
        assert_eq!(p.alpha, 1.0);
        assert_eq!(p.keep, 1.0);
        assert_eq!(p.hub_budget, 0.0);
    }

    #[test]
    fn edge_lod_overview_running_vs_paused_and_smooth() {
        let near = compute_edge_lod(250_000, 0.25, true);
        let mid = compute_edge_lod(250_000, 0.475, true);
        let far = compute_edge_lod(250_000, 1.0, true);
        assert!(near.keep > mid.keep && mid.keep > far.keep);
        assert!(near.alpha > mid.alpha && mid.alpha > far.alpha);
        assert!((far.keep - 0.1).abs() < 1e-4);
        assert!(far.hub_budget > 0.0 && far.hub_budget <= 24.0 + 1e-4);

        let paused_far = compute_edge_lod(250_000, 1.0, false);
        assert_eq!(paused_far.alpha, 1.0);
        assert!(paused_far.keep > far.keep);
        assert!((paused_far.hub_budget - 64.0).abs() < 1e-4);
    }

    #[test]
    fn hub_fan_factors_fade_and_thin_above_threshold() {
        assert_eq!(hub_fan_factors(64, 64.0), (1.0, 1.0));
        let (fade, keep) = hub_fan_factors(256, 64.0);
        assert!((fade - 0.5).abs() < 1e-5);
        assert!((keep - 0.25).abs() < 1e-5);
        let (_, keep_extreme) = hub_fan_factors(10_000, 24.0);
        assert!((keep_extreme - HUB_MIN_KEEP_RATIO).abs() < 1e-5);
    }

    #[test]
    fn draw_indirect_args_layout_matches_webgpu_spec() {
        assert_eq!(std::mem::size_of::<DrawIndirectArgs>(), 16);
        assert_eq!(std::mem::align_of::<DrawIndirectArgs>(), 4);
        let args = DrawIndirectArgs::empty_quads();
        assert_eq!(bytemuck::bytes_of(&args).len(), 16);
        assert_eq!(args.vertex_count, 4);
        assert_eq!(args.instance_count, 0);
        assert_eq!(args.first_vertex, 0);
        assert_eq!(args.first_instance, 0);
    }

    #[test]
    fn edge_cull_params_layout_is_16_byte_aligned() {
        assert_eq!(std::mem::size_of::<EdgeCullParams>(), 16);
        assert_eq!(std::mem::size_of::<EdgeCullParams>() % 16, 0);
    }

    #[test]
    fn edge_cull_workgroup_dispatch_math() {
        assert_eq!(edge_cull_workgroups(0), 0);
        assert_eq!(edge_cull_workgroups(1), 1);
        assert_eq!(edge_cull_workgroups(64), 1);
        assert_eq!(edge_cull_workgroups(65), 2);
        assert_eq!(edge_cull_workgroups(100_000), (100_000 + 63) / 64);

        assert_eq!(edge_cull_dispatch_dims(0), (0, 1));
        assert_eq!(edge_cull_dispatch_dims(64), (1, 1));
        assert_eq!(edge_cull_dispatch_dims(65_535 * 64), (65_535, 1));
        assert_eq!(edge_cull_dispatch_dims(65_535 * 64 + 1), (65_535, 2));
    }
}
