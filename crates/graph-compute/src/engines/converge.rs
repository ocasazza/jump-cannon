//! Convergence detector: halts the sim loop when per-node movement flatlines.
//!
//! On every step the engine feeds its new positions; the detector measures
//! mean per-node displacement (Euclidean), normalizes by layout extent, and
//! counts consecutive steps below a tolerance. When the count reaches the
//! configured threshold — or the total frame count hits `max_frames` — the
//! engine is declared halted. The sim loop then idles without submitting GPU
//! work. Reset on LoadGraph, engine reselect, or param change.

/// Tracks convergence: stores the previous step's positions, counts
/// consecutive under-threshold steps, and halts when the run satisfies the
/// configured limits.
pub struct ConvergeDetector {
    /// Mean displacement tolerance, as a fraction of layout extent (e.g. 0.0001).
    tolerance: f32,
    /// Consecutive under-tolerance steps required before halting.
    converge_steps: u64,
    /// Steps after a reset during which the tolerance test is not counted:
    /// force layouts start with small step sizes and would trip it at once.
    grace_steps: u64,
    /// Maximum total frames before forced halt (0 = unlimited).
    max_frames: u64,
    /// Step count since last reset.
    frame_count: u64,
    /// Previous positions (vec3 xyz, length = 3 * n_nodes).
    #[allow(dead_code)]
    prev: Vec<f32>,
    /// Consecutive under-threshold count.
    under_count: u64,
    halted: bool,
}

impl ConvergeDetector {
    /// Default values, overridable via env:
    /// - `GRAPH_COMPUTE_CONVERGE_TOLERANCE` (default 0.0001)
    /// - `GRAPH_COMPUTE_CONVERGE_STEPS` (default 10)
    /// - `GRAPH_COMPUTE_CONVERGE_GRACE` (default 500)
    /// - `GRAPH_COMPUTE_MAX_FRAMES` (default 0 = unlimited)
    pub fn default_for_nodes(n_nodes: usize) -> Self {
        Self {
            tolerance: parse_env_f32("GRAPH_COMPUTE_CONVERGE_TOLERANCE", 0.0001),
            converge_steps: parse_env_u64("GRAPH_COMPUTE_CONVERGE_STEPS", 10),
            grace_steps: parse_env_u64("GRAPH_COMPUTE_CONVERGE_GRACE", 500),
            max_frames: parse_env_u64("GRAPH_COMPUTE_MAX_FRAMES", 0),
            frame_count: 0,
            prev: vec![0.0f32; 3 * n_nodes],
            under_count: 0,
            halted: false,
        }
    }

    /// Reset state for a new graph/engine. Re-reads env so a reconfigure
    /// picks up changes.
    pub fn reset(&mut self, n_nodes: usize) {
        self.frame_count = 0;
        self.prev = vec![0.0f32; 3 * n_nodes];
        self.under_count = 0;
        self.halted = false;
        self.tolerance = parse_env_f32("GRAPH_COMPUTE_CONVERGE_TOLERANCE", 0.0001);
        self.converge_steps = parse_env_u64("GRAPH_COMPUTE_CONVERGE_STEPS", 10);
        self.grace_steps = parse_env_u64("GRAPH_COMPUTE_CONVERGE_GRACE", 500);
        self.max_frames = parse_env_u64("GRAPH_COMPUTE_MAX_FRAMES", 0);
    }

    /// Feed new positions; returns `true` when the engine should halt.
    pub fn update(&mut self, positions: &[f32], n_nodes: usize) -> bool {
        if n_nodes == 0 || positions.len() < 3 * n_nodes {
            self.halted = true;
            return true;
        }
        if self.prev.len() != 3 * n_nodes {
            // Mismatched buffer: reset position tracking.
            self.prev = positions[..3 * n_nodes].to_vec();
            self.frame_count += 1;
            return false;
        }
        self.frame_count += 1;

        // Per-node displacement sum (squared, L2 after).
        let mut total_sq = 0.0f64;
        for i in 0..n_nodes {
            let dx = positions[3 * i] as f64 - self.prev[3 * i] as f64;
            let dy = positions[3 * i + 1] as f64 - self.prev[3 * i + 1] as f64;
            let dz = positions[3 * i + 2] as f64 - self.prev[3 * i + 2] as f64;
            total_sq += dx * dx + dy * dy + dz * dz;
        }
        let mean_disp = (total_sq / n_nodes as f64).sqrt() as f32;

        // Layout extent: range of each axis, clamped to ≥ 1.0.
        let (mut min_x, mut max_x) = (f32::MAX, f32::MIN);
        let (mut min_y, mut max_y) = (f32::MAX, f32::MIN);
        let (mut min_z, mut max_z) = (f32::MAX, f32::MIN);
        for i in 0..n_nodes {
            let x = positions[3 * i];
            let y = positions[3 * i + 1];
            let z = positions[3 * i + 2];
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            min_z = min_z.min(z);
            max_z = max_z.max(z);
        }
        let extent = ((max_x - min_x).max(max_y - min_y).max(max_z - min_z)).max(1.0);
        let normalized_disp = mean_disp / extent;

        if self.frame_count > self.grace_steps && normalized_disp < self.tolerance {
            self.under_count += 1;
        } else {
            self.under_count = 0;
        }

        self.prev.copy_from_slice(&positions[..3 * n_nodes]);

        // Halt conditions: consecutive under-tolerance, or max frames.
        if self.under_count >= self.converge_steps {
            self.halted = true;
            return true;
        }
        if self.max_frames > 0 && self.frame_count >= self.max_frames {
            self.halted = true;
            return true;
        }
        false
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }

