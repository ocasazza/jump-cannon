// Edge shader. Indexes into the same `positions` storage buffer the
// node shader reads from, so when the compute force-sim moves a node
// the edges automatically follow — no per-frame CPU rebuild of the
// edge vertex buffer.
//
// Each edge instance is a four-vertex triangle strip of constant pixel width.
//
// Layout:
//   group(0) binding(0)  uniform CameraUniform
//   group(0) binding(1)  uniform EffectsUniform
//   group(0) binding(2)  storage<read> array<vec3<f32>>  positions (vec3+pad)
//   group(0) binding(3)  storage<read> array<vec2<u32>>  edges (src,tgt)
//   group(0) binding(4)  storage<read> array<f32>        dim_alpha
//   group(0) binding(5)  storage<read> array<vec4<f32>>  edge_colors
//   group(0) binding(6)  storage<read> array<u32>        node_degree

struct CameraUniform {
    view_proj:  mat4x4<f32>,
    view:       mat4x4<f32>,
    cam_pos:    vec3<f32>,
    proj_scale: f32,  // vertical NDC-per-world-unit scale of the projection
    screen:     vec2<f32>,
    _pad1:      vec2<f32>,
};
// Layout mirrors the Rust `EffectsUniform` byte-for-byte. Keep in sync
// with pipelines.rs and node.wgsl.
struct EffectsUniform {
    focus_depth:           f32,  // view-space radial focal distance
    focus_thickness:       f32,  // sharp band full width (view-space)
    cursor_radius_visual:  f32,
    aperture:              f32,
    max_coc:               f32,
    edge_alpha_mul:        f32,
    edge_dist_min:         f32,
    edge_dist_max:         f32,
    edge_color:            vec4<f32>,
    edge_min_transparency: f32,
    edge_width:            f32,   // pixels — fat-line half-width × 2
    edge_fade_floor:       f32,   // long-distance asymptotic alpha floor
    shader_intensity:      f32,   // post-process visual-intensity scalar
    fog_start:             f32,
    fog_end:               f32,
    fog_strength:          f32,
    clip_near:             f32,
    clip_far:              f32,
    focus_attr_center:     f32,
    edge_lod_alpha:        f32,   // smooth overview/running LOD alpha multiplier [0,1]
    edge_lod_keep:         f32,   // deterministic keep probability for overview LOD [0,1]
    flags:                 u32,
    hovered_node:          u32,   // u32::MAX = no hover
    hovered_edge:          u32,   // u32::MAX = no edge hover
    edge_hub_budget:       f32,   // max target edges per hub at current zoom (0 = disabled)
};
// Keep in sync with FLAG_* in pipelines.rs.
const FLAG_DOF:          u32 = 1u;
const FLAG_FOG:          u32 = 2u;
const FLAG_CLIP:         u32 = 4u;
const FLAG_ATTR:         u32 = 8u;
const FLAG_ORTHO:        u32 = 16u;
const FLAG_FOCUS_ACTIVE: u32 = 32u;

const HUB_DEGREE_THRESHOLD: f32 = 64.0;
const HUB_MIN_KEEP_RATIO:   f32 = 0.05;

@group(0) @binding(0) var<uniform> camera:  CameraUniform;
@group(0) @binding(1) var<uniform> effects: EffectsUniform;
@group(0) @binding(2) var<storage, read> positions:   array<vec3<f32>>;
@group(0) @binding(3) var<storage, read> edges:       array<vec2<u32>>;
@group(0) @binding(4) var<storage, read> dim_alpha:   array<f32>;
@group(0) @binding(5) var<storage, read> edge_colors: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> node_degree: array<u32>;

struct VertexOutput {
    @builtin(position) clip_pos:  vec4<f32>,
    @location(0)       view_dist: f32,
    @location(1) @interpolate(flat) color: vec4<f32>,
};

fn culled_vertex() -> VertexOutput {
    var out: VertexOutput;
    out.clip_pos = vec4<f32>(2.0, 2.0, 2.0, 1.0);
    out.view_dist = 0.0;
    out.color = vec4<f32>(0.0);
    return out;
}

// PCG-RXS-M-XS hash mapped to [0, 1) for deterministic, flicker-free thinning.
fn edge_hash01(idx: u32) -> f32 {
    var x = idx * 747796405u + 2891336453u;
    x = ((x >> ((x >> 28u) + 4u)) ^ x) * 277803737u;
    x = (x >> 22u) ^ x;
    return f32(x & 0x00FFFFFFu) * (1.0 / 16777216.0);
}

