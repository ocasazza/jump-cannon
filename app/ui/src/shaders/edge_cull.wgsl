// 1-pass GPU compute edge culler. Writes surviving edge indices into
// `visible_edges` and atomically increments `indirect_args.instance_count`
// for `rpass.draw_indirect`.

struct CameraUniform {
    view_proj:  mat4x4<f32>,
    view:       mat4x4<f32>,
    cam_pos:    vec3<f32>,
    proj_scale: f32,
    screen:     vec2<f32>,
    _pad1:      vec2<f32>,
};

// Layout mirrors the Rust `EffectsUniform` byte-for-byte. Keep in sync
// with pipelines.rs, node.wgsl, and edge.wgsl.
struct EffectsUniform {
    focus_depth:           f32,
    focus_thickness:       f32,
    cursor_radius_visual:  f32,
    aperture:              f32,
    max_coc:               f32,
    edge_alpha_mul:        f32,
    edge_dist_min:         f32,
    edge_dist_max:         f32,
    edge_color:            vec4<f32>,
    edge_min_transparency: f32,
    edge_width:            f32,
    edge_fade_floor:       f32,
    shader_intensity:      f32,
    fog_start:             f32,
    fog_end:               f32,
    fog_strength:          f32,
    clip_near:             f32,
    clip_far:              f32,
    focus_attr_center:     f32,
    edge_lod_alpha:        f32,
    edge_lod_keep:         f32,
    flags:                 u32,
    hovered_node:          u32,
    hovered_edge:          u32,
    edge_hub_budget:       f32,
};

struct EdgeCullParams {
    n_edges: u32,
    min_px:  f32,
    _pad:    vec2<u32>,
};

struct DrawIndirectArgs {
    vertex_count:   u32,
    instance_count: atomic<u32>,
    first_vertex:   u32,
    first_instance: u32,
};

const FLAG_CLIP:         u32 = 4u;
const FLAG_FOCUS_ACTIVE: u32 = 32u;

const HUB_DEGREE_THRESHOLD: f32 = 64.0;
const HUB_MIN_KEEP_RATIO:   f32 = 0.05;

@group(0) @binding(0) var<uniform> camera:        CameraUniform;
@group(0) @binding(1) var<uniform> effects:       EffectsUniform;
@group(0) @binding(2) var<uniform> cull:          EdgeCullParams;
@group(0) @binding(3) var<storage, read> positions:    array<vec3<f32>>;
@group(0) @binding(4) var<storage, read> edges:        array<vec2<u32>>;
@group(0) @binding(5) var<storage, read> dim_alpha:    array<f32>;
@group(0) @binding(6) var<storage, read> edge_colors:  array<vec4<f32>>;
@group(0) @binding(7) var<storage, read> node_degrees: array<u32>;
@group(0) @binding(8) var<storage, read_write> visible_edges: array<u32>;
@group(0) @binding(9) var<storage, read_write> indirect_args: DrawIndirectArgs;

// PCG-RXS-M-XS hash mapped to [0, 1) for deterministic, flicker-free thinning.
fn edge_hash01(idx: u32) -> f32 {
    var x = idx * 747796405u + 2891336453u;
    x = ((x >> ((x >> 28u) + 4u)) ^ x) * 277803737u;
    x = (x >> 22u) ^ x;
    return f32(x & 0x00FFFFFFu) * (1.0 / 16777216.0);
}

