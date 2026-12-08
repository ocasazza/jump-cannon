//! Smooth playback of streamed layout frames.
//!
//! The remote layout stream arrives at a few frames per second. Each frame
//! becomes the `next` target; the positions on screen when it arrived become
//! `prev`; every render frame a compute pass writes `mix(prev, next, t)` into
//! the live positions buffer, with `t` spanning the measured frame interval.

/// Interval assumed before two frames have arrived (the server's 4 fps cap).
const DEFAULT_INTERVAL_MS: f64 = 250.0;
const MIN_INTERVAL_MS: f64 = 16.0;
/// A stalled stream must not stretch the next tween into a slow crawl.
const MAX_INTERVAL_MS: f64 = 1000.0;
const WORKGROUP: u32 = 256;

/// Tween timing: when the current frame arrived and how long it should take
/// to reach it, smoothed over recent arrival gaps.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InterpClock {
    start_ms: f64,
    interval_ms: f64,
    last_arrival_ms: Option<f64>,
    active: bool,
}

impl Default for InterpClock {
    fn default() -> Self {
        Self {
            start_ms: 0.0,
            interval_ms: DEFAULT_INTERVAL_MS,
            last_arrival_ms: None,
            active: false,
        }
    }
}

impl InterpClock {
    /// Record a frame arrival and restart the tween toward it.
    pub(crate) fn arrive(&mut self, now_ms: f64) {
        if let Some(last) = self.last_arrival_ms {
            let gap = (now_ms - last).clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
            self.interval_ms = 0.5 * self.interval_ms + 0.5 * gap;
        }
        self.last_arrival_ms = Some(now_ms);
        self.start_ms = now_ms;
        self.active = true;
    }

    /// Blend factor for `now_ms`; reaching 1 ends the tween.
    pub(crate) fn advance(&mut self, now_ms: f64) -> f32 {
        let t = ((now_ms - self.start_ms) / self.interval_ms).clamp(0.0, 1.0) as f32;
        if t >= 1.0 {
            self.active = false;
        }
        t
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    n: u32,
    t: f32,
    _pad: [u32; 2],
}

struct InterpGpu {
    n: u32,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    prev: wgpu::Buffer,
    next: wgpu::Buffer,
}

impl InterpGpu {
    fn new(device: &wgpu::Device, n: u32) -> Self {
        let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stream lerp bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                storage(1, true),
                storage(2, true),
                storage(3, false),
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stream_lerp.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/stream_lerp.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stream lerp pipeline layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("stream lerp pipeline"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label, size, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let size = u64::from(n) * 16;
        let store = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
        Self {
            n,
            pipeline,
            layout,
            params: buffer(
                "stream lerp params",
                std::mem::size_of::<Params>() as u64,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            ),
            prev: buffer("stream lerp prev", size, store),
            next: buffer("stream lerp next", size, store),
        }
    }
}

/// Per-layout playback state for one remote stream.
#[derive(Default)]
pub(crate) struct StreamInterp {
    gpu: Option<InterpGpu>,
    /// Contents of the `next` buffer (vec4 stride).
    uploaded: Vec<f32>,
    clock: InterpClock,
}

impl StreamInterp {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn is_active(&self) -> bool {
        self.clock.is_active()
    }

    /// Start a tween from what `positions` shows now toward `next`
    /// (`n * 4` floats, vec4 stride).
    pub(crate) fn push(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        positions: &wgpu::Buffer,
        next: Vec<f32>,
        now_ms: f64,
    ) {
        let n = (next.len() / 4) as u32;
        if n == 0 {
            return;
        }
        if self.gpu.as_ref().map(|g| g.n) != Some(n) {
            self.gpu = Some(InterpGpu::new(device, n));
            self.uploaded.clear();
        }
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        encoder.copy_buffer_to_buffer(positions, 0, &gpu.prev, 0, u64::from(n) * 16);
        upload_changed(queue, &gpu.next, &mut self.uploaded, next);
        self.clock.arrive(now_ms);
    }

    /// Write this render frame's blend into `positions`; no-op once the
    /// tween has reached its target.
    pub(crate) fn advance(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        positions: &wgpu::Buffer,
        now_ms: f64,
    ) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        if !self.clock.is_active() {
            return;
        }
        let t = self.clock.advance(now_ms);
        let params = Params { n: gpu.n, t, _pad: [0; 2] };
        queue.write_buffer(&gpu.params, 0, bytemuck::bytes_of(&params));
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stream lerp bg"),
            layout: &gpu.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: gpu.params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: gpu.prev.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: gpu.next.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: positions.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("stream lerp pass"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&gpu.pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.dispatch_workgroups(gpu.n.div_ceil(WORKGROUP), 1, 1);
    }
}

/// Writes only the contiguous span of vec4 positions that differ from the
/// last upload; a settled layout re-uploads nothing.
fn upload_changed(queue: &wgpu::Queue, buf: &wgpu::Buffer, uploaded: &mut Vec<f32>, next: Vec<f32>) {
    if uploaded.len() != next.len() {
        queue.write_buffer(buf, 0, bytemuck::cast_slice(&next));
        *uploaded = next;
        return;
    }
    let nodes = next.len() / 4;
    let differs = |i: usize| next[i * 4..i * 4 + 4] != uploaded[i * 4..i * 4 + 4];
    let Some(first) = (0..nodes).find(|&i| differs(i)) else {
        return;
    };
    let last = (first..nodes).rev().find(|&i| differs(i)).unwrap_or(first);
    queue.write_buffer(
        buf,
        (first * 16) as u64,
        bytemuck::cast_slice(&next[first * 4..(last + 1) * 4]),
    );
    *uploaded = next;
}

#[cfg(test)]
mod tests {
    use super::InterpClock;

    #[test]
    fn first_tween_uses_default_interval_and_ends_at_target() {
        let mut clock = InterpClock::default();
        clock.arrive(1000.0);
        assert!((clock.advance(1125.0) - 0.5).abs() < 1e-6);
        assert!(clock.is_active());
        assert_eq!(clock.advance(1250.0), 1.0);
        assert!(!clock.is_active());
    }

    #[test]
    fn interval_tracks_arrival_gaps_within_bounds() {
        let mut clock = InterpClock::default();
        clock.arrive(0.0);
        clock.arrive(100.0);
        // EMA of 250 and 100.
        assert!((clock.advance(175.0) - 75.0 / 175.0).abs() < 1e-6);

        let mut stalled = InterpClock::default();
        stalled.arrive(0.0);
        stalled.arrive(60_000.0);
        // Gap clamps to 1000 ms: interval = 625 ms, not 30 s.
        assert_eq!(stalled.advance(60_625.0), 1.0);
    }

    #[test]
    fn a_new_frame_restarts_the_tween_from_zero() {
        let mut clock = InterpClock::default();
        clock.arrive(0.0);
        assert!(clock.advance(200.0) > 0.5);
        clock.arrive(240.0);
        assert!(clock.advance(240.0) < 1e-6);
        assert!(clock.is_active());
    }
}
