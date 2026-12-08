// Blends the last two streamed layout frames into the live positions buffer.

struct Params {
    n: u32,
    t: f32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> prev_pos: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> next_pos: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> positions: array<vec4<f32>>;

@compute @workgroup_size(256)
fn cs_main(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if (i >= params.n) {
        return;
    }
    positions[i] = mix(prev_pos[i], next_pos[i], params.t);
}