@vertex
fn vs_main(@builtin(vertex_index) corner: u32, @builtin(instance_index) edge_idx: u32) -> VertexOutput {
    // Early-cull hidden or zero-alpha edges before any vertex loads or transforms.
    let edge_color = edge_colors[edge_idx];
    if (effects.edge_alpha_mul < 1.0e-4 || effects.shader_intensity < 1.0e-4 || edge_color.a < 1.0e-4) {
        return culled_vertex();
    }

    let edge = edges[edge_idx];
    let d_s = dim_alpha[edge.x];
    let d_t = dim_alpha[edge.y];
    if (d_s < 0.001 || d_t < 0.001) {
        return culled_vertex();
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

    let is_hovered = (effects.hovered_edge != 0xFFFFFFFFu) && (edge_idx == effects.hovered_edge);
    let is_node_hovered = (effects.hovered_node != 0xFFFFFFFFu)
        && (edge.x == effects.hovered_node || edge.y == effects.hovered_node);
    let is_focused = is_hovered || is_node_hovered
        || (((effects.flags & FLAG_FOCUS_ACTIVE) != 0u) && (focus_mul > 0.9));

    // Overview LOD and hub-fan thinning/fading (bypassed for focused/hovered edges).
    var hub_fade = 1.0;
    var lod_alpha = 1.0;
    if (!is_focused) {
        if (effects.edge_lod_keep < 0.999 && edge_hash01(edge_idx) > effects.edge_lod_keep) {
            return culled_vertex();
        }
        lod_alpha = effects.edge_lod_alpha;
        if (lod_alpha < 1.0e-4) {
            return culled_vertex();
        }

        let max_deg = f32(max(node_degree[edge.x], node_degree[edge.y]));
        if (max_deg > HUB_DEGREE_THRESHOLD) {
            hub_fade = 1.0 / sqrt(max_deg / HUB_DEGREE_THRESHOLD);
            if (effects.edge_hub_budget > 0.0) {
                let keep_prob = clamp(effects.edge_hub_budget / max_deg, HUB_MIN_KEEP_RATIO, 1.0);
                if (keep_prob < 0.999 && edge_hash01(edge_idx ^ 0x9E3779B9u) > keep_prob) {
                    return culled_vertex();
                }
            }
        }
    }

    let p_src = positions[edge.x];
    let p_tgt = positions[edge.y];

    let clip_src = camera.view_proj * vec4<f32>(p_src, 1.0);
    let clip_tgt = camera.view_proj * vec4<f32>(p_tgt, 1.0);

    // Frustum cull: both endpoints behind camera or outside the same clip plane.
    if ((clip_src.w <= 0.0 && clip_tgt.w <= 0.0)
        || (clip_src.x < -clip_src.w && clip_tgt.x < -clip_tgt.w)
        || (clip_src.x >  clip_src.w && clip_tgt.x >  clip_tgt.w)
        || (clip_src.y < -clip_src.w && clip_tgt.y < -clip_tgt.w)
        || (clip_src.y >  clip_src.w && clip_tgt.y >  clip_tgt.w)
        || (clip_src.z < 0.0 && clip_tgt.z < 0.0)
        || (clip_src.z > clip_src.w && clip_tgt.z > clip_tgt.w))
    {
        return culled_vertex();
    }

    let w_src = max(clip_src.w, 1e-3);
    let w_tgt = max(clip_tgt.w, 1e-3);
    let ndc_src = clip_src.xy / w_src;
    let ndc_tgt = clip_tgt.xy / w_tgt;
    let dir_raw = ndc_tgt - ndc_src;

    // Sub-pixel cull when both endpoints are in front of the camera.
    if (!is_hovered && clip_src.w > 0.0 && clip_tgt.w > 0.0) {
        let screen_delta = dir_raw * camera.screen * 0.5;
        if (dot(screen_delta, screen_delta) < 0.25) {
            return culled_vertex();
        }
    }

    // Per-edge constant shading hoisted out of fs_main.
    let edge_len = length(p_tgt - p_src);
    let dist_min = effects.edge_dist_min;
    let dist_max = effects.edge_dist_max;
    let span1 = max(dist_max - dist_min, 0.001);
    let t1 = clamp((edge_len - dist_min) / span1, 0.0, 1.0);
    let near_vis = mix(1.0, effects.edge_min_transparency, t1);

    let span2 = max(dist_max * 4.0, 0.001);
    let t2 = clamp((edge_len - dist_max) / span2, 0.0, 1.0);
    let s2 = t2 * t2 * (3.0 - 2.0 * t2);
    let mid_vis = mix(effects.edge_min_transparency, effects.edge_fade_floor, s2);

    let tail_start = dist_max * 5.0;
    let r = max((edge_len - tail_start) / max(dist_max, 0.001), 0.0);
    let tail_factor = 1.0 / (1.0 + r);
    let tail_vis = effects.edge_fade_floor * tail_factor
                 + effects.edge_fade_floor * (1.0 - tail_factor) * 0.5;

    let in_near = f32(edge_len <= dist_max);
    let in_mid  = f32((edge_len > dist_max) && (edge_len <= tail_start));
    let in_tail = f32(edge_len > tail_start);
    let visibility = in_near * near_vis + in_mid * mid_vis + in_tail * tail_vis;

    var coc = 0.0;
    if ((effects.flags & FLAG_DOF) != 0u) {
        let p_mid = 0.5 * (p_src + p_tgt);
        let mid_view = camera.view * vec4<f32>(p_mid, 1.0);
        let mid_dist = -mid_view.z;
        let dz = abs(mid_dist - effects.focus_depth);
        let half_t = max(effects.focus_thickness * 0.5, 0.001);
        let err = max(dz - half_t, 0.0);
        var coc_px = effects.aperture * err * camera.proj_scale * camera.screen.y * 0.5;
        if ((effects.flags & FLAG_ORTHO) == 0u) {
            coc_px = coc_px / max(mid_dist, 1.0);
        }
        coc = min(coc_px, effects.max_coc);
    }
    let focus_atten = 1.0 / (1.0 + coc * 0.05);

    var base_rgb = edge_color.rgb;
    var alpha = edge_color.a * effects.edge_alpha_mul
              * visibility * focus_atten * focus_mul
              * hub_fade * lod_alpha
              * effects.shader_intensity;
    if (is_hovered) {
        base_rgb = mix(base_rgb, vec3<f32>(1.0, 1.0, 1.0), 0.5);
        alpha = 1.0;
    }
    if (alpha < 1.0e-4) {
        return culled_vertex();
    }

    // tgt-, tgt+, src-, src+: the shared diagonal runs from tgt+ to src-.
    let endpoint = corner < 2u;
    let side = (corner & 1u) != 0u;
    let clip_p = select(clip_src, clip_tgt, endpoint);
    let w_p = max(clip_p.w, 1e-3);

    var view_dist = 0.0;
    if ((effects.flags & (FLAG_CLIP | FLAG_FOG)) != 0u) {
        let p = select(p_src, p_tgt, endpoint);
        let view_pos = camera.view * vec4<f32>(p, 1.0);
        view_dist = -view_pos.z;
    }

    let dlen = max(length(dir_raw), 1e-4);
    let dir = dir_raw / dlen;
    var perp = vec2<f32>(-dir.y, dir.x);
    let aspect = camera.screen.x / max(camera.screen.y, 1.0);
    perp.x = perp.x / aspect;
    let half_w_px = max(effects.edge_width, 0.0) * 0.5;
    let half_w_ndc = vec2<f32>(
        2.0 * half_w_px / max(camera.screen.x, 1.0),
        2.0 * half_w_px / max(camera.screen.y, 1.0),
    );
    let signed = select(-1.0, 1.0, side);
    let offset_ndc = perp * vec2<f32>(half_w_ndc.x * aspect, half_w_ndc.y) * signed;
    let w_ok = (clip_src.w > 0.0) && (clip_tgt.w > 0.0) && (clip_p.w > 0.0);
    let off_xy = select(vec2<f32>(0.0, 0.0), offset_ndc, w_ok);
    let clip_offset = vec4<f32>(off_xy.x * w_p, off_xy.y * w_p, 0.0, 0.0);

    var out: VertexOutput;
    out.clip_pos = clip_p + clip_offset;
    out.view_dist = view_dist;
    out.color = vec4<f32>(base_rgb, alpha);
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    if ((effects.flags & FLAG_CLIP) != 0u) {
        if (in.view_dist < effects.clip_near || in.view_dist > effects.clip_far) {
            discard;
        }
    }

    var col = in.color;
    if ((effects.flags & FLAG_FOG) != 0u) {
        let f = smoothstep(effects.fog_start, effects.fog_end, in.view_dist)
              * effects.fog_strength;
        let fog_mul = 1.0 - clamp(f, 0.0, 1.0);
        col = vec4<f32>(col.rgb * fog_mul, col.a * fog_mul);
    }
    return col;
}