    /// Exposed for tests.
    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }

    /// Exposed for tests.
    pub fn under_count(&self) -> u64 {
        self.under_count
    }
}

fn parse_env_f32(key: &str, default: f32) -> f32 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn parse_env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halts_after_k_under_tolerance_steps() {
        let mut d = ConvergeDetector {
            tolerance: 0.01,
            converge_steps: 3,
            grace_steps: 0,
            max_frames: 0,
            frame_count: 0,
            prev: vec![0.0f32; 6], // 2 nodes
            under_count: 0,
            halted: false,
        };

        // First step: large displacement — not under.
        let pos1 = vec![10.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&pos1, 2));
        assert_eq!(d.under_count, 0);

        // Tiny displacement (~tolerance 0.01, extent ~10, disp ~0 → under).
        let pos2 = vec![10.001, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&pos2, 2));
        assert_eq!(d.under_count, 1);

        assert!(!d.update(&pos2, 2));
        assert_eq!(d.under_count, 2);

        // Third consecutive under → halt.
        assert!(d.update(&pos2, 2));
        assert_eq!(d.under_count, 3);
        assert!(d.is_halted());
    }

    #[test]
    fn under_count_resets_on_large_step() {
        let mut d = ConvergeDetector {
            tolerance: 0.01,
            converge_steps: 3,
            grace_steps: 0,
            max_frames: 0,
            frame_count: 0,
            prev: vec![0.0f32; 6],
            under_count: 0,
            halted: false,
        };

        // Two tiny steps.
        let small = vec![10.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&small, 2));
        let small2 = vec![10.001, 0.0, 0.0, 0.001, 0.0, 0.0];
        assert!(!d.update(&small2, 2));
        assert_eq!(d.under_count, 1);

        // Large step resets counter.
        let big = vec![50.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&big, 2));
        assert_eq!(d.under_count, 0);
    }

    #[test]
    fn halts_after_max_frames() {
        let mut d = ConvergeDetector {
            tolerance: 0.0001,
            converge_steps: 100, // unreachable
            grace_steps: 0,
            max_frames: 5,
            frame_count: 0,
            prev: vec![0.0f32; 6],
            under_count: 0,
            halted: false,
        };

        // Move every step so under_count never builds.
        for i in 1..=5 {
            let pos = vec![i as f32, 0.0, 0.0, -(i as f32), 0.0, 0.0];
            let halted = d.update(&pos, 2);
            if i < 5 {
                assert!(!halted, "should not halt before frame 5");
            } else {
                assert!(halted, "should halt at frame 5");
            }
        }
        assert_eq!(d.frame_count(), 5);
        assert!(d.is_halted());
    }

    #[test]
    fn reset_clears_halted_and_counter() {
        let mut d = ConvergeDetector {
            tolerance: 0.01,
            converge_steps: 2,
            grace_steps: 0,
            max_frames: 0,
            frame_count: 0,
            prev: vec![0.0f32; 6],
            under_count: 0,
            halted: false,
        };

        let small = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&small, 2));
        assert!(!d.update(&small, 2)); // under_count 1
        assert!(d.update(&small, 2)); // under_count 2 → halt
        assert!(d.is_halted());

        d.reset(2);
        assert!(!d.is_halted());
        assert_eq!(d.frame_count(), 0);
        assert_eq!(d.under_count(), 0);

        // Can resume stepping.
        let big = vec![50.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&big, 2));
        assert_eq!(d.frame_count(), 1);
    }

    #[test]
    fn zero_nodes_halts_immediately() {
        let mut d = ConvergeDetector::default_for_nodes(0);
        assert!(d.update(&[], 0));
        assert!(d.is_halted());
    }

    #[test]
    fn mismatched_buffer_reinitializes_prev() {
        let mut d = ConvergeDetector {
            tolerance: 0.01,
            converge_steps: 3,
            grace_steps: 0,
            max_frames: 0,
            frame_count: 0,
            prev: vec![0.0; 3], // 1 node
            under_count: 0,
            halted: false,
        };

        // Feed 2-node positions — prev mismatch.
        let pos = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        assert!(!d.update(&pos, 2));
        assert_eq!(d.prev.len(), 6);
        assert_eq!(d.frame_count, 1);
    }

    #[test]
    fn grace_steps_block_halt_while_the_layout_warms_up() {
        let mut d = ConvergeDetector {
            tolerance: 0.01,
            converge_steps: 3,
            grace_steps: 20,
            max_frames: 0,
            frame_count: 0,
            prev: vec![0.0f32; 6],
            under_count: 0,
            halted: false,
        };
        let mut pos = vec![10.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!(!d.update(&pos, 2));
        // Tiny moves that would halt after 3 steps without a grace period.
        for _ in 0..19 {
            pos[0] += 0.0001;
            assert!(!d.update(&pos, 2), "halted during grace at frame {}", d.frame_count());
        }
        let mut halted = false;
        for _ in 0..3 {
            pos[0] += 0.0001;
            halted = d.update(&pos, 2);
        }
        assert!(halted);
    }
}