@compute @workgroup_size(64)
fn cs_main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) num_wg: vec3<u32>,
) {
    let edge_idx = gid.x + gid.y * (num_wg.x * 64u);
    if (edge_idx >= cull.n_edges) {
        return;
    }

    let edge = edges[edge_idx];
    let d_s = dim_alpha[edge.x];
    let d_t = dim_alpha[edge.y];
    // Filtered-out endpoints always reject the edge.
    if (d_s < 0.001 || d_t < 0.001) {
        return;
    }

    let is_hovered = (effects.hovered_edge != 0xFFFFFFFFu)
                  && (edge_idx == effects.hovered_edge);

    // Hidden edge kinds (alpha == 0) are always culled; global opacity gates
    // non-hovered edges.
    let tint_a = edge_colors[edge_idx].a;
    if (tint_a < 1.0e-4 || (!is_hovered && (effects.edge_alpha_mul < 1.0e-4 || effects.shader_intensity < 1.0e-4))) {
        return;
    }

    let s_in = d_s >= 0.999;
    let t_in = d_t >= 0.999;
    var focus_mul: f32 = 1.0;
    if (s_in && t_in) {
        focus_mul = 1.0;
    } else if (s_in || t_in) {
        focus_mul = 0.6;
    } else {
        focus_mul = min(d_s, d_t);
    }

    let is_node_hovered = (effects.hovered_node != 0xFFFFFFFFu)
        && (edge.x == effects.hovered_node || edge.y == effects.hovered_node);
    let is_focused = is_hovered || is_node_hovered
        || (((effects.flags & FLAG_FOCUS_ACTIVE) != 0u) && (focus_mul > 0.9));

    // Overview LOD and hub-fan thinning (bypassed for focused/hovered edges).
    if (!is_focused) {
        if (effects.edge_lod_alpha < 1.0e-4) {
            return;
        }
        if (effects.edge_lod_keep < 0.999 && edge_hash01(edge_idx) > effects.edge_lod_keep) {
            return;
        }
        let max_deg = f32(max(node_degrees[edge.x], node_degrees[edge.y]));
        if (max_deg > HUB_DEGREE_THRESHOLD && effects.edge_hub_budget > 0.0) {
            let keep_prob = clamp(effects.edge_hub_budget / max_deg, HUB_MIN_KEEP_RATIO, 1.0);
            if (keep_prob < 0.999 && edge_hash01(edge_idx ^ 0x9E3779B9u) > keep_prob) {
                return;
            }
        }
    }

    let p_src = positions[edge.x];
    let p_tgt = positions[edge.y];

    // Clipping slab rejection when both endpoints sit outside the same plane.
    if ((effects.flags & FLAG_CLIP) != 0u) {
        let vs_z = -(camera.view * vec4<f32>(p_src, 1.0)).z;
        let vt_z = -(camera.view * vec4<f32>(p_tgt, 1.0)).z;
        if ((vs_z < effects.clip_near && vt_z < effects.clip_near)
         || (vs_z > effects.clip_far  && vt_z > effects.clip_far)) {
            return;
        }
    }

    // 6-plane homogeneous clip-space frustum cull with fat-line guard band.
    let clip_src = camera.view_proj * vec4<f32>(p_src, 1.0);
    let clip_tgt = camera.view_proj * vec4<f32>(p_tgt, 1.0);
    if (clip_src.w <= 0.0 && clip_tgt.w <= 0.0) {
        return;
    }
    let min_dim = max(min(camera.screen.x, camera.screen.y), 1.0);
    let pad = 1.0 + max(effects.edge_width, 2.0) / min_dim;
    let ws = clip_src.w * pad;
    let wt = clip_tgt.w * pad;
    if ((clip_src.x < -ws && clip_tgt.x < -wt)
     || (clip_src.x >  ws && clip_tgt.x >  wt)
     || (clip_src.y < -ws && clip_tgt.y < -wt)
     || (clip_src.y >  ws && clip_tgt.y >  wt)
     || (clip_src.z <  0.0 && clip_tgt.z <  0.0)
     || (clip_src.z > clip_src.w && clip_tgt.z > clip_tgt.w)) {
        return;
    }

    // Sub-pixel rejection when both endpoints are in front of the camera.
    if (!is_hovered && clip_src.w > 1.0e-4 && clip_tgt.w > 1.0e-4) {
        let ndc_src = clip_src.xy / clip_src.w;
        let ndc_tgt = clip_tgt.xy / clip_tgt.w;
        let delta_px = (ndc_tgt - ndc_src) * camera.screen * 0.5;
        if (dot(delta_px, delta_px) < cull.min_px * cull.min_px) {
            return;
        }
    }

    let slot = atomicAdd(&indirect_args.instance_count, 1u);
    visible_edges[slot] = edge_idx;
}
